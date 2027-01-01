//! BitTorrent engine adapter wrapping `librqbit`.
//!
//! Architectural boundary (`AGENTS.md` Section 3):
//! - All `librqbit` types (`Session`, `ManagedTorrentHandle`, `TorrentStats`, etc.) stay strictly
//!   inside this module. `domain`, `application`, and `ui` only see Rustorrent-owned DTOs
//!   ([`TorrentMetadata`], [`TorrentStatsSnapshot`], [`TorrentFileEntry`]).
//! - Never hold a `Mutex` guard across `.await`.
//! - Never log magnet URIs or tracker URLs.

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use librqbit::storage::StorageFactoryExt;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, ListenerMode,
    ListenerOptions, Magnet, ManagedTorrent, ManagedTorrentState, PeerConnectionOptions, Session,
    SessionOptions, TorrentStatsState,
};

use crate::domain::network::{ConnectionConfig, NetworkPolicy, validate_proxy_url};
use crate::domain::{DownloadId, TorrentFileEntry, sanitize_filename};

mod inspect;
mod storage;

pub use inspect::{TorrentMetadata, inspect_torrent_bytes};
#[cfg(test)]
use librqbit::storage::TorrentStorage;
use storage::SelectiveFilesystemStorageFactory;
pub use storage::selective_storage_benchmark_fixture;
#[cfg(test)]
use storage::{
    FileSlot, MAX_SKIPPED_BOUNDARY_BYTES, MAX_SKIPPED_BOUNDARY_ENTRIES, SelectiveFilesystemStorage,
};

/// Live transfer telemetry snapshot for a managed torrent task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentStatsSnapshot {
    /// Local Rustorrent download identifier.
    pub download_id: DownloadId,
    /// Verified payload bytes present on disk (selected files/pieces).
    pub bytes_done: u64,
    /// Total expected payload bytes.
    pub bytes_total: u64,
    /// Bytes fetched during this torrent's current live run. Resets on pause and resume.
    pub fetched_bytes: u64,
    /// Bytes uploaded during this torrent's current live run. Resets on pause and resume.
    pub uploaded_bytes: u64,
    /// True while verifying existing payload pieces on disk before transferring.
    pub is_checking: bool,
    /// Current download rate in bytes per second.
    pub download_speed_bps: u64,
    /// Current upload/seeding rate in bytes per second.
    pub upload_speed_bps: u64,
    /// Number of currently connected live peers.
    pub peers_live: usize,
    /// True once all selected pieces have finished and passed verification.
    pub finished: bool,
    /// Verified/downloaded byte count per file index in torrent metadata order.
    pub file_progress: Vec<u64>,
}

type SharedSelectedFiles = Arc<Mutex<Option<HashSet<usize>>>>;

fn selection_unchanged(
    requested: &HashSet<usize>,
    engine: Option<Vec<usize>>,
    storage: Option<&HashSet<usize>>,
    file_count: usize,
) -> bool {
    // Both the engine and storage use None for all files. Equal counts alone
    // cannot establish that a request contains every valid index.
    let all = requested.len() == file_count && requested.iter().all(|&i| i < file_count);
    storage.map_or(all, |files| files == requested)
        && engine.map_or(all, |files| {
            files.into_iter().collect::<HashSet<_>>() == *requested
        })
}

/// Adapter managing a single `librqbit::Session` and mapping `DownloadId` -> `librqbit` torrent ID.
///
/// A task and an info hash may each belong to only one managed torrent. Re-adding the
/// same pair resumes a paused or failed handle and preserves its storage selection. Use
/// [`Self::update_selected_files`] to change the selection after adding.
#[derive(Clone)]
pub struct TorrentAdapter {
    session: Arc<Session>,
    output_dir: PathBuf,
    handles: Arc<Mutex<HashMap<DownloadId, usize>>>,
    selected_sets: Arc<Mutex<HashMap<DownloadId, SharedSelectedFiles>>>,
    upload_disabled: bool,
}

