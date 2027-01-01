//! BitTorrent engine adapter wrapping `librqbit`.
//!
//! Architectural boundary (`AGENTS.md` Section 3):
//! - All `librqbit` types (`Session`, `ManagedTorrentHandle`, `TorrentStats`, etc.) stay strictly
//!   inside this module. `domain`, `application`, and `ui` only see Rustorrent-owned DTOs
//!   ([`TorrentMetadata`], [`TorrentStatsSnapshot`], [`TorrentFileEntry`]).
//! - Never hold a `Mutex` guard across `.await`.
//! - Never log magnet URIs or tracker URLs.

mod resume;

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use librqbit::storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Api, ConnectionOptions, ListenerMode,
    ListenerOptions, Magnet, ManagedTorrent, ManagedTorrentShared, ManagedTorrentState,
    PeerConnectionOptions, Session, SessionOptions, TorrentMetadata as RqbitTorrentMetadata,
    TorrentStatsState, torrent_from_bytes,
};

use crate::domain::network::{ConnectionConfig, NetworkPolicy, validate_proxy_url};
use crate::domain::{DownloadId, TorrentFileEntry, sanitize_filename};
use resume::{LoadedCheckpoint, ResumeCache, ResumeValidation};

/// Pure metadata extracted from a `.torrent` file or added magnet/torrent handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetadata {
    /// Sanitized display name of the torrent.
    pub name: String,
    /// Hex-encoded BitTorrent info hash.
    pub info_hash: String,
    /// Total payload size in bytes across all files.
    pub total_bytes: u64,
    /// File entries inside the torrent payload.
    pub files: Vec<TorrentFileEntry>,
}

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

/// Bound both file-based and in-memory previews before parsing or persisting metainfo.
pub(crate) const MAX_TORRENT_BYTES: usize = 8 * 1024 * 1024;

pub(crate) fn read_torrent_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let read_error = |err| format!("Failed to read .torrent file: {err}");
    let metadata = std::fs::metadata(path).map_err(read_error)?;
    if !metadata.is_file() {
        return Err(String::from("Expected a regular .torrent file."));
    }
    check_torrent_size(metadata.len())?;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(read_error)?
        .take(MAX_TORRENT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    check_torrent_size(bytes.len() as u64)?;
    Ok(bytes)
}

fn check_torrent_size(size: u64) -> Result<(), String> {
    if size > MAX_TORRENT_BYTES as u64 {
        return Err(String::from("The .torrent file exceeds 8 MiB."));
    }
    Ok(())
}

/// Parses raw `.torrent` bencode bytes locally without starting any network session.
///
/// # Errors
///
/// Returns an error string if the bencode payload is malformed or missing required info fields.
pub fn inspect_torrent_bytes(bytes: &[u8]) -> Result<TorrentMetadata, String> {
    check_torrent_size(bytes.len() as u64)?;
    let parsed = torrent_from_bytes(bytes)
        .map_err(|err| format!("failed to parse .torrent metadata: {err}"))?;
    let info = &parsed.info.data;

    let raw_name = info
        .name
        .as_ref()
        .map(|b| String::from_utf8_lossy(b.as_ref()).into_owned())
        .unwrap_or_else(|| String::from("torrent-download"));
    let name = sanitize_filename(&raw_name);

    let mut files = Vec::new();
    let mut total_bytes: u64 = 0;

    if let Some(multi) = &info.files {
        for (index, entry) in multi.iter().enumerate() {
            let rel = entry
                .path
                .iter()
                .map(|c| sanitize_filename(&String::from_utf8_lossy(c.as_ref())))
                .collect::<Vec<_>>()
                .join("/");
            let relative_path = if rel.is_empty() {
                format!("file-{index}")
            } else {
                rel
            };
            total_bytes = total_bytes.saturating_add(entry.length);
            files.push(TorrentFileEntry {
                index,
                relative_path,
                length_bytes: entry.length,
                selected: true,
            });
        }
    } else if let Some(len) = info.length {
        total_bytes = len;
        files.push(TorrentFileEntry {
            index: 0,
            relative_path: name.clone(),
            length_bytes: len,
            selected: true,
        });
    } else {
        return Err(String::from(
            "invalid .torrent metadata: missing both 'files' and 'length'",
        ));
    }

    Ok(TorrentMetadata {
        name,
        info_hash: parsed.info_hash.as_string(),
        total_bytes,
        files,
    })
}

type SharedSelectedFiles = Arc<Mutex<Option<HashSet<usize>>>>;

// Resolve this before constructing storage so its selection matches the engine's.
fn initial_magnet_selection(magnet: &Magnet, saved: Option<Vec<usize>>) -> Option<Vec<usize>> {
    saved.or_else(|| magnet.get_select_only())
}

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
    write_failures: Arc<Mutex<HashMap<DownloadId, Arc<AtomicBool>>>>,
    upload_disabled: bool,
    resume_cache: Option<ResumeCache>,
    operations: Arc<Mutex<HashSet<DownloadId>>>,
    operation_notify: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
struct TaskOperation {
    _lease: Arc<TaskOperationLease>,
}

enum TorrentRegistration {
    Added(Arc<ManagedTorrent>),
    Existing(Arc<ManagedTorrent>),
}

struct TaskOperationLease {
    id: DownloadId,
    operations: Arc<Mutex<HashSet<DownloadId>>>,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for TaskOperationLease {
    fn drop(&mut self) {
        if let Ok(mut operations) = self.operations.lock() {
            operations.remove(&self.id);
        }
        self.notify.notify_waiters();
    }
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
    /// Enables bounded verified-piece checkpoints under the application profile.
    ///
    /// Configure this before cloning the adapter or adding tasks. Successful pauses
    /// save a checkpoint. Startup validates and consumes it before payload storage
    /// opens files. Existing constructors keep checkpoints disabled by default.
    pub fn with_resume_cache(mut self, checkpoint_dir: PathBuf) -> Self {
        self.resume_cache = Some(ResumeCache::new(checkpoint_dir));
        self
    }

    /// Invalidates the saved checkpoint for an offline task before removing its state.
    ///
    /// Call this only when the task has no worker. Active tasks use [Self::remove].
    ///
    /// # Errors
    ///
    /// Returns an error when the checkpoint cannot be durably invalidated.
    pub async fn discard_resume_checkpoint(
        checkpoint_dir: PathBuf,
        id: DownloadId,
    ) -> Result<(), String> {
        tokio::task::spawn_blocking(move || ResumeCache::new(checkpoint_dir).discard(id))
            .await
            .map_err(|_| String::from("Torrent resume checkpoint worker failed."))?
    }

    fn try_reserve_operation(&self, id: DownloadId) -> Result<Option<TaskOperation>, String> {
        let mut operations = self
            .operations
            .lock()
            .map_err(|_| String::from("torrent operation map lock poisoned"))?;
        if !operations.insert(id) {
            return Ok(None);
        }
        Ok(Some(TaskOperation {
            _lease: Arc::new(TaskOperationLease {
                id,
                operations: Arc::clone(&self.operations),
                notify: Arc::clone(&self.operation_notify),
            }),
        }))
    }

    async fn reserve_operation(&self, id: DownloadId) -> Result<TaskOperation, String> {
        let cancellation = self.session.cancellation_token();
        let wait = async {
            loop {
                let notified = self.operation_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(operation) = self.try_reserve_operation(id)? {
                    return Ok(operation);
                }
                tokio::select! {
                    () = notified => {}
                    () = cancellation.cancelled() => return Err(String::from("torrent session was canceled")),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .map_err(|_| format!("timed out waiting for torrent {id} operation"))?
    }

    async fn invalidate_checkpoint(
        &self,
        id: DownloadId,
        operation: &TaskOperation,
    ) -> Result<(), String> {
        let Some(cache) = self.resume_cache.clone() else {
            return Ok(());
        };
        let operation = operation.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            cache.invalidate(id)
        })
        .await
        .map_err(|_| String::from("Torrent resume checkpoint worker failed."))?
    }

    async fn consume_checkpoint(
        &self,
        id: DownloadId,
        info_hash: &str,
        only_files: Option<&[usize]>,
        operation: &TaskOperation,
    ) -> Result<Option<LoadedCheckpoint>, String> {
        let Some(cache) = self.resume_cache.clone() else {
            return Ok(None);
        };
        let output = self.output_dir.clone();
        let hash = info_hash.to_owned();
        let selection = only_files.map(<[usize]>::to_vec);
        let operation = operation.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            cache.consume(id, &hash, &output, selection.as_deref())
        })
        .await
        .map_err(|_| String::from("Torrent resume checkpoint worker failed."))?
    }

