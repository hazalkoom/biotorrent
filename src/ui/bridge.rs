//! Platform-independent JSON IPC bridge and snapshot protocol for WebView UI frontends.
//!
//! Express.js / React mental model:
//! - Think of [`UiBridge`] as a tiny in-process REST/RPC controller behind `window.ipc.postMessage`.
//! - It translates validated JSON commands ([`IpcCommand`]) into [`AppService`] mutations and
//!   returns immutable JSON snapshots ([`UiStateSnapshot`]) — zero open TCP ports, zero blocking
//!   network I/O on render, and clean reuse across desktop (`wry`/`tao`) and future mobile shells.

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::adapters::artwork::{ArtworkResolver, fallback_svg};
use crate::adapters::os::open_folder_in_file_manager;
use crate::application::{AppService, DownloadStore, RemoveMode};
use crate::domain::media_title::{MediaCategory, parse_media_title};
use crate::domain::network::redact_proxy_url;
use crate::domain::quota::QuotaStatus;
use crate::domain::{
    Download, DownloadId, DownloadStatus, Priority, TorrentFileEntry, TorrentSizeSummary,
    format_bytes, format_eta, summarize_torrent_files,
};
use crate::ui::reveal_source_url;
use crate::ui::theme::ThemeMode;

const MAX_SPEED_SAMPLES: usize = 40;

/// Sidebar badge counts returned in every [`UiStateSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionCountsDto {
    pub all: usize,
    pub active: usize,
    pub queued: usize,
    pub paused: usize,
    pub completed: usize,
    pub seeding: usize,
}

/// Per-file status entry inside a multi-file `.torrent` task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TorrentFileDto {
    pub index: usize,
    pub relative_path: String,
    pub length_bytes: u64,
    pub done_bytes: u64,
    pub selected: bool,
    pub progress_percent: f32,
    pub state: String,
}

/// Serializable download card view model rendered by the WebView dashboard.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadCardDto {
    pub id: u64,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub bytes_done: u64,
    pub bytes_total: Option<u64>,
    pub selected_bytes: Option<u64>,
    pub full_bytes: Option<u64>,
    pub progress_percent: f32,
    pub speed_bps: u64,
    pub upload_bps: u64,
    pub peers: usize,
    pub eta_label: String,
    pub size_label: String,
    pub priority: String,
    /// Whether a raw source URL/magnet exists for an explicit, audited copy request.
    ///
    /// The raw value is never included in routine snapshots; use
    /// [`IpcCommand::CopySource`] to fetch it once on explicit user request.
    pub has_source: bool,
    pub artwork_url: String,
    pub category: MediaCategory,
    pub files: Vec<TorrentFileDto>,
}

/// Pending `.torrent` metadata displayed in the file-selection modal before queuing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingTorrentDto {
    pub path: String,
    pub name: String,
    pub info_hash: String,
    pub total_bytes: u64,
    pub files: Vec<TorrentFileDto>,
}

/// Redacted network privacy policy safe to send to the WebView UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicyDto {
    pub kill_switch_enabled: bool,
    pub required_interface: Option<String>,
    pub proxy_url_redacted: Option<String>,
    pub disable_dht_on_proxy: bool,
}

/// Complete immutable state snapshot emitted from Rust to the WebView frontend.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiStateSnapshot {
    pub theme: String,
    pub active_section: String,
    pub search_query: String,
    pub save_dir: String,
    pub auto_fetch_artwork: bool,
    pub counts: SectionCountsDto,
    pub total_download_bps: u64,
    pub total_upload_bps: u64,
    pub total_peers: usize,
    pub month_downloaded_bytes: u64,
    pub quota_warning: Option<String>,
    pub speed_history: Vec<u64>,
    pub selected_id: Option<u64>,
    pub last_error: Option<String>,
    /// One-shot raw source URL/magnet revealed by an explicit [`IpcCommand::CopySource`].
    /// Always `None` in routine snapshots.
    pub revealed_source_url: Option<String>,
    pub downloads: Vec<DownloadCardDto>,
    pub pending_torrent: Option<PendingTorrentDto>,
    pub network_policy: NetworkPolicyDto,
}