/// librqbit 9.1 requests a full 16 KiB block at once. Its limiter's burst
/// capacity is one second of traffic, so a smaller cap rejects that request.
pub(crate) const MIN_TORRENT_RATE_BPS: u64 = 16 * 1024;

/// Zero and absent caps both mean unlimited.
pub(crate) fn torrent_rate_too_low(bps: Option<u64>) -> bool {
    bps.is_some_and(|rate| rate > 0 && rate < MIN_TORRENT_RATE_BPS)
}

fn to_nonzero_u32(bps: Option<u64>) -> Option<NonZeroU32> {
    let raw = bps?;
    if raw == 0 {
        return None;
    }
    let clamped = raw.min(u64::from(u32::MAX)) as u32;
    NonZeroU32::new(clamped)
}

impl TorrentAdapter {
    /// Initializes a new `librqbit` session writing payloads into `output_dir`.
    ///
    /// When `disable_dht` is `true` (used by deterministic local tests), DHT and tracker
    /// announcements are disabled so no external network traffic is generated.
    ///
    /// # Errors
    ///
    /// Returns an error string if `output_dir` cannot be created or `librqbit` fails to start.
    pub async fn new(output_dir: PathBuf, disable_dht: bool) -> Result<Self, String> {
        Self::with_network_policy(output_dir, disable_dht, &NetworkPolicy::default()).await
    }

    /// Initializes a `librqbit` session applying interface binding (`SO_BINDTODEVICE` /
    /// `IP_BOUND_IF`), optional SOCKS5 proxy routing, and DHT suppression from `policy`.
    ///
    /// # Errors
    ///
    /// Returns an error string if `policy.proxy_url` is incompatible with BitTorrent SOCKS5
    /// routing, `output_dir` cannot be created, or `librqbit` fails to bind/start.
    pub async fn with_network_policy(
        output_dir: PathBuf,
        disable_dht: bool,
        policy: &NetworkPolicy,
    ) -> Result<Self, String> {
        Self::with_policies(
            output_dir,
            disable_dht,
            policy,
            &ConnectionConfig::default(),
        )
        .await
    }

    /// Initializes a `librqbit` session applying network privacy rules (`policy`) and speed,
    /// listener, peer-limit, and no-upload settings (`conn`).
    ///
    /// Privacy invariant: whenever a proxy is configured or `disable_dht` is `true`, incoming
    /// listening sockets and UPnP port forwarding remain strictly disabled.
    ///
    /// # Errors
    ///
    /// Returns an error string if `policy.proxy_url` is incompatible with BitTorrent SOCKS5
    /// routing, `output_dir` cannot be created, or `librqbit` fails to bind/start.
    pub async fn with_policies(
        output_dir: PathBuf,
        disable_dht: bool,
        policy: &NetworkPolicy,
        conn: &ConnectionConfig,
    ) -> Result<Self, String> {
        let cfg = conn.normalized();
        let peer_opts = Some(PeerConnectionOptions {
            connect_timeout: Some(Duration::from_secs(10)),
            read_write_timeout: Some(Duration::from_secs(30)),
            keep_alive_interval: Some(Duration::from_secs(60)),
            max_request_window: None,
        });

        let proxy_normalized = if let Some(raw_proxy) = policy
            .proxy_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let normalized = validate_proxy_url(raw_proxy)?;
            if normalized.starts_with("http://") || normalized.starts_with("https://") {
                return Err(String::from(
                    "BitTorrent proxy requires a socks5:// URL; refusing to bypass proxy",
                ));
            }
            Some(normalized)
        } else {
            None
        };