    async fn discard_checkpoint(
        &self,
        id: DownloadId,
        operation: &TaskOperation,
    ) -> Result<(), String> {
        let Some(cache) = self.resume_cache.clone() else {
            return Ok(());
        };
        let operation = operation.clone();
        tokio::task::spawn_blocking(move || {
            let _operation = operation;
            cache.discard(id)
        })
        .await
        .map_err(|_| String::from("Torrent resume checkpoint worker failed."))?
    }

    async fn save_checkpoint(
        &self,
        id: DownloadId,
        handle: &Arc<ManagedTorrent>,
        operation: &TaskOperation,
    ) -> Result<(), String> {
        let Some(cache) = self.resume_cache.clone() else {
            return Ok(());
        };
        if !handle.with_state(|state| matches!(state, ManagedTorrentState::Paused(_))) {
            // Pausing an initial check only sets its pause intention. No verified
            // checkpoint is available until that check has fully quiesced.
            return self.invalidate_checkpoint(id, operation).await;
        }
        let failed = self
            .write_failures
            .lock()
            .map_err(|_| String::from("torrent storage map lock poisoned"))?
            .get(&id)
            .cloned();
        let Some(failed) = failed else {
            self.invalidate_checkpoint(id, operation).await?;
            return Err(String::from("torrent payload storage state is missing"));
        };
        if failed.load(Ordering::Acquire) {
            self.invalidate_checkpoint(id, operation).await?;
            return Err(String::from(
                "torrent payload write failed before pause; resume will verify existing files",
            ));
        }
        let (bits, piece_count) = Api::new(Arc::clone(&self.session), None)
            .api_dump_haves(handle.id().into())
            .map_err(|error| format!("failed to export verified torrent pieces: {error}"))?;
        let metadata = handle
            .with_metadata(Arc::clone)
            .map_err(|error| format!("failed to read torrent metadata: {error}"))?;
        if metadata.lengths().total_pieces() != piece_count {
            return self.invalidate_checkpoint(id, operation).await;
        }
        let bits = bits.into_boxed_slice().into_vec();
        let selection = handle.only_files();
        let hash = handle.info_hash().as_string();
        let output = self.output_dir.clone();
        let operation = operation.clone();
        tokio::task::spawn_blocking(move || {
            // Keep the reservation until this blocking operation actually exits,
            // including when the async caller is canceled while it is running.
            let _operation = operation;
            cache.save(id, &hash, &output, &metadata, selection.as_deref(), bits)
        })
        .await
        .map_err(|_| String::from("Torrent resume checkpoint worker failed."))?
    }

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
            opts.disable_local_service_discovery = disable_dht || proxy_normalized.is_some();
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
            write_failures: Arc::new(Mutex::new(HashMap::new())),
            upload_disabled: !cfg.allow_upload_and_seeding,
            resume_cache: None,
            operations: Arc::new(Mutex::new(HashSet::new())),
            operation_notify: Arc::new(tokio::sync::Notify::new()),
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
        let operation = self.reserve_operation(id).await?;
        // librqbit resolves a magnet before detecting duplicates. Avoid peer discovery for
        // an existing torrent, including one originally added from a local file.
        let parsed = Magnet::parse(magnet).map_err(|_| String::from("invalid magnet link"))?;
        let hash = parsed
            .as_id20()
            .ok_or_else(|| String::from("magnet link requires a BitTorrent v1 info hash"))?;
        if let Some(handle) = self.session.get(hash.into()) {
            return self.reuse_torrent(id, &handle, &operation).await;
        }
        self.add_inner(
            id,
            AddTorrent::from_url(magnet),
            &hash.as_string(),
            initial_magnet_selection(&parsed, only_files),
            &operation,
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
        let operation = self.reserve_operation(id).await?;
        let path = path.to_owned();
        let bytes = tokio::task::spawn_blocking(move || read_torrent_bytes(&path))
            .await
            .map_err(|_| String::from("Torrent metadata reader failed."))??;
        let meta = inspect_torrent_bytes(&bytes)?;
        let add = AddTorrent::from_bytes(bytes);
        let added = self
            .add_inner(id, add, &meta.info_hash, only_files, &operation)
            .await?;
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
        operation: &TaskOperation,
    ) -> Result<TorrentMetadata, String> {
        let checkpoint = self
            .consume_checkpoint(id, info_hash, only_files.as_deref(), operation)
            .await?;
        match self
            .add_fresh_torrent(id, add, only_files, checkpoint)
            .await?
        {
            TorrentRegistration::Added(handle) => Ok(Self::handle_metadata(&handle)),
            TorrentRegistration::Existing(handle) => {
                if handle.info_hash().as_string() != info_hash {
                    return Err(format!("task {id} already manages a different torrent"));
                }
                self.reuse_torrent(id, &handle, operation).await
            }
        }
    }