/// Inbound JSON commands sent from the WebView UI to Rust.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum IpcCommand {
    GetState,
    SetSection {
        section: String,
    },
    SetSearch {
        query: String,
    },
    ToggleTheme,
    SetAutoFetchArtwork {
        enabled: bool,
    },
    Select {
        id: u64,
    },
    AddDownload {
        input: String,
        kind: String,
    },
    Start {
        id: u64,
    },
    Pause {
        id: u64,
    },
    Stop {
        id: u64,
    },
    PauseAll,
    ResumeAll,
    SetPriority {
        id: u64,
        priority: String,
    },
    Remove {
        id: u64,
        delete_files: bool,
    },
    ToggleTorrentFile {
        id: u64,
        file_index: usize,
        download: bool,
    },
    SetAllTorrentFiles {
        id: u64,
        download: bool,
    },
    ConfirmPendingTorrent {
        selected_indices: Vec<usize>,
    },
    CancelPendingTorrent,
    /// Explicitly reveals the raw source URL/magnet for one download so the UI can copy it.
    CopySource {
        id: u64,
    },
    OpenFolder,
}

/// Platform-independent controller backing a WebView frontend over JSON IPC.
pub struct UiBridge<S: DownloadStore> {
    service: AppService<S>,
    torrent_files: HashMap<DownloadId, Vec<TorrentFileEntry>>,
    torrent_telemetry: HashMap<DownloadId, (usize, u64)>,
    torrent_file_progress: HashMap<DownloadId, Vec<u64>>,
    pending_torrent: Option<PendingTorrentDto>,
    speed_history: VecDeque<u64>,
    theme: ThemeMode,
    active_section: String,
    search_query: String,
    save_dir: String,
    auto_fetch_artwork: bool,
    selected_id: Option<DownloadId>,
    last_error: Option<String>,
    revealed_source_url: Option<String>,
}

impl<S: DownloadStore> UiBridge<S> {
    /// Creates a new IPC bridge wrapping `service` and targeting `save_dir`.
    pub fn new(service: AppService<S>, save_dir: impl Into<String>) -> Self {
        let last_error = service.last_storage_error().map(ToOwned::to_owned);
        Self {
            service,
            torrent_files: HashMap::new(),
            torrent_telemetry: HashMap::new(),
            torrent_file_progress: HashMap::new(),
            pending_torrent: None,
            speed_history: VecDeque::with_capacity(MAX_SPEED_SAMPLES),
            theme: ThemeMode::Dark,
            active_section: String::from("all"),
            search_query: String::new(),
            save_dir: save_dir.into(),
            auto_fetch_artwork: true,
            selected_id: None,
            last_error,
            revealed_source_url: None,
        }
    }

    /// Parses and executes a JSON-encoded [`IpcCommand`], always returning a serialized
    /// [`UiStateSnapshot`] without panicking on malformed input.
    pub fn handle_json_command(&mut self, raw_json: &str) -> String {
        match serde_json::from_str::<IpcCommand>(raw_json) {
            Ok(cmd) => self.apply_command(cmd),
            Err(err) => {
                self.last_error = Some(format!("invalid IPC command: {err}"));
            }
        }
        let snapshot = self.snapshot();
        // The revealed source URL is one-shot: deliver it in exactly this response, then drop it.
        self.revealed_source_url = None;
        serde_json::to_string(&snapshot)
            .unwrap_or_else(|_| String::from("{\"last_error\":\"snapshot serialization failed\"}"))
    }

    /// Executes one typed [`IpcCommand`] against the underlying [`AppService`].
    pub fn apply_command(&mut self, cmd: IpcCommand) {
        self.last_error = None;
        match cmd {
            IpcCommand::GetState => {}
            IpcCommand::SetSection { section } => self.active_section = normalize_section(&section),
            IpcCommand::SetSearch { query } => self.search_query = query,
            IpcCommand::ToggleTheme => {
                self.theme = match self.theme {
                    ThemeMode::Dark => ThemeMode::Light,
                    ThemeMode::Light => ThemeMode::Dark,
                };
            }
            IpcCommand::SetAutoFetchArtwork { enabled } => self.auto_fetch_artwork = enabled,
            IpcCommand::Select { id } => self.selected_id = Some(DownloadId::new(id)),
            IpcCommand::AddDownload { input, kind } => self.handle_add_download(&input, &kind),
            IpcCommand::Start { id } => {
                self.last_error = self
                    .service
                    .start_download(DownloadId::new(id))
                    .err()
                    .map(|e| e.to_string());
            }
            IpcCommand::Pause { id } => {
                self.last_error = self
                    .service
                    .pause_download(DownloadId::new(id))
                    .err()
                    .map(|e| e.to_string());
            }
            IpcCommand::Stop { id } => {
                self.last_error = self
                    .service
                    .stop_download(DownloadId::new(id))
                    .err()
                    .map(|e| e.to_string());
            }
            IpcCommand::PauseAll => self.pause_all(),
            IpcCommand::ResumeAll => self.resume_all(),
            IpcCommand::SetPriority { id, priority } => self.handle_set_priority(id, &priority),
            IpcCommand::Remove { id, delete_files } => self.handle_remove(id, delete_files),
            IpcCommand::ToggleTorrentFile {
                id,
                file_index,
                download,
            } => self.toggle_torrent_file(DownloadId::new(id), file_index, download),
            IpcCommand::SetAllTorrentFiles { id, download } => {
                self.set_all_torrent_files(DownloadId::new(id), download);
            }
            IpcCommand::ConfirmPendingTorrent { selected_indices } => {
                self.confirm_pending_torrent(&selected_indices);
            }
            IpcCommand::CancelPendingTorrent => self.pending_torrent = None,
            IpcCommand::CopySource { id } => self.reveal_source(DownloadId::new(id)),
            IpcCommand::OpenFolder => {
                if let Err(err) = open_folder_in_file_manager(std::path::Path::new(&self.save_dir))
                {
                    self.last_error = Some(err);
                }
            }
        }
    }