        let bind_device = policy
            .required_interface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|err| format!("failed to create torrent output dir: {err}"))?;

        let can_listen = !disable_dht && proxy_normalized.is_none() && cfg.listen_port > 0;
        let mode_primary = if cfg.enable_utp {
            ListenerMode::TcpAndUtp
        } else {
            ListenerMode::TcpOnly
        };

        let build_opts = |listen: Option<ListenerOptions>| {
            let mut opts = SessionOptions::default();
            if disable_dht {
                opts.dht = None;
                opts.disable_trackers = true;
            }
            opts.bind_device_name.clone_from(&bind_device);
            opts.connect = Some(ConnectionOptions {
                proxy_url: proxy_normalized.clone(),
                enable_tcp: true,
                peer_opts,
            });
            if proxy_normalized.is_some() && policy.disable_dht_on_proxy {
                opts.dht = None;
            }
            opts.listen = listen;
            opts.peer_limit = Some(cfg.peer_limit);
            opts.concurrent_init_limit = Some(2);
            opts.disable_upload = !cfg.allow_upload_and_seeding;
            opts.fastresume = false;
            opts.persistence = None;
            opts
        };

        let primary_listen = can_listen.then(|| ListenerOptions {
            mode: mode_primary,
            listen_addr: SocketAddr::from((Ipv4Addr::UNSPECIFIED, cfg.listen_port)),
            enable_upnp_port_forwarding: cfg.enable_upnp,
            ..Default::default()
        });

        let session = Session::new_with_opts(output_dir.clone(), build_opts(primary_listen))
            .await
            .map_err(|err| {
                if can_listen {
                    format!(
                        "failed to bind torrent listener on port {} (uTP={}, UPnP={}): {err}",
                        cfg.listen_port, cfg.enable_utp, cfg.enable_upnp
                    )
                } else {
                    format!("failed to initialize librqbit session: {err}")
                }
            })?;

        Ok(Self {
            session,
            output_dir,
            handles: Arc::new(Mutex::new(HashMap::new())),
            selected_sets: Arc::new(Mutex::new(HashMap::new())),
            upload_disabled: !cfg.allow_upload_and_seeding,
        })
    }

    /// Returns the active listening port for incoming BitTorrent peers, if any.
    pub fn listen_port(&self) -> Option<u16> {
        self.session.listen_addr().map(|addr| addr.port())
    }

    /// Returns `true` when uploading and seeding are disabled to protect metered quota.
    pub const fn is_upload_disabled(&self) -> bool {
        self.upload_disabled
    }

    /// Adds a magnet URI to the session and associates it with `id`.
    ///
    /// # Errors
    ///
    /// Returns an error on conflicting ownership, invalid magnets, or resolution/resume failure.
    pub async fn add_magnet(
        &self,
        id: DownloadId,
        magnet: &str,
        only_files: Option<Vec<usize>>,
    ) -> Result<TorrentMetadata, String> {
        // librqbit resolves a magnet before detecting duplicates. Avoid peer discovery for
        // an existing torrent, including one originally added from a local file.
        let hash = Magnet::parse(magnet)
            .map_err(|_| String::from("invalid magnet link"))?
            .as_id20()
            .ok_or_else(|| String::from("magnet link requires a BitTorrent v1 info hash"))?;
        if let Some(handle) = self.session.get(hash.into()) {
            return self.reuse_torrent(id, &handle).await;
        }
        self.add_inner(
            id,
            AddTorrent::from_url(magnet),
            &hash.as_string(),
            only_files,
        )
        .await
    }

    /// Reads a local `.torrent` file and adds it to the session under `id`.
    ///
    /// # Errors
    ///
    /// Returns an error on conflicting ownership, unreadable or invalid metadata, or resume failure.
    pub async fn add_torrent_file(
        &self,
        id: DownloadId,
        path: &Path,
        only_files: Option<Vec<usize>>,
    ) -> Result<TorrentMetadata, String> {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|err| format!("failed to read .torrent file: {err}"))?;
        let meta = inspect_torrent_bytes(&bytes)?;
        let add = AddTorrent::from_bytes(bytes);
        let added = self.add_inner(id, add, &meta.info_hash, only_files).await?;
        Ok(TorrentMetadata {
            name: meta.name,
            info_hash: added.info_hash,
            total_bytes: meta.total_bytes,
            files: meta.files,
        })
    }

    async fn add_inner(
        &self,
        id: DownloadId,
        add: AddTorrent<'_>,
        info_hash: &str,
        only_files: Option<Vec<usize>>,
    ) -> Result<TorrentMetadata, String> {
        // librqbit checks both the preferred ID and the info hash under its session
        // write lock, before creating storage. This also covers racing adapter clones.
        let preferred_id = usize::try_from(id.as_u64())
            .map_err(|_| format!("torrent {id} exceeds the session ID range"))?;
        let initial_set = only_files
            .as_ref()
            .map(|indices| indices.iter().copied().collect::<HashSet<usize>>());
        let shared_selected = Arc::new(Mutex::new(initial_set));
        let storage_factory = Some(
            SelectiveFilesystemStorageFactory::new(
                self.output_dir.clone(),
                Arc::clone(&shared_selected),
            )
            .boxed(),
        );
        let opts = AddTorrentOptions {
            preferred_id: Some(preferred_id),
            overwrite: true,
            only_files,
            storage_factory,
            ..Default::default()
        };

        let resp = self
            .session
            .add_torrent(add, Some(opts))
            .await
            .map_err(|err| format!("failed to add torrent: {err}"))?;

        let handle = match resp {
            AddTorrentResponse::Added(rid, handle) => {
                let mut map = self
                    .handles
                    .lock()
                    .map_err(|_| String::from("torrent handle map lock poisoned"))?;
                let mut sets = self
                    .selected_sets
                    .lock()
                    .map_err(|_| String::from("torrent selection map lock poisoned"))?;
                map.insert(id, rid);
                sets.insert(id, shared_selected);
                handle
            }
            AddTorrentResponse::AlreadyManaged(_, handle) => {
                if handle.info_hash().as_string() != info_hash {
                    return Err(format!("task {id} already manages a different torrent"));
                }
                return self.reuse_torrent(id, &handle).await;
            }
            AddTorrentResponse::ListOnly(_) => {
                return Err(String::from("unexpected ListOnly response from librqbit"));
            }
        };
        Ok(Self::handle_metadata(&handle))
    }

    async fn reuse_torrent(
        &self,
        id: DownloadId,
        handle: &Arc<ManagedTorrent>,
    ) -> Result<TorrentMetadata, String> {
        // Only the successful add owns the storage factory and its shared selection.
        // A concurrent add can see the engine handle before its owner registers it.
        if self.lookup_id(id) != Some(handle.id()) {
            return Err(String::from("torrent is already managed by another task"));
        }
        // A failed check leaves the pause flag clear. Unpause restarts verification
        // with this handle's storage factory and selected files.
        if handle.is_paused() || handle.with_state(|s| matches!(s, ManagedTorrentState::Error(_))) {
            self.session
                .unpause(handle)
                .await
                .map_err(|err| format!("failed to resume torrent: {err}"))?;
        }
        Ok(Self::handle_metadata(handle))
    }

    fn handle_metadata(handle: &ManagedTorrent) -> TorrentMetadata {
        let stats = handle.stats();
        let name = handle
            .name()
            .unwrap_or_else(|| String::from("torrent-download"));

        TorrentMetadata {
            name: sanitize_filename(&name),
            info_hash: handle.info_hash().as_string(),
            total_bytes: stats.total_bytes,
            files: Vec::new(),
        }
    }

    /// Returns `true` if `id` is already registered in this active `librqbit` session.
    pub fn is_managed(&self, id: DownloadId) -> bool {
        self.lookup_id(id).is_some()
    }

    /// Includes paused checks, which still own the selection used for verification.
    pub(crate) fn is_checking(&self, id: DownloadId) -> bool {
        self.lookup_id(id)
            .and_then(|rid| self.session.get(rid.into()))
            .is_some_and(|handle| {
                handle.with_state(|state| matches!(state, ManagedTorrentState::Initializing(_)))
            })
    }

    /// Pauses an active torrent transfer.
    ///
    /// # Errors
    ///
    /// Returns an error string if the torrent handle is unknown or `librqbit` fails to pause.
    pub async fn pause(&self, id: DownloadId) -> Result<(), String> {
        let rqbit_id = self
            .lookup_id(id)
            .ok_or_else(|| format!("torrent {id} is not registered in session"))?;
        let handle = self
            .session
            .get(rqbit_id.into())
            .ok_or_else(|| format!("torrent {id} handle missing from session"))?;
        self.session
            .pause(&handle)
            .await
            .map_err(|err| format!("failed to pause torrent: {err}"))
    }

    /// Resumes a paused torrent transfer.
    ///
    /// # Errors
    ///
    /// Returns an error string if the torrent handle is unknown or `librqbit` fails to unpause.
    pub async fn resume(&self, id: DownloadId) -> Result<(), String> {
        let rqbit_id = self
            .lookup_id(id)
            .ok_or_else(|| format!("torrent {id} is not registered in session"))?;
        let handle = self
            .session
            .get(rqbit_id.into())
            .ok_or_else(|| format!("torrent {id} handle missing from session"))?;
        self.session
            .unpause(&handle)
            .await
            .map_err(|err| format!("failed to resume torrent: {err}"))
    }

    /// Returns `true` when this adapter currently holds a live `librqbit` handle for `id`.
    pub fn has_handle(&self, id: DownloadId) -> bool {
        self.handles
            .lock()
            .map(|map| map.contains_key(&id))
            .unwrap_or(false)
    }

    /// Removes a torrent from the session and optionally deletes its downloaded files.
    ///
    /// In-memory handle and selection tracking are removed only after `session.delete` succeeds so
    /// a failed delete remains retryable.
    ///
    /// # Errors
    ///
    /// Returns an error string if `librqbit` fails to delete the torrent.
    pub async fn remove(&self, id: DownloadId, delete_files: bool) -> Result<(), String> {
        let rqbit_id = self.lookup_id(id);
        let Some(rqbit_id) = rqbit_id else {
            if let Ok(mut sets) = self.selected_sets.lock() {
                sets.remove(&id);
            }
            return Ok(());
        };

        self.session
            .delete(rqbit_id.into(), delete_files)
            .await
            .map_err(|err| format!("failed to remove torrent: {err}"))?;

        if let Ok(mut map) = self.handles.lock() {
            map.remove(&id);
        }
        if let Ok(mut sets) = self.selected_sets.lock() {
            sets.remove(&id);
        }
        Ok(())
    }

    /// Updates the live set of selected file indices for an active or paused torrent.
    ///
    /// Newly selected files lazily materialize on disk without creating stubs for skipped files.
    /// During verification, including a paused check, only reapplying the current selection
    /// is allowed. It leaves both the engine and storage untouched.
    ///
    /// # Errors
    ///
    /// Returns an error if the handle or storage selection is unavailable, a change is
    /// attempted during verification, or `librqbit` rejects the update.
    pub async fn update_selected_files(
        &self,
        id: DownloadId,
        selected: &[usize],
    ) -> Result<(), String> {
        let rqbit_id = self
            .lookup_id(id)
            .ok_or_else(|| format!("torrent {id} is not registered in session"))?;
        let handle = self
            .session
            .get(rqbit_id.into())
            .ok_or_else(|| format!("torrent {id} handle missing from session"))?;

        let selected_set: HashSet<usize> = selected.iter().copied().collect();
        let shared = self
            .selected_sets
            .lock()
            .map_err(|_| String::from("torrent selection map lock poisoned"))?
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("torrent {id} has no storage selection"))?;
        // The desktop reapplies its selection before unpausing. During an initial
        // check librqbit rejects even identical updates, and changing storage
        // first would let the verifier create skipped files on resume.
        if handle.with_state(|state| matches!(state, ManagedTorrentState::Initializing(_))) {
            let file_count = handle
                .with_metadata(|meta| meta.file_infos.len())
                .map_err(|err| format!("failed to read torrent metadata: {err}"))?;
            let engine = handle.only_files();
            let storage = shared
                .lock()
                .map_err(|_| String::from("torrent selection lock poisoned"))?;
            if selection_unchanged(&selected_set, engine, storage.as_ref(), file_count) {
                return Ok(());
            }
            return Err(String::from(
                "Cannot change file selection during torrent verification.",
            ));
        }

        *shared
            .lock()
            .map_err(|_| String::from("torrent selection lock poisoned"))? =
            Some(selected_set.clone());
        self.session
            .update_only_files(&handle, &selected_set)
            .await
            .map_err(|err| format!("failed to update torrent file selection: {err}"))
    }

    /// Updates the session-wide BitTorrent download rate cap (`bytes/sec`, `None` = unlimited).
    pub fn set_download_limit(&self, bps: Option<u64>) {
        self.session
            .ratelimits
            .set_download_bps(to_nonzero_u32(bps));
    }

    /// Updates the session-wide BitTorrent upload rate cap (`bytes/sec`, `None` = unlimited).
    pub fn set_upload_limit(&self, bps: Option<u64>) {
        self.session.ratelimits.set_upload_bps(to_nonzero_u32(bps));
    }

    /// Updates both BitTorrent download and upload rate caps together (`bytes/sec`).
    pub fn set_rate_limits(&self, down_bps: Option<u64>, up_bps: Option<u64>) {
        self.set_download_limit(down_bps);
        self.set_upload_limit(up_bps);
    }

    /// Returns cumulative peer payload bytes as `(downloaded, uploaded)` for this session.
    ///
    /// Totals include seeding and survive torrent pauses, resumes and removals. Only
    /// creating a new session resets them. Verifying files on disk adds no traffic.
    pub fn session_payload_bytes(&self) -> (u64, u64) {
        let counters = self.session.stats_snapshot().counters;
        (counters.fetched_bytes, counters.uploaded_bytes)
    }

    /// Requests shutdown of a retired session and its background tasks across all clones.
    ///
    /// Cancellation is irreversible and idempotent. This returns without waiting for
    /// the tasks to finish. Use [`Self::pause`] for a transfer that can be resumed.
    pub fn cancel_session(&self) {
        self.session.cancellation_token().cancel();
    }

    /// Returns a point-in-time [`TorrentStatsSnapshot`] for `id`, if managed by the session.
    pub fn stats_snapshot(&self, id: DownloadId) -> Option<TorrentStatsSnapshot> {
        let rqbit_id = self.lookup_id(id)?;
        let handle = self.session.get(rqbit_id.into())?;
        let stats = handle.stats();

        let (download_speed_bps, upload_speed_bps, peers_live, fetched_bytes, uploaded_bytes) =
            match &stats.live {
                Some(live) => (
                    live.download_speed.as_bytes(),
                    live.upload_speed.as_bytes(),
                    live.snapshot.peer_stats.live,
                    live.snapshot.fetched_bytes,
                    live.snapshot.uploaded_bytes,
                ),
                None => (0, 0, 0, 0, 0),
            };
        let is_checking = matches!(stats.state, TorrentStatsState::Initializing { .. });

        Some(TorrentStatsSnapshot {
            download_id: id,
            bytes_done: stats.progress_bytes,
            bytes_total: stats.total_bytes,
            fetched_bytes,
            uploaded_bytes,
            is_checking,
            download_speed_bps,
            upload_speed_bps,
            peers_live: peers_live as usize,
            finished: stats.finished,
            file_progress: stats.file_progress,
        })
    }

    /// Returns sanitized [`TorrentFileEntry`] metadata for `id` if the torrent is resolved.
    pub fn file_entries(&self, id: DownloadId) -> Option<Vec<TorrentFileEntry>> {
        let rqbit_id = self.lookup_id(id)?;
        let handle = self.session.get(rqbit_id.into())?;
        let only_files = handle.only_files();
        handle
            .with_metadata(|meta| {
                meta.file_infos
                    .iter()
                    .enumerate()
                    .map(|(index, info)| TorrentFileEntry {
                        index,
                        relative_path: sanitize_filename(&info.relative_filename.to_string_lossy()),
                        length_bytes: info.len,
                        selected: only_files.as_ref().is_none_or(|sel| sel.contains(&index)),
                    })
                    .collect()
            })
            .ok()
    }

    fn lookup_id(&self, id: DownloadId) -> Option<usize> {
        self.handles
            .lock()
            .ok()
            .and_then(|map| map.get(&id).copied())
    }
}

#[cfg(test)]
mod tests;
