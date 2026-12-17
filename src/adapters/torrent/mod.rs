//! BitTorrent engine adapter wrapping `librqbit`.
//!
//! Architectural boundary (`AGENTS.md` Section 3):
//! - All `librqbit` types (`Session`, `ManagedTorrentHandle`, `TorrentStats`, etc.) stay strictly
//!   inside this module. `domain`, `application`, and `ui` only see Rustorrent-owned DTOs
//!   ([`TorrentMetadata`], [`TorrentStatsSnapshot`], [`TorrentFileEntry`]).
//! - Never hold a `Mutex` guard across `.await`.
//! - Never log magnet URIs or tracker URLs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, Session, SessionOptions, torrent_from_bytes,
};

use crate::domain::{DownloadId, TorrentFileEntry, sanitize_filename};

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
    /// Verified payload bytes downloaded so far.
    pub bytes_done: u64,
    /// Total expected payload bytes.
    pub bytes_total: u64,
    /// Current download rate in bytes per second.
    pub download_speed_bps: u64,
    /// Current upload/seeding rate in bytes per second.
    pub upload_speed_bps: u64,
    /// Number of currently connected live peers.
    pub peers_live: usize,
    /// True once all selected pieces have finished and passed verification.
    pub finished: bool,
}

/// Parses raw `.torrent` bencode bytes locally without starting any network session.
///
/// # Errors
///
/// Returns an error string if the bencode payload is malformed or missing required info fields.
pub fn inspect_torrent_bytes(bytes: &[u8]) -> Result<TorrentMetadata, String> {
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

/// Adapter managing a single `librqbit::Session` and mapping `DownloadId` -> `librqbit` torrent ID.
#[derive(Clone)]
pub struct TorrentAdapter {
    session: Arc<Session>,
    handles: Arc<Mutex<HashMap<DownloadId, usize>>>,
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
        tokio::fs::create_dir_all(&output_dir)
            .await
            .map_err(|err| format!("failed to create torrent output dir: {err}"))?;

        let mut opts = SessionOptions::default();
        if disable_dht {
            opts.dht = None;
            opts.disable_trackers = true;
        }
        opts.fastresume = false;
        opts.persistence = None;

        let session = Session::new_with_opts(output_dir, opts)
            .await
            .map_err(|err| format!("failed to initialize librqbit session: {err}"))?;

        Ok(Self {
            session,
            handles: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Adds a magnet URI to the session and associates it with `id`.
    ///
    /// # Errors
    ///
    /// Returns an error string if `librqbit` rejects the magnet or fails to resolve metadata.
    pub async fn add_magnet(
        &self,
        id: DownloadId,
        magnet: &str,
        only_files: Option<Vec<usize>>,
    ) -> Result<TorrentMetadata, String> {
        let add = AddTorrent::from_url(magnet);
        self.add_inner(id, add, only_files).await
    }

    /// Reads a local `.torrent` file and adds it to the session under `id`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the file cannot be read or `librqbit` rejects the metadata.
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
        let added = self.add_inner(id, add, only_files).await?;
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
        only_files: Option<Vec<usize>>,
    ) -> Result<TorrentMetadata, String> {
        let opts = AddTorrentOptions {
            overwrite: true,
            only_files,
            ..Default::default()
        };

        let resp = self
            .session
            .add_torrent(add, Some(opts))
            .await
            .map_err(|err| format!("failed to add torrent: {err}"))?;

        let (rqbit_id, handle) = match resp {
            AddTorrentResponse::Added(rid, h) | AddTorrentResponse::AlreadyManaged(rid, h) => {
                (rid, h)
            }
            AddTorrentResponse::ListOnly(_) => {
                return Err(String::from("unexpected ListOnly response from librqbit"));
            }
        };

        // Short synchronous lock scope: never hold the MutexGuard across `.await`.
        if let Ok(mut map) = self.handles.lock() {
            map.insert(id, rqbit_id);
        }

        let stats = handle.stats();
        let name = handle
            .name()
            .unwrap_or_else(|| String::from("torrent-download"));

        Ok(TorrentMetadata {
            name: sanitize_filename(&name),
            info_hash: handle.info_hash().as_string(),
            total_bytes: stats.total_bytes,
            files: Vec::new(),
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

    /// Removes a torrent from the session and optionally deletes its downloaded files.
    ///
    /// # Errors
    ///
    /// Returns an error string if `librqbit` fails to delete the torrent.
    pub async fn remove(&self, id: DownloadId, delete_files: bool) -> Result<(), String> {
        let rqbit_id = {
            let Ok(mut map) = self.handles.lock() else {
                return Err(String::from("torrent handle map poisoned"));
            };
            map.remove(&id)
        };

        let Some(rqbit_id) = rqbit_id else {
            return Ok(());
        };

        self.session
            .delete(rqbit_id.into(), delete_files)
            .await
            .map_err(|err| format!("failed to remove torrent: {err}"))
    }

    /// Returns a point-in-time [`TorrentStatsSnapshot`] for `id`, if managed by the session.
    pub fn stats_snapshot(&self, id: DownloadId) -> Option<TorrentStatsSnapshot> {
        let rqbit_id = self.lookup_id(id)?;
        let handle = self.session.get(rqbit_id.into())?;
        let stats = handle.stats();

        let (download_speed_bps, upload_speed_bps, peers_live) = match &stats.live {
            Some(live) => (
                live.download_speed.as_bytes(),
                live.upload_speed.as_bytes(),
                live.snapshot.peer_stats.live,
            ),
            None => (0, 0, 0),
        };

        Some(TorrentStatsSnapshot {
            download_id: id,
            bytes_done: stats.progress_bytes,
            bytes_total: stats.total_bytes,
            download_speed_bps,
            upload_speed_bps,
            peers_live: peers_live as usize,
            finished: stats.finished,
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