    /// Builds an immutable [`UiStateSnapshot`] for the frontend.
    pub fn snapshot(&self) -> UiStateSnapshot {
        let all = self.service.list_downloads();
        let counts = compute_counts(all);
        let query_lower = self.search_query.trim().to_ascii_lowercase();
        let downloads: Vec<DownloadCardDto> = all
            .iter()
            .filter(|dl| section_matches(&self.active_section, dl.status()))
            .filter(|dl| {
                query_lower.is_empty() || dl.name().to_ascii_lowercase().contains(&query_lower)
            })
            .map(|dl| {
                let id = dl.id();
                let url = format!("biotorrent://artwork/{}", id.as_u64());
                build_download_card_dto(
                    dl,
                    self.torrent_files.get(&id).map(Vec::as_slice),
                    self.torrent_telemetry.get(&id).copied().unwrap_or((0, 0)),
                    self.torrent_file_progress.get(&id).map(Vec::as_slice),
                    url,
                )
            })
            .collect();

        let total_download_bps: u64 = all.iter().map(Download::speed_bytes_per_sec).sum();
        let total_upload_bps: u64 = self.torrent_telemetry.values().map(|(_, up)| *up).sum();
        let total_peers: usize = self
            .torrent_telemetry
            .values()
            .map(|(peers, _)| *peers)
            .sum();
        let quota_warning = match self.service.quota_status() {
            QuotaStatus::Warning {
                used_bytes,
                limit_bytes,
            }
            | QuotaStatus::Exceeded {
                used_bytes,
                limit_bytes,
            } => Some(format!(
                "{} / {}",
                format_bytes(used_bytes),
                format_bytes(limit_bytes)
            )),
            QuotaStatus::Ok => None,
        };

        let network_policy = make_network_policy_dto(self.service.network_policy());

        UiStateSnapshot {
            theme: match self.theme {
                ThemeMode::Dark => String::from("dark"),
                ThemeMode::Light => String::from("light"),
            },
            active_section: self.active_section.clone(),
            search_query: self.search_query.clone(),
            save_dir: self.save_dir.clone(),
            auto_fetch_artwork: self.auto_fetch_artwork,
            counts,
            total_download_bps,
            total_upload_bps,
            total_peers,
            month_downloaded_bytes: self.service.quota().total_bytes(),
            quota_warning,
            speed_history: self.speed_history.iter().copied().collect(),
            selected_id: self.selected_id.map(DownloadId::as_u64),
            last_error: self.last_error.clone(),
            revealed_source_url: self.revealed_source_url.clone(),
            downloads,
            pending_torrent: self.pending_torrent.clone(),
            network_policy,
        }
    }

    /// Serves cached artwork bytes for `id`, or a procedural dark-ember SVG fallback when uncached.
    ///
    /// Performs zero network I/O so custom protocol handlers stay instant.
    pub fn resolve_artwork_response(
        &self,
        id: DownloadId,
        resolver: &ArtworkResolver,
    ) -> (Vec<u8>, &'static str) {
        if let Some(hit) = resolver.cached_artwork(id) {
            return hit;
        }
        let title = self
            .service
            .list_downloads()
            .iter()
            .find(|dl| dl.id() == id)
            .map_or("BioTorrent", Download::name);
        let parsed = parse_media_title(title);
        (
            fallback_svg(title, parsed.category).into_bytes(),
            "image/svg+xml",
        )
    }

    /// Appends one speed sample (`bytes/sec`) to the bounded sparkline ring buffer (max 40).
    pub fn record_speed_sample(&mut self, speed_bps: u64) {
        if self.speed_history.len() >= MAX_SPEED_SAMPLES {
            self.speed_history.pop_front();
        }
        self.speed_history.push_back(speed_bps);
    }

    /// Stores or clears the pending `.torrent` selection preview modal.
    pub fn set_pending_torrent(&mut self, pending: Option<PendingTorrentDto>) {
        self.pending_torrent = pending;
    }