    async fn add_fresh_torrent(
        &self,
        id: DownloadId,
        add: AddTorrent<'_>,
        only_files: Option<Vec<usize>>,
        checkpoint: Option<LoadedCheckpoint>,
    ) -> Result<TorrentRegistration, String> {
        // librqbit checks both the preferred ID and the info hash under its session
        // write lock, before creating storage. This also covers racing adapter clones.
        let preferred_id = usize::try_from(id.as_u64())
            .map_err(|_| format!("torrent {id} exceeds the session ID range"))?;
        let initial_set = only_files
            .as_ref()
            .map(|indices| indices.iter().copied().collect::<HashSet<usize>>());
        let shared_selected = Arc::new(Mutex::new(initial_set));
        let write_failed = Arc::new(AtomicBool::new(false));
        let checkpoint_rejected = Arc::new(AtomicBool::new(false));
        let (initial_verified_pieces, validation) = match checkpoint {
            Some(checkpoint) => (
                Some(checkpoint.verified_pieces),
                Some(checkpoint.validation),
            ),
            None => (None, None),
        };
        let storage_factory = |validation| {
            Some(
                SelectiveFilesystemStorageFactory::new(
                    self.output_dir.clone(),
                    Arc::clone(&shared_selected),
                    Arc::clone(&write_failed),
                    validation,
                    Arc::clone(&checkpoint_rejected),
                )
                .boxed(),
            )
        };
        let retry_add = match &add {
            AddTorrent::Url(url) => AddTorrent::Url(url.clone()),
            AddTorrent::TorrentFileBytes(bytes) => AddTorrent::TorrentFileBytes(bytes.clone()),
        };
        let retry_selection = only_files.clone();
        let opts = AddTorrentOptions {
            preferred_id: Some(preferred_id),
            overwrite: true,
            only_files,
            storage_factory: storage_factory(validation),
            initial_verified_pieces,
            ..Default::default()
        };

        let response = self.session.add_torrent(add, Some(opts)).await;
        let resp = match response {
            Err(_) if checkpoint_rejected.load(Ordering::Acquire) => {
                // Magnet metadata resolution can outlive the first file-stat check.
                // Rejected storage has opened no payload files. Retry once with the
                // full checker and the same bounded source and selection.
                let strict = AddTorrentOptions {
                    preferred_id: Some(preferred_id),
                    overwrite: true,
                    only_files: retry_selection,
                    storage_factory: storage_factory(None),
                    ..Default::default()
                };
                self.session.add_torrent(retry_add, Some(strict)).await
            }
            response => response,
        }
        .map_err(|err| format!("failed to add torrent: {err}"))?;

        match resp {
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
                self.write_failures
                    .lock()
                    .map_err(|_| String::from("torrent storage map lock poisoned"))?
                    .insert(id, write_failed);
                Ok(TorrentRegistration::Added(handle))
            }
            AddTorrentResponse::AlreadyManaged(_, handle) => {
                Ok(TorrentRegistration::Existing(handle))
            }
            AddTorrentResponse::ListOnly(_) => {
                Err(String::from("unexpected ListOnly response from librqbit"))
            }
        }
    }

    fn payload_write_failed(&self, id: DownloadId) -> Result<bool, String> {
        self.write_failures
            .lock()
            .map_err(|_| String::from("torrent storage map lock poisoned"))?
            .get(&id)
            .map(|failed| failed.load(Ordering::Acquire))
            .ok_or_else(|| String::from("torrent payload storage state is missing"))
    }

    async fn rebuild_failed_torrent(
        &self,
        id: DownloadId,
        handle: &Arc<ManagedTorrent>,
        operation: &TaskOperation,
    ) -> Result<Arc<ManagedTorrent>, String> {
        self.invalidate_checkpoint(id, operation).await?;
        let bytes = handle
            .with_metadata(|metadata| metadata.torrent_bytes.clone())
            .map_err(|error| format!("failed to read torrent metadata: {error}"))?;
        let selected = handle.only_files();
        // A write can fail after the old tracker marked its piece verified. Its
        // paused tracker cannot be trusted again, so rebuild from resolved metadata
        // under this task's existing reservation and run the full checker.
        self.session
            .delete(handle.id().into(), false)
            .await
            .map_err(|error| {
                format!("failed to rebuild torrent after payload write error: {error}")
            })?;
        self.handles
            .lock()
            .map_err(|_| String::from("torrent handle map lock poisoned"))?
            .remove(&id);
        self.selected_sets
            .lock()
            .map_err(|_| String::from("torrent selection map lock poisoned"))?
            .remove(&id);
        self.write_failures
            .lock()
            .map_err(|_| String::from("torrent storage map lock poisoned"))?
            .remove(&id);
        match self
            .add_fresh_torrent(id, AddTorrent::from_bytes(bytes), selected, None)
            .await?
        {
            TorrentRegistration::Added(handle) => Ok(handle),
            TorrentRegistration::Existing(_) => Err(String::from(
                "torrent was registered by another task during payload write recovery",
            )),
        }
    }

    async fn reuse_torrent(
        &self,
        id: DownloadId,
        handle: &Arc<ManagedTorrent>,
        operation: &TaskOperation,
    ) -> Result<TorrentMetadata, String> {
        // Only the successful add owns the storage factory and its shared selection.
        // A concurrent add can see the engine handle before its owner registers it.
        if self.lookup_id(id) != Some(handle.id()) {
            return Err(String::from("torrent is already managed by another task"));
        }
        if self.payload_write_failed(id)? {
            let handle = self.rebuild_failed_torrent(id, handle, operation).await?;
            return Ok(Self::handle_metadata(&handle));
        }
        // A failed check leaves the pause flag clear. Unpause restarts verification
        // with this handle's storage factory and selected files.
        if handle.is_paused() || handle.with_state(|s| matches!(s, ManagedTorrentState::Error(_))) {
            self.invalidate_checkpoint(id, operation).await?;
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
    /// Returns an error if the handle is unknown, the engine fails to pause, or a
    /// checkpoint cannot be saved. A checkpoint error leaves the engine paused.
    pub async fn pause(&self, id: DownloadId) -> Result<(), String> {
        let operation = self.reserve_operation(id).await?;
        let rqbit_id = self
            .lookup_id(id)
            .ok_or_else(|| format!("torrent {id} is not registered in session"))?;
        let handle = self
            .session
            .get(rqbit_id.into())
            .ok_or_else(|| format!("torrent {id} handle missing from session"))?;
        if let Err(error) = self.session.pause(&handle).await {
            self.invalidate_checkpoint(id, &operation).await?;
            return Err(format!("failed to pause torrent: {error}"));
        }
        self.save_checkpoint(id, &handle, &operation).await
    }

    /// Resumes a paused torrent transfer.
    ///
    /// # Errors
    ///
    /// Returns an error if the handle is unknown, its saved checkpoint cannot be
    /// invalidated, or the engine cannot resume or rebuild failed payload storage.
    /// Payload write failures force verification with fresh storage and piece state.
    pub async fn resume(&self, id: DownloadId) -> Result<(), String> {
        let operation = self.reserve_operation(id).await?;
        let rqbit_id = self
            .lookup_id(id)
            .ok_or_else(|| format!("torrent {id} is not registered in session"))?;
        let handle = self
            .session
            .get(rqbit_id.into())
            .ok_or_else(|| format!("torrent {id} handle missing from session"))?;
        self.invalidate_checkpoint(id, &operation).await?;
        if self.payload_write_failed(id)? {
            self.rebuild_failed_torrent(id, &handle, &operation).await?;
            return Ok(());
        }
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
    /// Returns an error if checkpoint invalidation or engine deletion fails.
    pub async fn remove(&self, id: DownloadId, delete_files: bool) -> Result<(), String> {
        let operation = self.reserve_operation(id).await?;
        self.discard_checkpoint(id, &operation).await?;
        let rqbit_id = self.lookup_id(id);
        let Some(rqbit_id) = rqbit_id else {
            if let Ok(mut sets) = self.selected_sets.lock() {
                sets.remove(&id);
            }
            if let Ok(mut failures) = self.write_failures.lock() {
                failures.remove(&id);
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
        if let Ok(mut failures) = self.write_failures.lock() {
            failures.remove(&id);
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
        let operation = self.reserve_operation(id).await?;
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

        self.invalidate_checkpoint(id, &operation).await?;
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
        let only_files = handle
            .only_files()
            .map(|files| files.into_iter().collect::<HashSet<_>>());
        handle
            .with_metadata(|meta| {
                meta.file_infos
                    .iter()
                    .enumerate()
                    .map(|(index, info)| TorrentFileEntry {
                        index,
                        relative_path: info
                            .relative_filename
                            .iter()
                            .map(|part| sanitize_filename(&part.to_string_lossy()))
                            .collect::<Vec<_>>()
                            .join("/"),
                        length_bytes: info.len,
                        selected: only_files.as_ref().is_none_or(|sel| sel.contains(&index)),
                    })
                    .collect()
            })
            .ok()
    }

    pub(crate) fn resolved_name(&self, id: DownloadId) -> Option<String> {
        let handle = self.session.get(self.lookup_id(id)?.into())?;
        handle.name().map(|name| sanitize_filename(&name))
    }

    fn lookup_id(&self, id: DownloadId) -> Option<usize> {
        self.handles
            .lock()
            .ok()
            .and_then(|map| map.get(&id).copied())
    }
}

#[derive(Clone)]
struct SelectiveFilesystemStorageFactory {
    output_folder: PathBuf,
    selected_files: SharedSelectedFiles,
    write_failed: Arc<AtomicBool>,
    resume_validation: Arc<Mutex<Option<ResumeValidation>>>,
    checkpoint_rejected: Arc<AtomicBool>,
}

impl SelectiveFilesystemStorageFactory {
    fn new(
        output_folder: PathBuf,
        selected_files: SharedSelectedFiles,
        write_failed: Arc<AtomicBool>,
        resume_validation: Option<ResumeValidation>,
        checkpoint_rejected: Arc<AtomicBool>,
    ) -> Self {
        Self {
            output_folder,
            selected_files,
            write_failed,
            resume_validation: Arc::new(Mutex::new(resume_validation)),
            checkpoint_rejected,
        }
    }
}

impl StorageFactory for SelectiveFilesystemStorageFactory {
    type Storage = SelectiveFilesystemStorage;

    fn create(
        &self,
        _shared: &ManagedTorrentShared,
        metadata: &RqbitTorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        let validation = self
            .resume_validation
            .lock()
            .map_err(|_| anyhow::anyhow!("torrent resume validation lock poisoned"))?
            .take();
        if validation.as_ref().is_some_and(|validation| {
            !validation.validate_before_storage(&self.output_folder, metadata)
        }) {
            self.checkpoint_rejected.store(true, Ordering::Release);
            return Err(anyhow::anyhow!(
                "torrent resume checkpoint changed before storage initialization"
            ));
        }
        Ok(SelectiveFilesystemStorage {
            output_folder: self.output_folder.clone(),
            selected_files: Arc::clone(&self.selected_files),
            write_failed: Arc::clone(&self.write_failed),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Mutex::new(Vec::new()),
            slots: Mutex::new(Vec::new()),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

const MAX_SKIPPED_BOUNDARY_BYTES: usize = 2 * 1024 * 1024;
const MAX_SKIPPED_BOUNDARY_ENTRIES: usize = 64;

enum FileSlot {
    Disk {
        file: Arc<std::fs::File>,
    },
    Skipped {
        boundary: HashMap<u64, Vec<u8>>,
        cached_bytes: usize,
    },
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(windows)]
fn read_exact_at(file: &std::fs::File, mut offset: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "failed to fill whole buffer",
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_exact_at(_file: &std::fs::File, _offset: u64, _buf: &mut [u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "positional read is unsupported on this platform",
    ))
}

#[cfg(unix)]
fn write_all_at(file: &std::fs::File, offset: u64, buf: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(buf, offset)
}

#[cfg(windows)]
fn write_all_at(file: &std::fs::File, mut offset: u64, mut buf: &[u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "failed to write whole buffer",
            ));
        }
        offset = offset.saturating_add(n as u64);
        buf = &buf[n..];
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn write_all_at(_file: &std::fs::File, _offset: u64, _buf: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "positional write is unsupported on this platform",
    ))
}

/// Copies `[offset, offset + buf.len())` from cached skipped-boundary chunks into `buf`
/// only when the cached chunks contiguously cover the entire requested range.
fn read_covered_boundary(boundary: &HashMap<u64, Vec<u8>>, offset: u64, buf: &mut [u8]) -> bool {
    if buf.is_empty() {
        return true;
    }
    if boundary.is_empty() {
        return false;
    }
    let req_end = offset.saturating_add(buf.len() as u64);
    let mut intervals: Vec<(u64, u64)> = boundary
        .iter()
        .filter_map(|(&chunk_off, chunk_data)| {
            let chunk_end = chunk_off.saturating_add(chunk_data.len() as u64);
            let start = offset.max(chunk_off);
            let end = req_end.min(chunk_end);
            (start < end).then_some((start, end))
        })
        .collect();
    if intervals.is_empty() {
        return false;
    }
    intervals.sort_unstable_by_key(|&(start, _)| start);
    let mut covered_until = offset;
    for (start, end) in intervals {
        if start > covered_until {
            return false;
        }
        covered_until = covered_until.max(end);
        if covered_until >= req_end {
            break;
        }
    }
    if covered_until < req_end {
        return false;
    }
    for (&chunk_off, chunk_data) in boundary {
        let chunk_end = chunk_off.saturating_add(chunk_data.len() as u64);
        let overlap_start = offset.max(chunk_off);
        let overlap_end = req_end.min(chunk_end);
        if overlap_start < overlap_end {
            let dst_start = (overlap_start - offset) as usize;
            let src_start = (overlap_start - chunk_off) as usize;
            let len = (overlap_end - overlap_start) as usize;
            buf[dst_start..dst_start + len]
                .copy_from_slice(&chunk_data[src_start..src_start + len]);
        }
    }
    true
}

struct SelectiveFilesystemStorage {
    output_folder: PathBuf,
    selected_files: SharedSelectedFiles,
    write_failed: Arc<AtomicBool>,
    retired: AtomicBool,
    file_paths: Mutex<Vec<Option<PathBuf>>>,
    io_gate: Arc<Mutex<()>>,
    slots: Mutex<Vec<FileSlot>>,
}

/// Builds one selected slot and one skipped slot for the positional I/O benchmark.
/// The caller provides a scratch file opened for reading and writing. The returned
/// operation overwrites a block at offset 16 KiB and checks both skipped read paths.
#[doc(hidden)]
pub fn selective_storage_benchmark_fixture(
    directory: &Path,
    file: std::fs::File,
) -> impl Fn(&[u8; 16_384], &mut [u8; 16_384], &mut [u8; 16_384]) -> anyhow::Result<()> {
    let storage = SelectiveFilesystemStorage {
        output_folder: directory.to_owned(),
        selected_files: Arc::new(Mutex::new(Some(HashSet::from([0])))),
        write_failed: Default::default(),
        retired: Default::default(),
        io_gate: Default::default(),
        file_paths: Mutex::new(vec![
            Some(directory.join("selected.bin")),
            Some(directory.join("skipped.bin")),
        ]),
        slots: Mutex::new(vec![
            FileSlot::Disk {
                file: Arc::new(file),
            },
            FileSlot::Skipped {
                boundary: HashMap::new(),
                cached_bytes: 0,
            },
        ]),
    };
    move |block, disk, skipped| {
        storage.pwrite_all(0, 16_384, block)?;
        storage.pread_exact(0, 16_384, disk)?;
        let (left, right) = block.split_at(block.len() / 2);
        storage.pwrite_all(1, 0, left)?;
        storage.pwrite_all(1, left.len() as u64, right)?;
        storage.pread_exact(1, 0, skipped)?;
        // A one-byte overrun must fail even when both adjacent chunks are cached.
        match storage.pread_exact(1, 1, skipped) {
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof) =>
            {
                Ok(())
            }
            Err(err) => Err(err),
            Ok(()) => Err(anyhow::anyhow!("skipped read crossed an uncached byte")),
        }
    }
}

impl SelectiveFilesystemStorage {
    fn is_file_selected(&self, file_id: usize) -> bool {
        self.selected_files
            .lock()
            .ok()
            .is_none_or(|guard| guard.as_ref().is_none_or(|set| set.contains(&file_id)))
    }

    fn file_path_for(&self, file_id: usize) -> Option<PathBuf> {
        self.file_paths
            .lock()
            .ok()
            .and_then(|guard| guard.get(file_id).cloned().flatten())
    }

    fn open_disk_file(path: &Path) -> anyhow::Result<std::fs::File> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?)
    }

    fn promote_slot(slot: &mut FileSlot, full_path: &Path) -> anyhow::Result<Arc<std::fs::File>> {
        if let FileSlot::Disk { file } = slot {
            return Ok(Arc::clone(file));
        }
        let file = Arc::new(Self::open_disk_file(full_path)?);
        if let FileSlot::Skipped { boundary, .. } = slot {
            for (&off, data) in boundary.iter() {
                write_all_at(&file, off, data)?;
            }
        }
        *slot = FileSlot::Disk {
            file: Arc::clone(&file),
        };
        Ok(file)
    }
}

impl TorrentStorage for SelectiveFilesystemStorage {
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        metadata: &RqbitTorrentMetadata,
    ) -> anyhow::Result<()> {
        let mut next_slots = Vec::with_capacity(metadata.file_infos.len());
        let mut next_paths = Vec::with_capacity(metadata.file_infos.len());
        for (file_id, file_details) in metadata.file_infos.iter().enumerate() {
            if file_details.attrs.padding {
                next_paths.push(None);
                next_slots.push(FileSlot::Skipped {
                    boundary: HashMap::new(),
                    cached_bytes: 0,
                });
                continue;
            }

            let full_path = self.output_folder.join(&file_details.relative_filename);
            let is_selected = self.is_file_selected(file_id);
            next_paths.push(Some(full_path.clone()));
            if !is_selected {
                next_slots.push(FileSlot::Skipped {
                    boundary: HashMap::new(),
                    cached_bytes: 0,
                });
                continue;
            }

            let file = Arc::new(Self::open_disk_file(&full_path)?);
            next_slots.push(FileSlot::Disk { file });
        }

        if let Ok(mut paths_guard) = self.file_paths.lock() {
            *paths_guard = next_paths;
        }
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        *guard = next_slots;
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let _io = self
            .io_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage I/O gate poisoned"))?;
        let selected_and_path = if self.is_file_selected(file_id) {
            self.file_path_for(file_id)
        } else {
            None
        };
        let disk_file = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
            let slot = guard
                .get_mut(file_id)
                .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
            if let Some(full_path) = selected_and_path {
                Some(Self::promote_slot(slot, &full_path)?)
            } else {
                match slot {
                    FileSlot::Disk { file } => Some(Arc::clone(file)),
                    FileSlot::Skipped { boundary, .. } => {
                        if !read_covered_boundary(boundary, offset, buf) {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "skipped file not present on disk",
                            )
                            .into());
                        }
                        None
                    }
                }
            }
        };
        if let Some(file) = disk_file {
            read_exact_at(&file, offset, buf)?;
        }
        Ok(())
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let _io = self
            .io_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage I/O gate poisoned"))?;
        if self.retired.load(Ordering::Acquire) {
            return Err(anyhow::anyhow!("selective storage was retired by pause"));
        }
        let result = (|| -> anyhow::Result<()> {
            let selected_and_path = if self.is_file_selected(file_id) {
                self.file_path_for(file_id)
            } else {
                None
            };
            let disk_file = {
                let mut guard = self
                    .slots
                    .lock()
                    .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
                let slot = guard
                    .get_mut(file_id)
                    .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
                if matches!(slot, FileSlot::Skipped { .. }) && selected_and_path.is_some() {
                    drop(guard);
                    // Re-check and promote cleanly using single helper without nested locks.
                    return self.promote_and_write(file_id, offset, buf);
                }
                match slot {
                    FileSlot::Disk { file } => Some(Arc::clone(file)),
                    FileSlot::Skipped {
                        boundary,
                        cached_bytes,
                    } => {
                        if buf.len() > MAX_SKIPPED_BOUNDARY_BYTES {
                            return Ok(());
                        }
                        if let Some(prev) = boundary.remove(&offset) {
                            *cached_bytes = cached_bytes.saturating_sub(prev.len());
                        }
                        while boundary.len() >= MAX_SKIPPED_BOUNDARY_ENTRIES
                            || cached_bytes.saturating_add(buf.len()) > MAX_SKIPPED_BOUNDARY_BYTES
                        {
                            let Some(&evict_key) = boundary.keys().min() else {
                                break;
                            };
                            if let Some(evicted) = boundary.remove(&evict_key) {
                                *cached_bytes = cached_bytes.saturating_sub(evicted.len());
                            }
                        }
                        *cached_bytes = cached_bytes.saturating_add(buf.len());
                        boundary.insert(offset, buf.to_vec());
                        None
                    }
                }
            };
            if let Some(file) = disk_file {
                write_all_at(&file, offset, buf)?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.write_failed.store(true, Ordering::Release);
        }
        result
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        let _io = self
            .io_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage I/O gate poisoned"))?;
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        if let Some(slot) = guard.get_mut(file_id) {
            match slot {
                FileSlot::Disk { .. } => {
                    let full_path = self.output_folder.join(filename);
                    if let Err(err) = std::fs::remove_file(&full_path)
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(err.into());
                    }
                }
                FileSlot::Skipped {
                    boundary,
                    cached_bytes,
                } => {
                    boundary.clear();
                    *cached_bytes = 0;
                }
            }
        }
        Ok(())
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        // librqbit passes an empty path for a torrent's own root, but our storage
        // writes directly into the user's shared download directory.
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        let full_path = self.output_folder.join(path);
        if let Err(err) = std::fs::remove_dir(full_path)
            && !matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            )
        {
            return Err(err.into());
        }
        Ok(())
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        let _io = self
            .io_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage I/O gate poisoned"))?;
        if self.retired.load(Ordering::Acquire) {
            return Err(anyhow::anyhow!("selective storage was retired by pause"));
        }
        let result = (|| -> anyhow::Result<()> {
            let selected_and_path = if self.is_file_selected(file_id) {
                self.file_path_for(file_id)
            } else {
                None
            };
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
            let slot = guard
                .get_mut(file_id)
                .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
            if let Some(full_path) = selected_and_path {
                Self::promote_slot(slot, &full_path)?;
            }
            if let FileSlot::Disk { file } = slot {
                file.set_len(length)?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.write_failed.store(true, Ordering::Release);
        }
        result
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        let _io = self
            .io_gate
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage I/O gate poisoned"))?;
        let taken_paths = self
            .file_paths
            .lock()
            .map(|mut p| std::mem::take(&mut *p))
            .unwrap_or_default();
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
        let taken = std::mem::take(&mut *guard);
        self.retired.store(true, Ordering::Release);
        Ok(Box::new(Self {
            output_folder: self.output_folder.clone(),
            selected_files: Arc::clone(&self.selected_files),
            write_failed: Arc::clone(&self.write_failed),
            retired: Default::default(),
            io_gate: Arc::clone(&self.io_gate),
            file_paths: Mutex::new(taken_paths),
            slots: Mutex::new(taken),
        }))
    }
}

impl SelectiveFilesystemStorage {
    fn promote_and_write(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let Some(full_path) = self.file_path_for(file_id) else {
            return Ok(());
        };
        let disk_file = {
            let mut guard = self
                .slots
                .lock()
                .map_err(|_| anyhow::anyhow!("selective storage lock poisoned"))?;
            let slot = guard
                .get_mut(file_id)
                .ok_or_else(|| anyhow::anyhow!("missing file slot {file_id}"))?;
            Self::promote_slot(slot, &full_path)?
        };
        write_all_at(&disk_file, offset, buf)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Path, SelectiveFilesystemStorage, TorrentAdapter, TorrentStorage};

    #[tokio::test]
    async fn task_operation_reservation_survives_canceled_callers() {
        let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
            .await
            .expect("session");
        let id = crate::domain::DownloadId::new(63);
        let operation = adapter.reserve_operation(id).await.expect("reserve");
        let blocking_operation = operation.clone();
        drop(operation);
        assert!(adapter.try_reserve_operation(id).unwrap().is_none());
        let unrelated = adapter
            .reserve_operation(crate::domain::DownloadId::new(64))
            .await
            .expect("unrelated task remains available");
        drop(blocking_operation);
        assert!(adapter.try_reserve_operation(id).unwrap().is_some());
        drop(unrelated);
    }

    #[tokio::test]
    async fn task_operation_waits_for_draining_work_and_cancels_without_reserving() {
        let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
            .await
            .unwrap();
        let id = crate::domain::DownloadId::new(63);
        let operation = adapter.reserve_operation(id).await.unwrap();
        let other = adapter.clone();
        let waiting = tokio::spawn(async move { other.reserve_operation(id).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        drop(operation);
        let next = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let other = adapter.clone();
        let canceled = tokio::spawn(async move { other.reserve_operation(id).await.map(|_| ()) });
        tokio::task::yield_now().await;
        canceled.abort();
        assert!(canceled.await.unwrap_err().is_cancelled());
        assert!(adapter.try_reserve_operation(id).unwrap().is_none());
        drop(next);
        assert!(adapter.try_reserve_operation(id).unwrap().is_some());
    }

    #[tokio::test]
    async fn session_cancellation_wakes_operation_waiters() {
        let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
            .await
            .unwrap();
        let id = crate::domain::DownloadId::new(63);
        let operation = adapter.reserve_operation(id).await.unwrap();
        let other = adapter.clone();
        let waiting = tokio::spawn(async move { other.reserve_operation(id).await.map(|_| ()) });
        tokio::task::yield_now().await;
        adapter.cancel_session();
        let error = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .unwrap()
            .unwrap()
            .expect_err("canceled session");
        assert!(error.contains("canceled"));
        drop(operation);
    }

    #[test]
    fn storage_take_waits_for_io_and_rejects_writes_through_retired_storage() {
        let storage = std::sync::Arc::new(SelectiveFilesystemStorage {
            output_folder: std::env::temp_dir(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: std::sync::Mutex::new(vec![super::FileSlot::Skipped {
                boundary: Default::default(),
                cached_bytes: 0,
            }]),
        });
        let gate = storage.io_gate.lock().expect("in-flight I/O");
        let other = std::sync::Arc::clone(&storage);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
        let taker = std::thread::spawn(move || {
            started_tx.send(()).expect("started");
            let taken = other.take().expect("take");
            finished_tx.send(taken).expect("finished");
        });
        started_rx.recv().expect("start take");
        assert!(finished_rx.try_recv().is_err());
        drop(gate);
        let taken = finished_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("quiescent take");
        taker.join().expect("join");
        assert!(storage.pwrite_all(0, 0, b"stale").is_err());
        assert!(!storage.write_failed.load(super::Ordering::Acquire));
        taken
            .pwrite_all(0, 0, b"fresh")
            .expect("moved storage writes");
        let mut bytes = [0; 5];
        taken
            .pread_exact(0, 0, &mut bytes)
            .expect("moved storage reads");
        assert_eq!(&bytes, b"fresh");
    }

    #[test]
    fn payload_write_failure_survives_storage_transfer_to_pause() {
        let storage = SelectiveFilesystemStorage {
            output_folder: std::env::temp_dir(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: Default::default(),
        };
        assert!(storage.pwrite_all(0, 0, b"payload").is_err());
        assert!(storage.write_failed.load(super::Ordering::Acquire));
        storage.take().expect("pause transfer");
        assert!(storage.write_failed.load(super::Ordering::Acquire));
    }

    #[tokio::test]
    async fn prior_payload_write_error_prevents_clean_pause_checkpoint() {
        use crate::domain::DownloadId;

        let dir = std::env::temp_dir().join(format!(
            "biotorrent-pause-write-error-{}",
            std::process::id()
        ));
        let output = dir.join("out");
        std::fs::create_dir_all(&output).unwrap();
        let path = dir.join("test.torrent");
        let mut bytes = b"d4:infod6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces20:".to_vec();
        bytes.extend_from_slice(&[0; 20]);
        bytes.extend_from_slice(b"ee");
        std::fs::write(&path, bytes).unwrap();
        let adapter = TorrentAdapter::new(output, true)
            .await
            .unwrap()
            .with_resume_cache(dir.join("resume"));
        let id = DownloadId::new(63);
        adapter.add_torrent_file(id, &path, None).await.unwrap();
        for _ in 0..200 {
            if adapter
                .stats_snapshot(id)
                .is_some_and(|snapshot| !snapshot.is_checking)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        adapter
            .write_failures
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .store(true, super::Ordering::Release);
        let error = adapter
            .pause(id)
            .await
            .expect_err("prior write failure is reported");
        assert!(error.contains("payload write failed"));
        assert!(!dir.join("resume/63.json").exists());
        adapter.remove(id, false).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    async fn failed_write_recovery_checks_payload(reuse: bool) {
        use crate::domain::DownloadId;

        let dir = std::env::temp_dir().join(format!(
            "biotorrent-write-recovery-{}-{reuse}",
            std::process::id()
        ));
        let output = dir.join("out");
        std::fs::create_dir_all(&output).unwrap();
        let path = dir.join("test.torrent");
        let payload = output.join("hello.txt");
        let mut bytes =
            b"d4:infod6:lengthi11e4:name9:hello.txt12:piece lengthi16384e6:pieces20:".to_vec();
        bytes.extend_from_slice(&[
            0x2a, 0xae, 0x6c, 0x35, 0xc9, 0x4f, 0xcf, 0xb4, 0x15, 0xdb, 0xe9, 0x5f, 0x40, 0x8b,
            0x9c, 0xe9, 0x1e, 0xe8, 0x46, 0xed,
        ]);
        bytes.extend_from_slice(b"ee");
        std::fs::write(&path, bytes).unwrap();
        std::fs::write(&payload, b"hello world").unwrap();
        let adapter = TorrentAdapter::new(output, true)
            .await
            .unwrap()
            .with_resume_cache(dir.join("resume"));
        let id = DownloadId::new(63);
        let metadata = adapter
            .add_torrent_file(id, &path, Some(vec![0]))
            .await
            .unwrap();
        let wait_checked = async {
            loop {
                if let Some(snapshot) = adapter.stats_snapshot(id)
                    && !snapshot.is_checking
                {
                    break snapshot;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };
        let checked = tokio::time::timeout(std::time::Duration::from_secs(5), wait_checked)
            .await
            .unwrap();
        assert!(checked.finished);
        assert_eq!(checked.bytes_done, 11);
        let original = adapter
            .session
            .get(adapter.lookup_id(id).unwrap().into())
            .unwrap();
        let failed = adapter
            .write_failures
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .clone();
        failed.store(true, super::Ordering::Release);
        assert!(
            adapter
                .pause(id)
                .await
                .unwrap_err()
                .contains("payload write failed")
        );
        assert!(
            original.with_state(|state| matches!(state, super::ManagedTorrentState::Paused(_)))
        );
        // Model an unsuccessful write racing the pause after a piece was verified.
        // The paused tracker still claims the original bytes are present.
        std::fs::write(&payload, b"wrong bytes").unwrap();
        std::fs::remove_file(&path).unwrap();
        if reuse {
            let magnet = format!("magnet:?xt=urn:btih:{}", metadata.info_hash);
            adapter
                .add_magnet(id, &magnet, Some(Vec::new()))
                .await
                .unwrap();
        } else {
            adapter.resume(id).await.unwrap();
        }
        let current = adapter
            .session
            .get(adapter.lookup_id(id).unwrap().into())
            .unwrap();
        assert!(
            !std::sync::Arc::ptr_eq(&original, &current),
            "failed storage needs a fresh checker"
        );
        let checked = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(snapshot) = adapter.stats_snapshot(id)
                    && !snapshot.is_checking
                {
                    break snapshot;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(!checked.finished);
        assert_eq!(
            checked.bytes_done, 0,
            "corrupt payload must lose its verified bit"
        );
        assert_eq!(
            current.only_files(),
            Some(vec![0]),
            "the existing selection survives recovery"
        );
        let fresh = adapter
            .write_failures
            .lock()
            .unwrap()
            .get(&id)
            .unwrap()
            .clone();
        assert!(!std::sync::Arc::ptr_eq(&failed, &fresh));
        assert!(!fresh.load(super::Ordering::Acquire));
        adapter
            .pause(id)
            .await
            .expect("clean pause after strict recovery");
        let checkpoint: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join("resume/63.json")).unwrap()).unwrap();
        assert_eq!(checkpoint["verified_pieces"], serde_json::json!([0]));
        adapter.remove(id, false).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn resume_after_payload_write_error_rechecks_stale_verified_tracker() {
        failed_write_recovery_checks_payload(false).await;
    }

    #[tokio::test]
    async fn duplicate_add_after_payload_write_error_rechecks_stale_verified_tracker() {
        failed_write_recovery_checks_payload(true).await;
    }

    #[test]
    fn magnet_initial_selection_uses_so_unless_a_saved_choice_exists() {
        use super::{Magnet, initial_magnet_selection};

        let uri = "magnet:?xt=urn:btih:0000000000000000000000000000000000000000";
        let plain = Magnet::parse(uri).unwrap();
        let selective = Magnet::parse(&format!("{uri}&so=0,2-3")).unwrap();
        assert_eq!(initial_magnet_selection(&plain, None), None);
        assert_eq!(
            initial_magnet_selection(&selective, None),
            Some(vec![0, 2, 3])
        );
        for saved in [vec![1], Vec::new()] {
            assert_eq!(
                initial_magnet_selection(&selective, Some(saved.clone())),
                Some(saved)
            );
        }
    }

    #[test]
    fn torrent_import_rejects_non_files_and_oversized_previews() {
        use super::{
            MAX_TORRENT_BYTES, check_torrent_size, inspect_torrent_bytes, read_torrent_bytes,
        };
        let dir = std::env::temp_dir().join(format!("biotorrent-size-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fixture");
        assert!(read_torrent_bytes(&dir).unwrap_err().contains("regular"));
        let bytes = vec![0; MAX_TORRENT_BYTES + 1];
        check_torrent_size(MAX_TORRENT_BYTES as u64).expect("inclusive limit");
        assert!(inspect_torrent_bytes(&bytes).unwrap_err().contains("8 MiB"));
        let path = dir.join("oversize.torrent");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(bytes.len() as u64)
            .unwrap();
        assert!(read_torrent_bytes(&path).unwrap_err().contains("8 MiB"));
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn unchanged_selection_requires_agreement_with_both_engine_and_storage() {
        use super::{HashSet, selection_unchanged};

        let first = HashSet::from([0]);
        let all = HashSet::from([0, 1]);
        assert!(selection_unchanged(&all, Some(vec![1, 0]), None, 2));
        assert!(!selection_unchanged(&first, None, Some(&first), 2));
        assert!(!selection_unchanged(&first, Some(vec![0]), Some(&all), 2));
        assert!(!selection_unchanged(&HashSet::from([0, 2]), None, None, 2));
    }

    #[test]
    fn selective_cleanup_removes_only_empty_subdirectories() {
        let root =
            std::env::temp_dir().join(format!("rustorrent-storage-cleanup-{}", std::process::id()));
        std::fs::create_dir(&root).expect("create test directory");
        let storage = SelectiveFilesystemStorage {
            output_folder: root.clone(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: Default::default(),
        };
        let season = Path::new("season");
        let sibling = season.join("other.txt");
        std::fs::create_dir(root.join(season)).expect("create season directory");
        std::fs::write(root.join(&sibling), b"keep").expect("write sibling");

        storage.remove_directory_if_empty(season).expect("nonempty");
        assert!(storage.remove_directory_if_empty(&sibling).is_err());
        assert_eq!(
            std::fs::read(root.join(&sibling)).expect("read sibling"),
            b"keep"
        );

        std::fs::remove_file(root.join(sibling)).expect("remove sibling");
        storage.remove_directory_if_empty(season).expect("empty");
        assert!(!root.join(season).exists());
        storage.remove_directory_if_empty(season).expect("missing");
        std::fs::remove_dir(root).expect("clean up fixture");
    }

    #[tokio::test]
    async fn cancelling_a_retired_session_signals_its_children_across_clones() {
        let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
            .await
            .expect("create session");
        let child = adapter.session.cancellation_token().child_token();
        assert!(!child.is_cancelled());

        adapter.clone().cancel_session();
        assert!(child.is_cancelled());
        adapter.cancel_session();
        assert!(adapter.session.cancellation_token().is_cancelled());

        let replacement = TorrentAdapter::new(std::env::temp_dir(), true)
            .await
            .expect("create replacement");
        assert!(!replacement.session.cancellation_token().is_cancelled());
        assert_eq!(replacement.session_payload_bytes(), (0, 0));
    }

    #[tokio::test]
    async fn duplicate_owner_retry_keeps_the_storage_selection() {
        use std::sync::Arc;

        use crate::domain::DownloadId;

        let dir = std::env::temp_dir().join(format!("rustorrent-retry-{}", std::process::id()));
        let adapter = TorrentAdapter::new(dir.clone(), true)
            .await
            .expect("session");
        let path = dir.join("test.torrent");
        std::fs::write(
            &path,
            b"d4:infod6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces20:01234567890123456789ee",
        )
        .expect("write torrent");
        let id = DownloadId::new(10);
        adapter
            .add_torrent_file(id, &path, Some(vec![0]))
            .await
            .expect("add");
        let selection = || Arc::clone(&adapter.selected_sets.lock().expect("selections")[&id]);
        let original = selection();
        adapter.pause(id).await.expect("pause");
        adapter
            .add_torrent_file(id, &path, None)
            .await
            .expect("retry");
        assert!(Arc::ptr_eq(&original, &selection()));
        let handle = adapter
            .session
            .get(adapter.lookup_id(id).expect("id").into())
            .expect("handle");
        assert!(!handle.is_paused());
        adapter.remove(id, false).await.expect("remove");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn duplicate_owner_retry_restarts_a_failed_torrent() {
        use crate::domain::DownloadId;
        use std::time::Duration;
        use tokio::time::timeout;

        let dir =
            std::env::temp_dir().join(format!("rustorrent-error-retry-{}", std::process::id()));
        let adapter = TorrentAdapter::new(dir.clone(), true)
            .await
            .expect("session");
        let path = dir.join("test.torrent");
        let payload = dir.join("x");
        // The missing piece hash fails verification only when the piece is present.
        std::fs::write(&payload, b"x").expect("write piece");
        std::fs::write(
            &path,
            b"d4:infod6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces0:ee",
        )
        .expect("write torrent");
        let id = DownloadId::new(11);
        let meta = adapter
            .add_torrent_file(id, &path, Some(vec![0]))
            .await
            .expect("add");
        let handle = adapter
            .session
            .get(adapter.lookup_id(id).expect("id").into())
            .expect("handle");
        let deadline = Duration::from_secs(5);
        timeout(deadline, handle.wait_until_initialized())
            .await
            .expect("verification timed out")
            .expect_err("missing piece hash");
        assert!(!handle.is_paused());

        std::fs::remove_file(&payload).expect("remove piece");
        std::fs::create_dir(&payload).expect("block file creation");
        let err = adapter
            .add_torrent_file(id, &path, None)
            .await
            .expect_err("storage is blocked");
        assert!(err.contains("failed to resume torrent"), "{err}");

        std::fs::remove_dir(&payload).expect("unblock file creation");
        let magnet = format!("magnet:?xt=urn:btih:{}", meta.info_hash);
        let other = DownloadId::new(12);
        adapter
            .add_magnet(other, &magnet, None)
            .await
            .expect_err("another task cannot restart the failed owner");
        assert!(!adapter.is_managed(other));
        assert!(!payload.exists());
        adapter.add_magnet(id, &magnet, None).await.expect("retry");
        timeout(deadline, handle.wait_until_initialized())
            .await
            .expect("retry timed out")
            .expect("original handle restarted");
        assert!(handle.live().is_some());
        assert_eq!(handle.only_files(), Some(vec![0]));
        adapter.remove(id, false).await.expect("remove");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[tokio::test]
    async fn remove_preserves_tracking_when_session_delete_fails() {
        use std::collections::HashSet;
        use std::sync::{Arc, Mutex};

        use crate::domain::DownloadId;

        let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
            .await
            .expect("create session");
        let id = DownloadId::new(77);
        adapter
            .handles
            .lock()
            .expect("handles lock")
            .insert(id, 999_999);
        adapter
            .selected_sets
            .lock()
            .expect("selected lock")
            .insert(id, Arc::new(Mutex::new(Some(HashSet::from([0usize])))));

        let err = adapter
            .remove(id, false)
            .await
            .expect_err("unknown rqbit_id must fail");
        assert!(err.contains("failed to remove torrent"));
        assert!(adapter.has_handle(id));
        assert!(adapter.is_managed(id));
    }

    #[test]
    fn skipped_boundary_cache_enforces_byte_and_entry_limits() {
        use super::{FileSlot, MAX_SKIPPED_BOUNDARY_BYTES, MAX_SKIPPED_BOUNDARY_ENTRIES};

        let storage = SelectiveFilesystemStorage {
            output_folder: std::env::temp_dir(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
                boundary: std::collections::HashMap::new(),
                cached_bytes: 0,
            }]),
        };

        // Writing more than MAX_SKIPPED_BOUNDARY_ENTRIES evicts older entries.
        for i in 0..80u64 {
            storage
                .pwrite_all(0, i * 16, &[0xAAu8; 16])
                .expect("write small chunk");
        }
        // Writing an oversized chunk (> MAX_SKIPPED_BOUNDARY_BYTES) is dropped without panic.
        let oversized = vec![0xBBu8; MAX_SKIPPED_BOUNDARY_BYTES + 1];
        storage
            .pwrite_all(0, 999_999, &oversized)
            .expect("drop oversized chunk");

        let guard = storage.slots.lock().expect("slots lock");
        match &guard[0] {
            FileSlot::Skipped {
                boundary,
                cached_bytes,
            } => {
                assert!(boundary.len() <= MAX_SKIPPED_BOUNDARY_ENTRIES);
                assert!(*cached_bytes <= MAX_SKIPPED_BOUNDARY_BYTES);
                assert!(!boundary.contains_key(&999_999));
            }
            FileSlot::Disk { .. } => panic!("expected skipped slot"),
        }
    }

    #[test]
    fn skipped_slot_pread_fails_when_uncovered_and_succeeds_when_covered() {
        use super::FileSlot;

        let mut boundary = std::collections::HashMap::new();
        boundary.insert(0u64, b"hello ".to_vec());
        boundary.insert(6u64, b"world".to_vec());

        let empty_storage = SelectiveFilesystemStorage {
            output_folder: std::env::temp_dir(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
                boundary: std::collections::HashMap::new(),
                cached_bytes: 0,
            }]),
        };
        let mut buf = [0u8; 11];
        assert!(
            empty_storage.pread_exact(0, 0, &mut buf).is_err(),
            "uncovered skipped range must fail rather than returning zero bytes"
        );

        let partial_storage = SelectiveFilesystemStorage {
            output_folder: std::env::temp_dir(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
                boundary: std::collections::HashMap::from([(0u64, b"hello".to_vec())]),
                cached_bytes: 5,
            }]),
        };
        assert!(partial_storage.pread_exact(0, 0, &mut buf).is_err());

        let covered_storage = SelectiveFilesystemStorage {
            output_folder: std::env::temp_dir(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: Default::default(),
            slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
                boundary,
                cached_bytes: 11,
            }]),
        };
        covered_storage
            .pread_exact(0, 0, &mut buf)
            .expect("fully covered boundary range should succeed");
        assert_eq!(&buf, b"hello world");
    }

    #[test]
    fn selective_storage_benchmark_fixture_replaces_blocks_and_reports_write_failure() {
        use super::selective_storage_benchmark_fixture;
        use std::fs::File;

        let dir =
            std::env::temp_dir().join(format!("biotorrent-bench-test-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fresh scratch directory");
        let path = dir.join("selected.bin");
        let mut disk = [0; 16_384];
        let mut skipped = [0; 16_384];
        {
            let roundtrip = selective_storage_benchmark_fixture(
                &dir,
                File::create_new(&path).expect("create file"),
            );
            for byte in [1, 2] {
                let block = [byte; 16_384];
                roundtrip(&block, &mut disk, &mut skipped).expect("covered and uncovered reads");
                assert_eq!(disk, block);
                assert_eq!(skipped, block);
            }
        }
        let bytes = std::fs::read(&path).expect("selected bytes");
        assert_eq!(&bytes[..16_384], &[0; 16_384]);
        assert_eq!(&bytes[16_384..], &[2; 16_384]);
        assert!(!dir.join("skipped.bin").try_exists().expect("check skipped"));
        let readonly = File::open(&path).expect("open read-only");
        selective_storage_benchmark_fixture(&dir, readonly)(&[3; 16_384], &mut disk, &mut skipped)
            .expect_err("cannot write a read-only handle");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn disk_slot_positional_read_and_write_roundtrip() {
        use super::FileSlot;

        let dir = std::env::temp_dir().join(format!(
            "biotorrent-positional-io-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file_path = dir.join("data.bin");
        let file = std::sync::Arc::new(
            SelectiveFilesystemStorage::open_disk_file(&file_path).expect("open"),
        );

        let storage = SelectiveFilesystemStorage {
            output_folder: dir.clone(),
            selected_files: Default::default(),
            write_failed: Default::default(),
            retired: Default::default(),
            io_gate: Default::default(),
            file_paths: std::sync::Mutex::new(vec![Some(file_path)]),
            slots: std::sync::Mutex::new(vec![FileSlot::Disk { file }]),
        };

        storage.pwrite_all(0, 4, b"RUST").expect("positional write");
        let mut buf = [0u8; 4];
        storage
            .pread_exact(0, 4, &mut buf)
            .expect("positional read");
        assert_eq!(&buf, b"RUST");
        assert!(storage.pread_exact(0, 100, &mut buf).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