    /// Returns a read-only reference to the underlying [`AppService`].
    pub const fn service(&self) -> &AppService<S> {
        &self.service
    }

    /// Reveals the raw source URL/magnet for `id` once, for an explicit copy request.
    ///
    /// The secret is delivered in exactly one snapshot and never logged.
    fn reveal_source(&mut self, id: DownloadId) {
        self.revealed_source_url = reveal_source_url(self.service.list_downloads(), id);
    }

    fn handle_add_download(&mut self, input: &str, kind: &str) {
        let trimmed = input.trim();
        let res = match kind.to_ascii_lowercase().as_str() {
            "torrent" => {
                if trimmed.starts_with("magnet:?") {
                    self.service.add_magnet_download(trimmed)
                } else {
                    self.service
                        .add_torrent_file_download_with_name(std::path::Path::new(trimmed), None)
                }
            }
            _ => self.service.add_http_download(trimmed, None),
        };
        match res {
            Ok(id) => self.selected_id = Some(id),
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    fn handle_set_priority(&mut self, id: u64, priority: &str) {
        let parsed = match priority.to_ascii_lowercase().as_str() {
            "low" => Priority::Low,
            "high" => Priority::High,
            _ => Priority::Normal,
        };
        self.last_error = self
            .service
            .set_priority(DownloadId::new(id), parsed)
            .err()
            .map(|e| e.to_string());
    }

    fn handle_remove(&mut self, id: u64, delete_files: bool) {
        let target = DownloadId::new(id);
        let mode = if delete_files {
            RemoveMode::DeleteFiles
        } else {
            RemoveMode::KeepFiles
        };
        match self.service.remove_download_in_dir(
            target,
            mode,
            std::path::Path::new(&self.save_dir),
        ) {
            Ok(_) => {
                self.torrent_files.remove(&target);
                self.torrent_telemetry.remove(&target);
                self.torrent_file_progress.remove(&target);
                if self.selected_id == Some(target) {
                    self.selected_id = None;
                }
                self.last_error = self.service.take_removal_warning();
            }
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    fn pause_all(&mut self) {
        let ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| {
                matches!(
                    d.status(),
                    DownloadStatus::Downloading | DownloadStatus::Checking | DownloadStatus::Queued
                )
            })
            .map(Download::id)
            .collect();
        for id in ids {
            self.torrent_telemetry.remove(&id);
            let _ = self.service.pause_download(id);
        }
        self.service.persist_all();
    }

    fn resume_all(&mut self) {
        let ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| matches!(d.status(), DownloadStatus::Paused | DownloadStatus::Queued))
            .map(Download::id)
            .collect();
        for id in ids {
            let _ = self.service.start_download(id);
        }
    }

    fn toggle_torrent_file(&mut self, id: DownloadId, file_index: usize, download: bool) {
        let Some(entries) = self.torrent_files.get_mut(&id) else {
            return;
        };
        if let Some(entry) = entries.iter_mut().find(|e| e.index == file_index) {
            entry.selected = download;
            let selected_indices: Vec<usize> = entries
                .iter()
                .filter(|e| e.selected)
                .map(|e| e.index)
                .collect();
            let summary = summarize_torrent_files(entries);
            self.service.save_torrent_selection(id, &selected_indices);
            let _ =
                self.service
                    .update_download_selection_progress(id, None, summary.selected_bytes);
        }
    }

    fn set_all_torrent_files(&mut self, id: DownloadId, download: bool) {
        let Some(entries) = self.torrent_files.get_mut(&id) else {
            return;
        };
        for entry in entries.iter_mut() {
            entry.selected = download;
        }
        let selected_indices: Vec<usize> = entries
            .iter()
            .filter(|e| e.selected)
            .map(|e| e.index)
            .collect();
        let summary = summarize_torrent_files(entries);
        self.service.save_torrent_selection(id, &selected_indices);
        let _ = self
            .service
            .update_download_selection_progress(id, None, summary.selected_bytes);
    }

    fn confirm_pending_torrent(&mut self, selected_indices: &[usize]) {
        let Some(pending) = self.pending_torrent.take() else {
            return;
        };
        if selected_indices.is_empty() {
            self.pending_torrent = Some(pending);
            self.last_error = Some(String::from("Select at least one file to download."));
            return;
        }
        match self.service.add_torrent_file_download_with_name(
            std::path::Path::new(&pending.path),
            Some(&pending.name),
        ) {
            Ok(id) => {
                let entries: Vec<TorrentFileEntry> = pending
                    .files
                    .into_iter()
                    .map(|f| TorrentFileEntry {
                        index: f.index,
                        relative_path: f.relative_path,
                        length_bytes: f.length_bytes,
                        selected: selected_indices.contains(&f.index),
                    })
                    .collect();
                let summary = summarize_torrent_files(&entries);
                self.service.save_torrent_selection(id, selected_indices);
                self.service
                    .update_download_total(id, Some(summary.selected_bytes));
                self.torrent_files.insert(id, entries);
                self.selected_id = Some(id);
            }
            Err(err) => {
                self.pending_torrent = Some(pending);
                self.last_error = Some(err.to_string());
            }
        }
    }
}

pub(crate) fn make_network_policy_dto(
    policy: &crate::domain::network::NetworkPolicy,
) -> NetworkPolicyDto {
    NetworkPolicyDto {
        kill_switch_enabled: policy.kill_switch_enabled,
        required_interface: policy.required_interface.clone(),
        proxy_url_redacted: policy.proxy_url.as_deref().map(redact_proxy_url),
        disable_dht_on_proxy: policy.disable_dht_on_proxy,
    }
}

pub(crate) fn build_download_card_dto(
    dl: &Download,
    entries: Option<&[TorrentFileEntry]>,
    telemetry: (usize, u64),
    file_prog: Option<&[u64]>,
    artwork_url: String,
) -> DownloadCardDto {
    let summary = entries.map(summarize_torrent_files);
    let mut card = build_card_summary(dl, summary, telemetry, artwork_url);
    card.files = entries
        .map(|list| {
            list.iter()
                .map(|entry| {
                    let (done_bytes, progress_percent, state) = file_progress(entry, file_prog);
                    TorrentFileDto {
                        index: entry.index,
                        relative_path: entry.relative_path.clone(),
                        length_bytes: entry.length_bytes,
                        done_bytes,
                        selected: entry.selected,
                        progress_percent,
                        state: String::from(state),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    card
}

/// Returns bounded bytes, percentage and display state for a file indexed by torrent metadata.
pub(crate) fn file_progress(
    entry: &TorrentFileEntry,
    file_prog: Option<&[u64]>,
) -> (u64, f32, &'static str) {
    let done_bytes = file_prog
        .and_then(|v| v.get(entry.index).copied())
        .unwrap_or(0)
        .min(entry.length_bytes);
    let progress_percent = if entry.length_bytes > 0 {
        (done_bytes as f32 / entry.length_bytes as f32 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let state = if done_bytes >= entry.length_bytes && entry.length_bytes > 0 {
        "completed"
    } else if entry.selected {
        "selected"
    } else {
        "skipped"
    };
    (done_bytes, progress_percent, state)
}

/// Builds a card from precomputed sizes without walking or copying the torrent file list.
pub(crate) fn build_card_summary(
    dl: &Download,
    summary: Option<TorrentSizeSummary>,
    telemetry: (usize, u64),
    artwork_url: String,
) -> DownloadCardDto {
    let id = dl.id();
    let (peers, upload_bps) = telemetry;
    let (selected_bytes, full_bytes) = match summary {
        Some(s) => (Some(s.selected_bytes), Some(s.full_bytes)),
        None => (None, dl.bytes_total()),
    };
    let check_total = full_bytes.filter(|&b| b > 0).or_else(|| dl.bytes_total());
    let target_total = selected_bytes
        .filter(|&b| b > 0)
        .or_else(|| dl.bytes_total());
    let progress_percent = if dl.status() == DownloadStatus::Checking {
        check_total.filter(|&t| t > 0).map_or(0.0, |t| {
            (dl.bytes_done() as f32 / t as f32 * 100.0).clamp(0.0, 100.0)
        })
    } else {
        target_total.filter(|&t| t > 0).map_or(0.0, |t| {
            (dl.bytes_done() as f32 / t as f32 * 100.0).clamp(0.0, 100.0)
        })
    };
    let size_label = if dl.status() == DownloadStatus::Checking {
        format!(
            "Checked {} / {}",
            format_bytes(dl.bytes_done()),
            check_total.map_or_else(|| String::from("unknown"), format_bytes)
        )
    } else {
        match summary {
            Some(s) if s.full_bytes > 0 && s.selected_bytes < s.full_bytes => format!(
                "{} / {} selected ({} total)",
                format_bytes(dl.bytes_done()),
                format_bytes(s.selected_bytes),
                format_bytes(s.full_bytes)
            ),
            Some(s) if s.full_bytes > 0 => format!(
                "{} / {}",
                format_bytes(dl.bytes_done()),
                format_bytes(s.full_bytes)
            ),
            _ => format!(
                "{} / {}",
                format_bytes(dl.bytes_done()),
                dl.bytes_total()
                    .map_or_else(|| String::from("unknown"), format_bytes)
            ),
        }
    };
    let eta_label = format_eta(dl.bytes_done(), target_total, dl.speed_bytes_per_sec());
    let category = parse_media_title(dl.name()).category;

    let speed_bps = if dl.is_active() {
        dl.speed_bytes_per_sec()
    } else {
        0
    };

    DownloadCardDto {
        id: id.as_u64(),
        name: dl.name().to_owned(),
        kind: dl.kind().to_string(),
        status: dl.status().to_string(),
        bytes_done: dl.bytes_done(),
        bytes_total: dl.bytes_total(),
        selected_bytes,
        full_bytes,
        progress_percent,
        speed_bps,
        upload_bps,
        peers,
        eta_label,
        size_label,
        priority: dl.priority().to_string(),
        has_source: dl.source_url().is_some(),
        artwork_url,
        category,
        files: Vec::new(),
    }
}

pub(crate) fn normalize_section(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" | "queued" | "paused" | "completed" | "seeding" | "settings" | "quota"
        | "schedules" | "about" => raw.trim().to_ascii_lowercase(),
        _ => String::from("all"),
    }
}

pub(crate) fn section_matches(section: &str, status: DownloadStatus) -> bool {
    match section {
        "active" => matches!(
            status,
            DownloadStatus::Downloading | DownloadStatus::Checking
        ),
        "queued" => status == DownloadStatus::Queued,
        "paused" => status == DownloadStatus::Paused,
        "completed" => status == DownloadStatus::Completed,
        "seeding" => false,
        _ => true,
    }
}

pub(crate) fn compute_counts(downloads: &[Download]) -> SectionCountsDto {
    let mut counts = SectionCountsDto {
        all: downloads.len(),
        active: 0,
        queued: 0,
        paused: 0,
        completed: 0,
        seeding: 0,
    };
    for dl in downloads {
        match dl.status() {
            DownloadStatus::Downloading | DownloadStatus::Checking => counts.active += 1,
            DownloadStatus::Queued => counts.queued += 1,
            DownloadStatus::Paused => counts.paused += 1,
            DownloadStatus::Completed => {
                counts.completed += 1;
            }
            DownloadStatus::Stopped | DownloadStatus::Failed => {}
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::InMemoryStore;

    #[test]
    fn completed_downloads_without_a_live_engine_are_not_seeding() {
        use crate::domain::{DownloadKind, TransferEvent};

        let mut service = AppService::new(InMemoryStore::new());
        for (name, kind) in [
            ("file.bin", DownloadKind::Http),
            ("pack", DownloadKind::Torrent),
        ] {
            let id = service.add_download(name, kind).expect("add download");
            assert!(service.apply_transfer_event(&TransferEvent::Completed {
                id,
                http_file_identity: None,
                final_path: name.into(),
                bytes_total: 1,
                downloaded_delta: 1,
            }));
        }
        let mut bridge = UiBridge::new(service, "/tmp/downloads");
        bridge.apply_command(IpcCommand::SetSection {
            section: "completed".into(),
        });
        let completed = bridge.snapshot();
        assert_eq!(completed.counts.completed, 2);
        assert_eq!(completed.downloads.len(), 2);
        assert_eq!(completed.counts.seeding, 0);

        bridge.apply_command(IpcCommand::SetSection {
            section: "seeding".into(),
        });
        assert!(bridge.snapshot().downloads.is_empty());
    }

    #[test]
    fn bridge_json_roundtrip_adds_starts_pauses_resumes_and_selects_downloads() {
        let mut bridge = UiBridge::new(AppService::new(InMemoryStore::new()), "/tmp/downloads");

        let added: UiStateSnapshot = serde_json::from_str(&bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"https://example.com/game.iso","kind":"http"}"#,
        ))
        .expect("snapshot");
        assert_eq!(added.counts.all, 1);
        assert_eq!(added.downloads[0].name, "game.iso");
        assert_eq!(added.downloads[0].artwork_url, "biotorrent://artwork/1");
        assert_eq!(added.selected_id, Some(1));

        let started: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(r#"{"cmd":"start","id":1}"#))
                .expect("snapshot");
        assert_eq!(started.counts.active, 1);

        let paused: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(r#"{"cmd":"pause","id":1}"#))
                .expect("snapshot");
        assert_eq!(paused.counts.paused, 1);
    }

    #[test]
    fn bridge_pause_all_and_resume_all_update_snapshot_counts() {
        let mut bridge = UiBridge::new(AppService::new(InMemoryStore::new()), "/tmp/downloads");
        let _ = bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"https://example.com/a.bin","kind":"http"}"#,
        );
        let _ = bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"https://example.com/b.bin","kind":"http"}"#,
        );
        let _ = bridge.handle_json_command(r#"{"cmd":"resume_all"}"#);
        assert_eq!(bridge.snapshot().counts.active, 2);

        let after_pause: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(r#"{"cmd":"pause_all"}"#))
                .expect("snapshot");
        assert_eq!(after_pause.counts.active, 0);
        assert_eq!(after_pause.counts.paused, 2);
    }

    #[test]
    fn bridge_rejects_malformed_json_without_panicking() {
        let mut bridge = UiBridge::new(AppService::new(InMemoryStore::new()), "/tmp/downloads");
        let snap: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command("{not-json")).expect("snapshot");
        assert!(
            snap.last_error
                .as_deref()
                .is_some_and(|e| e.contains("invalid IPC command"))
        );
    }

    #[test]
    fn bridge_resolve_artwork_falls_back_to_svg_when_uncached() {
        let mut bridge = UiBridge::new(AppService::new(InMemoryStore::new()), "/tmp/downloads");
        let _ = bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"https://example.com/Resident.Evil.4.Remake.iso","kind":"http"}"#,
        );
        let resolver = ArtworkResolver::new(
            std::env::temp_dir().join("biotorrent-bridge-svg-test"),
            None,
        )
        .expect("resolver");
        let (bytes, mime) = bridge.resolve_artwork_response(DownloadId::new(1), &resolver);
        assert_eq!(mime, "image/svg+xml");
        let text = String::from_utf8(bytes).expect("utf8 svg");
        assert!(text.contains("<svg"));
    }

    #[test]
    fn routine_snapshot_hides_source_urls_and_reveal_is_one_shot() {
        let mut bridge = UiBridge::new(AppService::new(InMemoryStore::new()), "/tmp/downloads");
        let secret = "bridge-secret-passkey";
        let url = format!("https://cdn.example.com/movie.mkv?token={secret}");

        let add = format!(r#"{{"cmd":"add_download","input":"{url}","kind":"http"}}"#);
        let first = bridge.handle_json_command(&add);
        assert!(
            !first.contains(secret),
            "routine snapshot must never contain the raw source secret"
        );
        let snap: UiStateSnapshot = serde_json::from_str(&first).expect("snapshot");
        assert!(snap.downloads[0].has_source);
        assert!(snap.revealed_source_url.is_none());

        let revealed: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(r#"{"cmd":"copy_source","id":1}"#))
                .expect("snapshot");
        assert_eq!(revealed.revealed_source_url.as_deref(), Some(url.as_str()));

        let after: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(r#"{"cmd":"get_state"}"#))
                .expect("snapshot");
        assert!(
            after.revealed_source_url.is_none(),
            "the revealed source must be delivered exactly once"
        );
    }

    fn unique_bridge_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "biotorrent-bridge-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn bridge_remove_delete_files_preserves_unstarted_http_and_unmanaged_torrent_files() {
        let dir = unique_bridge_dir("delete-true");
        let http_part = dir.join("movie.mkv.part");
        let http_segs = dir.join("movie.mkv.part.segs");
        let torrent_dir = dir.join("Pack");
        std::fs::write(&http_part, b"part").expect("write part");
        std::fs::write(&http_segs, b"segs").expect("write segs");
        std::fs::create_dir_all(&torrent_dir).expect("create torrent dir");
        std::fs::write(torrent_dir.join("file.bin"), b"bytes").expect("write torrent file");

        let mut bridge = UiBridge::new(
            AppService::new(InMemoryStore::new()),
            dir.to_string_lossy().into_owned(),
        );
        let _ = bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"https://example.com/movie.mkv","kind":"http"}"#,
        );
        let _ = bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Pack","kind":"torrent"}"#,
        );

        let snap: UiStateSnapshot = serde_json::from_str(
            &bridge.handle_json_command(r#"{"cmd":"remove","id":1,"delete_files":true}"#),
        )
        .expect("snapshot");
        assert!(snap.last_error.is_none());
        assert!(http_part.exists());
        assert!(http_segs.exists());

        let snap2: UiStateSnapshot = serde_json::from_str(
            &bridge.handle_json_command(r#"{"cmd":"remove","id":2,"delete_files":true}"#),
        )
        .expect("snapshot");
        assert!(
            snap2.last_error.as_deref().is_some_and(
                |e| e.contains("Cannot verify torrent files without a managed session")
            ),
            "expected managed-session error, got {:?}",
            snap2.last_error
        );
        assert_eq!(snap2.downloads.len(), 1);
        assert!(torrent_dir.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bridge_remove_delete_files_false_keeps_files() {
        let dir = unique_bridge_dir("delete-false");
        let http_part = dir.join("keep.mkv.part");
        std::fs::write(&http_part, b"keep").expect("write part");

        let mut bridge = UiBridge::new(
            AppService::new(InMemoryStore::new()),
            dir.to_string_lossy().into_owned(),
        );
        let _ = bridge.handle_json_command(
            r#"{"cmd":"add_download","input":"https://example.com/keep.mkv","kind":"http"}"#,
        );
        let snap: UiStateSnapshot = serde_json::from_str(
            &bridge.handle_json_command(r#"{"cmd":"remove","id":1,"delete_files":false}"#),
        )
        .expect("snapshot");
        assert!(snap.last_error.is_none());
        assert!(snap.downloads.is_empty());
        assert!(http_part.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bridge_pause_all_pauses_active_and_queued_and_leaves_completed_untouched() {
        use crate::domain::TransferEvent;

        let mut service = AppService::new(InMemoryStore::new());
        let active_id = service
            .add_http_download("https://example.com/a.bin", None)
            .expect("add a");
        let queued_id = service
            .add_http_download("https://example.com/q.bin", None)
            .expect("add q");
        let completed_id = service
            .add_http_download("https://example.com/c.bin", None)
            .expect("add c");

        service.start_download(active_id).expect("start a");
        service.start_download(completed_id).expect("start c");
        assert!(service.apply_transfer_event(&TransferEvent::Completed {
            id: completed_id,
            http_file_identity: None,
            final_path: std::path::PathBuf::from("downloads/c.bin"),
            bytes_total: 512,
            downloaded_delta: 0,
        }));

        let mut bridge = UiBridge::new(service, "downloads");
        bridge.torrent_telemetry.insert(active_id, (4, 1_024));
        bridge.torrent_telemetry.insert(queued_id, (1, 128));

        let snap: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(r#"{"cmd":"pause_all"}"#))
                .expect("snapshot");
        assert_eq!(snap.total_upload_bps, 0);
        assert_eq!(snap.total_peers, 0);

        let a = snap
            .downloads
            .iter()
            .find(|d| d.id == active_id.as_u64())
            .expect("a");
        let q = snap
            .downloads
            .iter()
            .find(|d| d.id == queued_id.as_u64())
            .expect("q");
        let c = snap
            .downloads
            .iter()
            .find(|d| d.id == completed_id.as_u64())
            .expect("c");

        assert_eq!(a.status, "Paused");
        assert_eq!(a.speed_bps, 0);
        assert_eq!(q.status, "Paused");
        assert_eq!(q.speed_bps, 0);
        assert_eq!(c.status, "Completed");
        assert_eq!(c.speed_bps, 0);
    }

    #[test]
    fn checking_card_shows_checksum_size_then_download_size_after_checking() {
        use crate::domain::{DownloadKind, TorrentFileEntry, TransferEvent, TransferProgress};

        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_torrent_file_download_with_name(
                std::path::Path::new("show.torrent"),
                Some("ShowSeason1"),
            )
            .expect("add");
        assert_eq!(service.list_downloads()[0].kind(), DownloadKind::Torrent);
        service.start_download(id).expect("start");

        let mut bridge = UiBridge::new(service, "downloads");
        bridge.torrent_files.insert(
            id,
            vec![
                TorrentFileEntry {
                    index: 0,
                    relative_path: String::from("ep1.mkv"),
                    length_bytes: 1024,
                    selected: true,
                },
                TorrentFileEntry {
                    index: 1,
                    relative_path: String::from("ep2.mkv"),
                    length_bytes: 3072,
                    selected: false,
                },
            ],
        );

        assert!(
            bridge
                .service
                .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done: 2048,
                    bytes_total: Some(4096),
                    speed_bytes_per_sec: 0,
                    downloaded_delta: 0,
                    is_checking: true,
                }))
        );
        let checking_snap = bridge.snapshot();
        let checking_card = &checking_snap.downloads[0];
        assert_eq!(checking_card.status, "Checking");
        assert_eq!(checking_card.size_label, "Checked 2.0 KB / 4.0 KB");
        assert!((checking_card.progress_percent - 50.0).abs() < 0.01);

        assert!(
            bridge
                .service
                .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done: 512,
                    bytes_total: Some(1024),
                    speed_bytes_per_sec: 128,
                    downloaded_delta: 0,
                    is_checking: false,
                }))
        );
        let dl_snap = bridge.snapshot();
        let dl_card = &dl_snap.downloads[0];
        assert_eq!(dl_card.status, "Downloading");
        assert_eq!(dl_card.size_label, "512 B / 1.0 KB selected (4.0 KB total)");
        assert!((dl_card.progress_percent - 50.0).abs() < 0.01);
    }
}
