//! Native `wry` + `tao` WebView desktop shell for BioTorrent.
//!
//! Renders the embedded HTML/CSS/JS Ember Glassmorphism frontend over a custom `biotorrent://`
//! protocol with zero open TCP ports, zero bundled Chromium, and zero idle CPU (`ControlFlow::Wait`
//! whenever no active transfers are running).

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use tokio::sync::{OnceCell, mpsc, watch};
use wry::http::{Response, StatusCode, header};
use wry::{DragDropEvent, WebViewBuilder};

use crate::adapters::artwork::{ArtworkResolver, fallback_svg};
use crate::adapters::http::{HttpDownloader, HttpResumeMeta, TransferEvent, TransferProgress};
use crate::adapters::os::{
    AppPaths, install_linux_desktop_entry, list_network_interfaces, open_folder_in_file_manager,
    register_linux_mime_defaults, set_linux_autostart,
};
use crate::adapters::torrent::{TorrentAdapter, inspect_torrent_bytes};
use crate::application::{AppService, DownloadStore, RemoveMode};
use crate::domain::media_title::{MediaCategory, parse_media_title};
use crate::domain::network::{
    KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy, redact_proxy_url,
};
use crate::domain::quota::{QuotaStatus, RateLimit};
use crate::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy,
};
use crate::domain::{
    Download, DownloadId, DownloadKind, DownloadStatus, Priority, TorrentFileEntry, format_bytes,
    format_eta, summarize_torrent_files,
};
use crate::ui::bridge::{
    DownloadCardDto, NetworkPolicyDto, PendingTorrentDto, SectionCountsDto, TorrentFileDto,
};
pub use crate::ui::theme::ThemeMode;

const MAX_SPEED_SAMPLES: usize = 40;
const INDEX_HTML: &[u8] = include_bytes!("../../assets/ui/index.html");
const STYLES_CSS: &[u8] = include_bytes!("../../assets/ui/styles.css");
const APP_JS: &[u8] = include_bytes!("../../assets/ui/app.js");
const HERO_JPG: &[u8] = include_bytes!("../../assets/ui/hero.jpg");

type TorrentTelemetry = (DownloadId, usize, u64, Vec<u64>);

#[derive(Debug)]
enum UserEvent {
    Ipc(String),
    FileDrop(PathBuf),
    BrowseResult(PathBuf),
    ArtworkReady(DownloadId),
}

/// Schedule item sent to the WebView Settings / Schedules view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduleViewDto {
    pub id: u64,
    pub name: String,
    pub enabled: bool,
    pub start: String,
    pub end: String,
    pub action: String,
}

/// Network interface summary sent to the WebView Settings view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InterfaceViewDto {
    pub name: String,
    pub is_up: bool,
    pub is_vpn_like: bool,
}

/// Resolved filesystem paths shown inside the Settings screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OsPathsViewDto {
    pub data_dir: String,
    pub config_dir: String,
    pub db_path: String,
    pub default_downloads_dir: String,
}

/// Complete JSON state snapshot pushed to `window.__biotorrentUpdate(state)`.
#[derive(Debug, Clone, Serialize)]
pub struct DesktopSnapshot {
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
    pub status_message: Option<String>,
    pub downloads: Vec<DownloadCardDto>,
    pub pending_torrent: Option<PendingTorrentDto>,
    pub artwork_revisions: HashMap<u64, u64>,
    pub rate_limit_bps: Option<u64>,
    pub max_concurrent: usize,
    pub monthly_limit_bytes: Option<u64>,
    pub auto_pause_on_limit: bool,
    pub seeding_policy: String,
    pub schedules: Vec<ScheduleViewDto>,
    pub network_policy: NetworkPolicyDto,
    pub detected_interfaces: Vec<InterfaceViewDto>,
    pub os_paths: OsPathsViewDto,
}

/// Typed IPC messages accepted from the embedded WebView frontend.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum DesktopCommand {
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
    SetSaveDir {
        path: String,
    },
    Select {
        id: u64,
    },
    AddDownload {
        input: String,
        kind: String,
    },
    BrowseTorrent,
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
    SetRateLimit {
        bytes_per_sec: Option<u64>,
    },
    SetMaxConcurrent {
        max: usize,
    },
    SetQuotaPolicy {
        monthly_limit_bytes: Option<u64>,
        auto_pause_on_limit: bool,
    },
    ResetQuota,
    SetSeedingPolicy {
        policy: String,
    },
    AddSchedulePreset {
        preset: String,
    },
    ToggleSchedule {
        id: u64,
    },
    RemoveSchedule {
        id: u64,
    },
    SaveNetworkPolicy {
        kill_switch_enabled: bool,
        required_interface: String,
        proxy_url: String,
        disable_dht_on_proxy: bool,
    },
    RefreshInterfaces,
    InstallDesktopEntry,
    SetAutostart {
        enabled: bool,
    },
    RefreshArtwork {
        id: u64,
    },
    OpenFolder,
}

/// Shared read-only artwork lookup cache so the custom protocol handler never blocks the main thread.
struct ArtworkLookup {
    resolver: Option<ArtworkResolver>,
    titles: HashMap<DownloadId, String>,
}

/// Headless desktop controller managing live HTTP/BitTorrent workers, cover art, and state snapshots.
pub struct DesktopApp<S: DownloadStore> {
    service: AppService<S>,
    active_section: String,
    theme: ThemeMode,
    search_query: String,
    save_dir: String,
    os_paths: AppPaths,
    auto_fetch_artwork: bool,
    selected_id: Option<DownloadId>,
    pending_torrent: Option<PendingTorrentDto>,
    torrent_files: HashMap<DownloadId, Vec<TorrentFileEntry>>,
    torrent_telemetry: HashMap<DownloadId, (usize, u64)>,
    torrent_file_progress: HashMap<DownloadId, Vec<u64>>,
    artwork_revisions: HashMap<DownloadId, u64>,
    last_error: Option<String>,
    status_message: Option<String>,
    runtime: Option<tokio::runtime::Runtime>,
    downloader: Option<HttpDownloader>,
    artwork_resolver: Option<ArtworkResolver>,
    artwork_shared: Arc<Mutex<ArtworkLookup>>,
    torrent_adapter: Arc<OnceCell<TorrentAdapter>>,
    event_tx: mpsc::Sender<TransferEvent>,
    event_rx: mpsc::Receiver<TransferEvent>,
    telemetry_tx: mpsc::Sender<TorrentTelemetry>,
    telemetry_rx: mpsc::Receiver<TorrentTelemetry>,
    rate_limit_tx: watch::Sender<Option<u64>>,
    active_cancels: HashMap<DownloadId, watch::Sender<bool>>,
    resume_meta: HashMap<DownloadId, HttpResumeMeta>,
    last_persist_at: Instant,
    last_speed_sample_at: Instant,
    last_kill_switch_check: Instant,
    speed_history: VecDeque<u64>,
    detected_interfaces: Vec<NetworkInterfaceInfo>,
    event_proxy: Option<EventLoopProxy<UserEvent>>,
}

impl<S: DownloadStore> DesktopApp<S> {
    /// Creates a new headless [`DesktopApp`] wrapping `service` and restoring persisted metadata.
    pub fn new(service: AppService<S>) -> Self {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (telemetry_tx, telemetry_rx) = mpsc::channel(64);
        let (rate_limit_tx, _rate_limit_rx) = watch::channel(None);
        let runtime = tokio::runtime::Runtime::new().ok();
        let net_policy = service.network_policy().clone();
        let downloader = HttpDownloader::with_proxy(net_policy.proxy_url.as_deref()).ok();
        let os_paths = AppPaths::resolve();
        let save_dir = os_paths
            .default_downloads_dir
            .to_string_lossy()
            .into_owned();
        let artwork_dir = os_paths.data_dir.join("artwork");
        let artwork_resolver =
            ArtworkResolver::new(artwork_dir, net_policy.proxy_url.as_deref()).ok();

        let (torrent_files, resume_meta, titles) = restore_persisted_metadata(&service);
        let selected_id = service.list_downloads().first().map(Download::id);
        let artwork_shared = Arc::new(Mutex::new(ArtworkLookup {
            resolver: artwork_resolver.clone(),
            titles,
        }));

        Self {
            service,
            active_section: String::from("all"),
            theme: ThemeMode::Dark,
            search_query: String::new(),
            save_dir,
            os_paths,
            auto_fetch_artwork: true,
            selected_id,
            pending_torrent: None,
            torrent_files,
            torrent_telemetry: HashMap::new(),
            torrent_file_progress: HashMap::new(),
            artwork_revisions: HashMap::new(),
            last_error: None,
            status_message: None,
            runtime,
            downloader,
            artwork_resolver,
            artwork_shared,
            torrent_adapter: Arc::new(OnceCell::new()),
            event_tx,
            event_rx,
            telemetry_tx,
            telemetry_rx,
            rate_limit_tx,
            active_cancels: HashMap::new(),
            resume_meta,
            last_persist_at: Instant::now(),
            last_speed_sample_at: Instant::now(),
            last_kill_switch_check: Instant::now(),
            speed_history: VecDeque::with_capacity(MAX_SPEED_SAMPLES),
            detected_interfaces: Vec::new(),
            event_proxy: None,
        }
    }

    fn set_event_proxy(&mut self, proxy: EventLoopProxy<UserEvent>) {
        self.event_proxy = Some(proxy);
    }

    /// Parses and runs a single JSON command string received from the WebView.
    pub fn handle_ipc_json(&mut self, raw_json: &str) {
        self.last_error = None;
        self.status_message = None;
        match serde_json::from_str::<DesktopCommand>(raw_json) {
            Ok(cmd) => self.apply_command(cmd),
            Err(err) => {
                self.last_error = Some(format!("Invalid UI command: {err}"));
            }
        }
    }

    fn apply_command(&mut self, cmd: DesktopCommand) {
        match cmd {
            DesktopCommand::GetState => {}
            DesktopCommand::SetSection { section } => {
                self.active_section = normalize_section(&section);
            }
            DesktopCommand::SetSearch { query } => self.search_query = query,
            DesktopCommand::ToggleTheme => self.toggle_theme(),
            DesktopCommand::SetAutoFetchArtwork { enabled } => self.auto_fetch_artwork = enabled,
            DesktopCommand::SetSaveDir { path } => {
                let trimmed = path.trim();
                if !trimmed.is_empty() {
                    self.save_dir = trimmed.to_owned();
                }
            }
            DesktopCommand::Select { id } => self.selected_id = Some(DownloadId::new(id)),
            DesktopCommand::AddDownload { input, kind } => self.submit_download(&input, &kind),
            DesktopCommand::BrowseTorrent => self.spawn_browse_dialog(),
            DesktopCommand::Start { id } => self.start_task(DownloadId::new(id)),
            DesktopCommand::Pause { id } => self.pause_one(DownloadId::new(id)),
            DesktopCommand::Stop { id } => self.stop_one(DownloadId::new(id)),
            DesktopCommand::PauseAll => self.pause_all_active(),
            DesktopCommand::ResumeAll => self.resume_all_paused(),
            DesktopCommand::SetPriority { id, priority } => self.set_priority(id, &priority),
            DesktopCommand::Remove { id, delete_files } => {
                self.remove_download(DownloadId::new(id), delete_files);
            }
            DesktopCommand::ToggleTorrentFile {
                id,
                file_index,
                download,
            } => self.toggle_torrent_file(DownloadId::new(id), file_index, download),
            DesktopCommand::SetAllTorrentFiles { id, download } => {
                self.set_all_torrent_files(DownloadId::new(id), download);
            }
            DesktopCommand::ConfirmPendingTorrent { selected_indices } => {
                self.confirm_pending_torrent(&selected_indices);
            }
            DesktopCommand::CancelPendingTorrent => self.pending_torrent = None,
            DesktopCommand::SetRateLimit { bytes_per_sec } => {
                self.set_global_rate_limit(RateLimit::bytes_per_sec(bytes_per_sec.unwrap_or(0)));
            }
            DesktopCommand::SetMaxConcurrent { max } => {
                self.service.set_max_concurrent(max.clamp(1, 16));
                self.start_next_queued();
            }
            DesktopCommand::SetQuotaPolicy {
                monthly_limit_bytes,
                auto_pause_on_limit,
            } => self.update_quota_policy(monthly_limit_bytes, auto_pause_on_limit),
            DesktopCommand::ResetQuota => {
                self.service.reset_quota();
                self.status_message = Some(String::from("Monthly quota counters reset."));
            }
            DesktopCommand::SetSeedingPolicy { policy } => self.update_seeding_policy(&policy),
            DesktopCommand::AddSchedulePreset { preset } => self.add_schedule_preset(&preset),
            DesktopCommand::ToggleSchedule { id } => self.service.toggle_schedule(id),
            DesktopCommand::RemoveSchedule { id } => {
                self.service.remove_schedule(id);
            }
            DesktopCommand::SaveNetworkPolicy {
                kill_switch_enabled,
                required_interface,
                proxy_url,
                disable_dht_on_proxy,
            } => self.apply_network_policy(
                kill_switch_enabled,
                required_interface,
                proxy_url,
                disable_dht_on_proxy,
            ),
            DesktopCommand::RefreshInterfaces => {
                self.detected_interfaces = list_network_interfaces();
            }
            DesktopCommand::InstallDesktopEntry => self.install_desktop_entry(),
            DesktopCommand::SetAutostart { enabled } => self.set_autostart(enabled),
            DesktopCommand::RefreshArtwork { id } => {
                self.spawn_artwork_fetch(DownloadId::new(id), true);
            }
            DesktopCommand::OpenFolder => {
                if let Err(err) = open_folder_in_file_manager(Path::new(&self.save_dir)) {
                    self.last_error = Some(err);
                }
            }
        }
    }

    /// Reads and inspects a local `.torrent` file, opening the file-selection modal.
    pub fn open_torrent_preview(&mut self, path: &Path) {
        let trimmed = path.to_string_lossy().trim().to_string();
        if trimmed.is_empty() {
            self.last_error = Some(String::from("Enter a .torrent file path or magnet:? URI."));
            return;
        }
        let is_torrent_ext = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
        if !is_torrent_ext {
            self.last_error = Some(String::from(
                "Torrent input must be a magnet:? URI or a .torrent file path.",
            ));
            return;
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(err) => {
                self.last_error = Some(format!("Failed to read .torrent file: {err}"));
                return;
            }
        };
        match inspect_torrent_bytes(&bytes) {
            Ok(meta) => {
                let files = meta
                    .files
                    .into_iter()
                    .map(|f| TorrentFileDto {
                        index: f.index,
                        relative_path: f.relative_path,
                        length_bytes: f.length_bytes,
                        done_bytes: 0,
                        selected: f.selected,
                        progress_percent: 0.0,
                        state: String::from("selected"),
                    })
                    .collect();
                self.pending_torrent = Some(PendingTorrentDto {
                    path: path.to_string_lossy().into_owned(),
                    name: meta.name,
                    info_hash: meta.info_hash,
                    total_bytes: meta.total_bytes,
                    files,
                });
                self.last_error = None;
            }
            Err(err) => self.last_error = Some(err),
        }
    }

    /// Adds an HTTP URL, magnet link, or opens a local `.torrent` file preview.
    pub fn submit_download(&mut self, input: &str, kind: &str) {
        let trimmed = input.trim();
        let is_torrent = kind.eq_ignore_ascii_case("torrent")
            || trimmed.starts_with("magnet:?")
            || trimmed.to_ascii_lowercase().ends_with(".torrent");

        if is_torrent && !trimmed.starts_with("magnet:?") {
            self.open_torrent_preview(Path::new(trimmed));
            return;
        }

        let res = if is_torrent {
            self.service.add_magnet_download(trimmed)
        } else {
            self.service.add_http_download(trimmed, None)
        };
        match res {
            Ok(id) => {
                self.sync_artwork_title(id);
                self.selected_id = Some(id);
                self.last_error = None;
                self.start_next_queued();
                self.spawn_artwork_fetch(id, false);
            }
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    /// Confirms the pending `.torrent` selection modal and starts transferring selected files.
    pub fn confirm_pending_torrent(&mut self, selected_indices: &[usize]) {
        let Some(pending) = self.pending_torrent.take() else {
            return;
        };
        if selected_indices.is_empty() {
            self.pending_torrent = Some(pending);
            self.last_error = Some(String::from("Select at least one file to download."));
            return;
        }
        match self
            .service
            .add_torrent_file_download_with_name(Path::new(&pending.path), Some(&pending.name))
        {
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
                self.sync_artwork_title(id);
                self.selected_id = Some(id);
                self.start_next_queued();
                self.spawn_artwork_fetch(id, false);
            }
            Err(err) => {
                self.pending_torrent = Some(pending);
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Toggles selection (`Download` vs `Skip`) for one file inside a `.torrent` task.
    pub fn toggle_torrent_file(&mut self, id: DownloadId, file_index: usize, download: bool) {
        let Some(entries) = self.torrent_files.get_mut(&id) else {
            return;
        };
        if let Some(entry) = entries.iter_mut().find(|e| e.index == file_index) {
            entry.selected = download;
            self.sync_torrent_file_selection(id);
        }
    }

    /// Selects or skips every file in a `.torrent` task.
    pub fn set_all_torrent_files(&mut self, id: DownloadId, download: bool) {
        let Some(entries) = self.torrent_files.get_mut(&id) else {
            return;
        };
        for entry in entries {
            entry.selected = download;
        }
        self.sync_torrent_file_selection(id);
    }

    /// Pauses all active transfers and persists state.
    pub fn pause_all_active(&mut self) {
        let ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| {
                matches!(
                    d.status(),
                    DownloadStatus::Downloading | DownloadStatus::Checking
                )
            })
            .map(Download::id)
            .collect();
        for id in ids {
            self.cancel_task(id);
            let _ = self.service.pause_download(id);
        }
        self.service.persist_all();
    }

    /// Starts all paused or queued transfers (honoring kill-switch and quota policies).
    pub fn resume_all_paused(&mut self) {
        let ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| matches!(d.status(), DownloadStatus::Paused | DownloadStatus::Queued))
            .map(Download::id)
            .collect();
        for id in ids {
            self.start_task(id);
        }
    }

    /// Updates the global HTTP rate limit (`bytes/sec`, `0` = unlimited).
    pub fn set_global_rate_limit(&mut self, limit: RateLimit) {
        self.rate_limit_tx.send_replace(limit.as_option());
    }

    /// Toggles between [`ThemeMode::Dark`] and [`ThemeMode::Light`].
    pub fn toggle_theme(&mut self) {
        self.theme = match self.theme {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
    }

    /// Appends one aggregate download speed sample (`bytes/sec`) to the 40-sample ring buffer.
    pub fn record_speed_sample(&mut self, speed_bps: u64) {
        if self.speed_history.len() >= MAX_SPEED_SAMPLES {
            self.speed_history.pop_front();
        }
        self.speed_history.push_back(speed_bps);
    }

    /// Enforces an active VPN Kill-Switch against `interfaces`.
    pub fn enforce_kill_switch_with_interfaces(&mut self, interfaces: &[NetworkInterfaceInfo]) {
        if let KillSwitchDecision::Block { reason } = self.service.evaluate_kill_switch(interfaces)
        {
            self.pause_all_active();
            self.last_error = Some(reason.clone());
            self.status_message = Some(reason);
        }
    }

    /// Pauses active transfers when the monthly quota is exceeded and auto-pause is enabled.
    pub fn enforce_quota_policy(&mut self) {
        if !self.service.quota_policy().auto_pause_on_limit {
            return;
        }
        if let QuotaStatus::Exceeded {
            used_bytes,
            limit_bytes,
        } = self.service.quota_status()
        {
            self.pause_all_active();
            self.last_error = Some(format!(
                "Monthly quota reached ({} / {}); active transfers paused.",
                format_bytes(used_bytes),
                format_bytes(limit_bytes)
            ));
        }
    }

    /// Drains background transfer/telemetry events and enforces periodic policies while active.
    pub fn tick_background(&mut self) -> bool {
        let mut changed = self.drain_transfer_events();
        if !self.active_cancels.is_empty() {
            if self.last_speed_sample_at.elapsed() >= Duration::from_secs(1) {
                let total_bps: u64 = self
                    .service
                    .list_downloads()
                    .iter()
                    .map(Download::speed_bytes_per_sec)
                    .sum();
                self.record_speed_sample(total_bps);
                self.last_speed_sample_at = Instant::now();
                changed = true;
            }
            if self.service.network_policy().kill_switch_enabled
                && self.last_kill_switch_check.elapsed() >= Duration::from_secs(3)
            {
                self.last_kill_switch_check = Instant::now();
                let interfaces = list_network_interfaces();
                self.enforce_kill_switch_with_interfaces(&interfaces);
                changed = true;
            }
        }
        changed
    }

    /// Returns true while any HTTP or BitTorrent worker task is active.
    pub fn has_active_transfers(&self) -> bool {
        !self.active_cancels.is_empty()
    }

    /// Cancels workers and persists all application state before shutdown.
    pub fn shutdown(&mut self) {
        for (_, tx) in self.active_cancels.drain() {
            let _ = tx.send(true);
        }
        let _ = self.drain_transfer_events();
        self.service.persist_all();
    }

    /// Builds the complete immutable [`DesktopSnapshot`] sent to the frontend.
    pub fn snapshot(&self) -> DesktopSnapshot {
        let all = self.service.list_downloads();
        let counts = compute_counts(all);
        let query_lower = self.search_query.trim().to_ascii_lowercase();
        let downloads: Vec<DownloadCardDto> = all
            .iter()
            .filter(|dl| section_matches(&self.active_section, dl.status()))
            .filter(|dl| {
                query_lower.is_empty() || dl.name().to_ascii_lowercase().contains(&query_lower)
            })
            .map(|dl| self.build_card_dto(dl))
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
        let policy = self.service.network_policy();
        let qpolicy = self.service.quota_policy();
        let schedules = self
            .service
            .schedules()
            .iter()
            .map(|r| ScheduleViewDto {
                id: r.id,
                name: r.name.clone(),
                enabled: r.enabled,
                start: r.start.to_string(),
                end: r.end.to_string(),
                action: format!("{:?}", r.action),
            })
            .collect();

        DesktopSnapshot {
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
            status_message: self.status_message.clone(),
            downloads,
            pending_torrent: self.pending_torrent.clone(),
            artwork_revisions: self
                .artwork_revisions
                .iter()
                .map(|(k, v)| (k.as_u64(), *v))
                .collect(),
            rate_limit_bps: *self.rate_limit_tx.borrow(),
            max_concurrent: self.service.queue_policy().max_concurrent(),
            monthly_limit_bytes: qpolicy.monthly_limit_bytes,
            auto_pause_on_limit: qpolicy.auto_pause_on_limit,
            seeding_policy: match self.service.seeding_policy() {
                SeedingPolicy::SeedUntilStopped => String::from("seed_until_stopped"),
                SeedingPolicy::StopOnCompletion => String::from("stop_on_completion"),
            },
            schedules,
            network_policy: NetworkPolicyDto {
                kill_switch_enabled: policy.kill_switch_enabled,
                required_interface: policy.required_interface.clone(),
                proxy_url_redacted: policy.proxy_url.as_deref().map(redact_proxy_url),
                disable_dht_on_proxy: policy.disable_dht_on_proxy,
            },
            detected_interfaces: self
                .detected_interfaces
                .iter()
                .map(|i| InterfaceViewDto {
                    name: i.name.clone(),
                    is_up: i.is_up,
                    is_vpn_like: i.is_vpn_like,
                })
                .collect(),
            os_paths: OsPathsViewDto {
                data_dir: self.os_paths.data_dir.display().to_string(),
                config_dir: self.os_paths.config_dir.display().to_string(),
                db_path: self.os_paths.db_path.display().to_string(),
                default_downloads_dir: self.os_paths.default_downloads_dir.display().to_string(),
            },
        }
    }

    /// Serializes [`DesktopSnapshot`] to JSON for WebView injection.
    pub fn snapshot_json(&self) -> String {
        serde_json::to_string(&self.snapshot())
            .unwrap_or_else(|_| String::from("{\"last_error\":\"state serialization failed\"}"))
    }

    fn sync_artwork_title(&self, id: DownloadId) {
        if let Some(dl) = self.service.list_downloads().iter().find(|d| d.id() == id)
            && let Ok(mut guard) = self.artwork_shared.lock()
        {
            guard.titles.insert(id, dl.name().to_owned());
        }
    }

    fn bump_artwork_revision(&mut self, id: DownloadId) {
        let entry = self.artwork_revisions.entry(id).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    fn spawn_artwork_fetch(&self, id: DownloadId, force: bool) {
        if (!self.auto_fetch_artwork && !force) || self.artwork_resolver.is_none() {
            return;
        }
        if self.service.network_policy().kill_switch_enabled
            && matches!(
                self.service
                    .evaluate_kill_switch(&list_network_interfaces()),
                KillSwitchDecision::Block { .. }
            )
        {
            return;
        }
        let Some(resolver) = self.artwork_resolver.clone() else {
            return;
        };
        let Some(title) = self
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .map(|d| d.name().to_owned())
        else {
            return;
        };
        let Some(runtime) = &self.runtime else {
            return;
        };
        let proxy = self.event_proxy.clone();
        runtime.spawn(async move {
            if resolver.fetch_and_cache(id, &title).await.is_ok()
                && let Some(p) = proxy
            {
                let _ = p.send_event(UserEvent::ArtworkReady(id));
            }
        });
    }

    fn spawn_browse_dialog(&self) {
        let Some(proxy) = self.event_proxy.clone() else {
            return;
        };
        std::thread::spawn(move || {
            if let Some(path) = pick_torrent_file_dialog() {
                let _ = proxy.send_event(UserEvent::BrowseResult(path));
            }
        });
    }

    fn pause_one(&mut self, id: DownloadId) {
        self.cancel_task(id);
        self.last_error = self
            .service
            .pause_download(id)
            .err()
            .map(|err| err.to_string());
    }

    fn stop_one(&mut self, id: DownloadId) {
        self.cancel_task(id);
        self.last_error = self
            .service
            .stop_download(id)
            .err()
            .map(|err| err.to_string());
    }

    fn set_priority(&mut self, id: u64, priority: &str) {
        let prio = match priority.to_ascii_lowercase().as_str() {
            "low" => Priority::Low,
            "high" => Priority::High,
            _ => Priority::Normal,
        };
        self.last_error = self
            .service
            .set_priority(DownloadId::new(id), prio)
            .err()
            .map(|err| err.to_string());
    }

    fn remove_download(&mut self, id: DownloadId, delete_files: bool) {
        self.cancel_task(id);
        self.resume_meta.remove(&id);
        self.torrent_files.remove(&id);
        self.torrent_telemetry.remove(&id);
        self.torrent_file_progress.remove(&id);
        if let Ok(mut guard) = self.artwork_shared.lock() {
            guard.titles.remove(&id);
        }
        if let (Some(adapter), Some(runtime)) = (self.torrent_adapter.get().cloned(), &self.runtime)
        {
            runtime.spawn(async move {
                let _ = adapter.remove(id, delete_files).await;
            });
        }
        let mode = if delete_files {
            RemoveMode::DeleteFiles
        } else {
            RemoveMode::KeepFiles
        };
        match self.service.remove_download(id, mode) {
            Ok(_) => {
                if self.selected_id == Some(id) {
                    self.selected_id = self.service.list_downloads().first().map(Download::id);
                }
            }
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    fn sync_torrent_file_selection(&mut self, id: DownloadId) {
        let Some(entries) = self.torrent_files.get(&id) else {
            return;
        };
        let selected_indices: Vec<usize> = entries
            .iter()
            .filter(|e| e.selected)
            .map(|e| e.index)
            .collect();
        let summary = summarize_torrent_files(entries);
        self.service.save_torrent_selection(id, &selected_indices);
        self.service
            .update_download_total(id, Some(summary.selected_bytes));

        if let (Some(adapter), Some(runtime)) = (self.torrent_adapter.get().cloned(), &self.runtime)
            && adapter.is_managed(id)
        {
            runtime.spawn(async move {
                let _ = adapter.update_selected_files(id, &selected_indices).await;
            });
        }
    }

    fn start_next_queued(&mut self) {
        if matches!(self.service.quota_status(), QuotaStatus::Exceeded { .. })
            && self.service.quota_policy().auto_pause_on_limit
        {
            return;
        }
        for id in self.service.next_queued_to_start() {
            self.start_task(id);
        }
    }

    fn cancel_task(&mut self, id: DownloadId) {
        if let Some(cancel_tx) = self.active_cancels.remove(&id) {
            let _ = cancel_tx.send(true);
        }
    }

    fn start_task(&mut self, id: DownloadId) {
        if self.service.network_policy().kill_switch_enabled
            && let KillSwitchDecision::Block { reason } = self
                .service
                .evaluate_kill_switch(&list_network_interfaces())
        {
            self.last_error = Some(reason);
            return;
        }
        if let Err(err) = self.service.start_download(id) {
            self.last_error = Some(err.to_string());
            return;
        }
        let Some(dl) = self.service.list_downloads().iter().find(|d| d.id() == id) else {
            return;
        };
        let kind = dl.kind();
        let Some(source) = dl.source_url().map(ToOwned::to_owned) else {
            return;
        };
        let name = dl.name().to_owned();
        let Some(runtime_handle) = self.runtime.as_ref().map(|r| r.handle().clone()) else {
            self.last_error = Some(String::from("background runtime is unavailable"));
            return;
        };

        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_cancels.insert(id, cancel_tx);
        let save_dir = PathBuf::from(self.save_dir.trim());
        let events_tx = self.event_tx.clone();

        match kind {
            DownloadKind::Http => {
                self.spawn_http_worker(
                    id,
                    source,
                    name,
                    save_dir,
                    cancel_rx,
                    events_tx,
                    &runtime_handle,
                );
            }
            DownloadKind::Torrent => {
                self.spawn_torrent_worker(
                    id,
                    source,
                    name,
                    save_dir,
                    cancel_rx,
                    events_tx,
                    &runtime_handle,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_http_worker(
        &mut self,
        id: DownloadId,
        source: String,
        name: String,
        save_dir: PathBuf,
        cancel_rx: watch::Receiver<bool>,
        events_tx: mpsc::Sender<TransferEvent>,
        runtime: &tokio::runtime::Handle,
    ) {
        let downloader = match &self.downloader {
            Some(dl) => dl.clone(),
            None => {
                match HttpDownloader::with_proxy(self.service.network_policy().proxy_url.as_deref())
                {
                    Ok(dl) => dl,
                    Err(err) => {
                        self.active_cancels.remove(&id);
                        self.last_error = Some(err);
                        let _ = self.service.pause_download(id);
                        return;
                    }
                }
            }
        };
        let resume_meta = self
            .resume_meta
            .get(&id)
            .cloned()
            .or_else(|| self.service.load_resume_meta(id))
            .unwrap_or_default();
        let rate_rx = self.rate_limit_tx.subscribe();
        runtime.spawn(async move {
            let _ = downloader
                .download_with_limit(
                    id,
                    &source,
                    &save_dir,
                    &name,
                    resume_meta,
                    cancel_rx,
                    Some(rate_rx),
                    events_tx,
                )
                .await;
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_torrent_worker(
        &mut self,
        id: DownloadId,
        source: String,
        name: String,
        save_dir: PathBuf,
        mut cancel_rx: watch::Receiver<bool>,
        events_tx: mpsc::Sender<TransferEvent>,
        runtime: &tokio::runtime::Handle,
    ) {
        let cell = Arc::clone(&self.torrent_adapter);
        let telemetry_tx = self.telemetry_tx.clone();
        let seeding_policy = self.service.seeding_policy();
        let network_policy = self.service.network_policy().clone();
        let only_files: Option<Vec<usize>> = self.torrent_files.get(&id).map(|entries| {
            entries
                .iter()
                .filter(|entry| entry.selected)
                .map(|entry| entry.index)
                .collect()
        });
        runtime.spawn(async move {
            let adapter = match cell
                .get_or_try_init(|| {
                    TorrentAdapter::with_network_policy(save_dir.clone(), false, &network_policy)
                })
                .await
            {
                Ok(a) => a.clone(),
                Err(err) => {
                    let _ = events_tx
                        .send(TransferEvent::Failed { id, error: err })
                        .await;
                    return;
                }
            };
            let add_res = if adapter.is_managed(id) {
                adapter.resume(id).await
            } else if source.starts_with("magnet:?") {
                adapter
                    .add_magnet(id, &source, only_files)
                    .await
                    .map(|_| ())
            } else {
                adapter
                    .add_torrent_file(id, Path::new(&source), only_files)
                    .await
                    .map(|_| ())
            };
            if let Err(err) = add_res {
                let _ = events_tx
                    .send(TransferEvent::Failed { id, error: err })
                    .await;
                return;
            }
            poll_torrent_loop(
                adapter,
                id,
                save_dir,
                name,
                seeding_policy,
                &mut cancel_rx,
                telemetry_tx,
                events_tx,
            )
            .await;
        });
    }

    fn drain_transfer_events(&mut self) -> bool {
        let mut saw_event = false;
        while let Ok((id, peers, up_bps, file_progress)) = self.telemetry_rx.try_recv() {
            self.torrent_telemetry.insert(id, (peers, up_bps));
            if !file_progress.is_empty() {
                self.torrent_file_progress.insert(id, file_progress);
            }
            saw_event = true;
        }
        while let Ok(event) = self.event_rx.try_recv() {
            saw_event = true;
            self.service.apply_transfer_event(&event);
            match event {
                TransferEvent::Progress(_) => {}
                TransferEvent::Completed { id, .. } => {
                    self.active_cancels.remove(&id);
                    self.resume_meta.remove(&id);
                }
                TransferEvent::Paused {
                    id, resume_meta, ..
                } => {
                    self.active_cancels.remove(&id);
                    self.service.save_resume_meta(id, &resume_meta);
                    self.resume_meta.insert(id, resume_meta);
                }
                TransferEvent::Failed { id, error } => {
                    self.active_cancels.remove(&id);
                    self.last_error = Some(error);
                }
            }
        }
        if saw_event {
            self.enforce_quota_policy();
            if self.last_persist_at.elapsed() >= Duration::from_secs(2) {
                self.service.persist_all();
                self.last_persist_at = Instant::now();
            }
            self.start_next_queued();
        }
        saw_event
    }

    fn update_quota_policy(&mut self, monthly_limit_bytes: Option<u64>, auto_pause_on_limit: bool) {
        let mut policy = self.service.quota_policy().clone();
        policy.monthly_limit_bytes = monthly_limit_bytes;
        policy.auto_pause_on_limit = auto_pause_on_limit;
        self.service.set_quota_policy(policy);
        self.enforce_quota_policy();
        self.status_message = Some(String::from("Quota policy updated."));
    }

    fn update_seeding_policy(&mut self, raw: &str) {
        let policy = if raw == "stop_on_completion" {
            SeedingPolicy::StopOnCompletion
        } else {
            SeedingPolicy::SeedUntilStopped
        };
        self.service.set_seeding_policy(policy);
    }

    fn add_schedule_preset(&mut self, preset: &str) {
        match preset {
            "night_owl" => {
                if let (Some(start), Some(end)) = (LocalTime::new(23, 0), LocalTime::new(6, 0)) {
                    self.service.add_schedule(ScheduleRule {
                        id: 0,
                        name: String::from("Night Owl"),
                        enabled: true,
                        weekdays_mask: ALL_WEEKDAYS,
                        start,
                        end,
                        action: ScheduleAction::Allow,
                    });
                }
            }
            "work_hours" => {
                if let (Some(start), Some(end)) = (LocalTime::new(9, 0), LocalTime::new(17, 0)) {
                    self.service.add_schedule(ScheduleRule {
                        id: 0,
                        name: String::from("Work Hours"),
                        enabled: true,
                        weekdays_mask: ALL_WEEKDAYS,
                        start,
                        end,
                        action: ScheduleAction::Limited {
                            download_bps: Some(500 * 1024),
                            upload_bps: None,
                        },
                    });
                }
            }
            "evening_peak" => {
                if let (Some(start), Some(end)) = (LocalTime::new(19, 0), LocalTime::new(23, 0)) {
                    self.service.add_schedule(ScheduleRule {
                        id: 0,
                        name: String::from("Evening Peak"),
                        enabled: true,
                        weekdays_mask: ALL_WEEKDAYS,
                        start,
                        end,
                        action: ScheduleAction::Pause,
                    });
                }
            }
            _ => {}
        }
    }

    fn apply_network_policy(
        &mut self,
        kill_switch_enabled: bool,
        required_interface: String,
        proxy_url: String,
        disable_dht_on_proxy: bool,
    ) {
        let policy = NetworkPolicy {
            kill_switch_enabled,
            required_interface: Some(required_interface),
            proxy_url: Some(proxy_url),
            disable_dht_on_proxy,
        };
        if let Err(err) = self.service.set_network_policy(policy) {
            self.last_error = Some(err);
            return;
        }
        let saved = self.service.network_policy().clone();
        self.downloader = HttpDownloader::with_proxy(saved.proxy_url.as_deref()).ok();
        let art_dir = self.os_paths.data_dir.join("artwork");
        self.artwork_resolver = ArtworkResolver::new(art_dir, saved.proxy_url.as_deref()).ok();
        if let Ok(mut guard) = self.artwork_shared.lock() {
            guard.resolver = self.artwork_resolver.clone();
        }
        if self.active_cancels.is_empty() {
            self.torrent_adapter = Arc::new(OnceCell::new());
            self.status_message = Some(String::from("Network privacy policy saved."));
        } else {
            self.status_message = Some(String::from(
                "Policy saved. Pause active torrents to apply new binding/proxy.",
            ));
        }
    }

    fn install_desktop_entry(&mut self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("biotorrent"));
        let apps_dir = AppPaths::linux_applications_dir();
        match install_linux_desktop_entry(&apps_dir, &exe) {
            Ok(path) => {
                register_linux_mime_defaults("rustorrent.desktop");
                self.status_message = Some(format!(
                    "Installed {} and registered .torrent/magnet handlers.",
                    path.display()
                ));
            }
            Err(err) => self.last_error = Some(err),
        }
    }

    fn set_autostart(&mut self, enabled: bool) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("biotorrent"));
        let dir = AppPaths::linux_autostart_dir();
        match set_linux_autostart(&dir, &exe, enabled) {
            Ok(()) => {
                self.status_message = Some(String::from(if enabled {
                    "Autostart enabled."
                } else {
                    "Autostart disabled."
                }));
            }
            Err(err) => self.last_error = Some(err),
        }
    }

    fn build_card_dto(&self, dl: &Download) -> DownloadCardDto {
        let id = dl.id();
        let (peers, upload_bps) = self.torrent_telemetry.get(&id).copied().unwrap_or((0, 0));
        let file_prog = self.torrent_file_progress.get(&id);
        let summary = self
            .torrent_files
            .get(&id)
            .map(|entries| summarize_torrent_files(entries));

        let files: Vec<TorrentFileDto> = self
            .torrent_files
            .get(&id)
            .map(|entries| {
                entries
                    .iter()
                    .map(|entry| {
                        let done_bytes = file_prog
                            .and_then(|v| v.get(entry.index).copied())
                            .unwrap_or(0)
                            .min(entry.length_bytes);
                        let progress_percent = if entry.length_bytes > 0 {
                            (done_bytes as f32 / entry.length_bytes as f32 * 100.0)
                                .clamp(0.0, 100.0)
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

        let (selected_bytes, full_bytes) = match summary {
            Some(s) => (Some(s.selected_bytes), Some(s.full_bytes)),
            None => (None, dl.bytes_total()),
        };
        let target_total = selected_bytes
            .filter(|&b| b > 0)
            .or_else(|| dl.bytes_total());
        let progress_percent = if dl.status() == DownloadStatus::Checking {
            dl.progress_fraction().unwrap_or(0.0) * 100.0
        } else {
            target_total.filter(|&t| t > 0).map_or(0.0, |t| {
                (dl.bytes_done() as f32 / t as f32 * 100.0).clamp(0.0, 100.0)
            })
        };
        let size_label = match summary {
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
        };
        let eta_label = format_eta(dl.bytes_done(), target_total, dl.speed_bytes_per_sec());
        let rev = self.artwork_revisions.get(&id).copied().unwrap_or(0);
        let category = parse_media_title(dl.name()).category;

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
            speed_bps: dl.speed_bytes_per_sec(),
            upload_bps,
            peers,
            eta_label,
            size_label,
            priority: dl.priority().to_string(),
            artwork_url: format!("artwork/{}?v={rev}", id.as_u64()),
            category,
            files,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn poll_torrent_loop(
    adapter: TorrentAdapter,
    id: DownloadId,
    save_dir: PathBuf,
    name: String,
    seeding_policy: SeedingPolicy,
    cancel_rx: &mut watch::Receiver<bool>,
    telemetry_tx: mpsc::Sender<TorrentTelemetry>,
    events_tx: mpsc::Sender<TransferEvent>,
) {
    let mut last_fetched: u64 = 0;
    loop {
        if *cancel_rx.borrow() {
            let _ = adapter.pause(id).await;
            let snap = adapter.stats_snapshot(id);
            let bytes_done = snap.as_ref().map_or(0, |s| s.bytes_done);
            let final_delta = snap
                .as_ref()
                .map_or(0, |s| s.fetched_bytes.saturating_sub(last_fetched));
            let _ = events_tx
                .send(TransferEvent::Paused {
                    id,
                    bytes_done,
                    resume_meta: HttpResumeMeta::default(),
                    downloaded_delta: final_delta,
                })
                .await;
            break;
        }
        let mut poll_ms = 500;
        if let Some(snap) = adapter.stats_snapshot(id) {
            let delta = snap.fetched_bytes.saturating_sub(last_fetched);
            last_fetched = snap.fetched_bytes;
            if snap.is_checking {
                poll_ms = 150;
            }
            let speed = if snap.is_checking {
                0
            } else {
                snap.download_speed_bps
            };
            let _ = telemetry_tx.try_send((
                id,
                snap.peers_live,
                snap.upload_speed_bps,
                snap.file_progress.clone(),
            ));
            let _ = events_tx.try_send(TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: snap.bytes_done,
                bytes_total: (snap.bytes_total > 0).then_some(snap.bytes_total),
                speed_bytes_per_sec: speed,
                downloaded_delta: delta,
                is_checking: snap.is_checking,
            }));
            if snap.finished {
                if seeding_policy == SeedingPolicy::StopOnCompletion {
                    let _ = adapter.pause(id).await;
                }
                let _ = events_tx
                    .send(TransferEvent::Completed {
                        id,
                        final_path: save_dir.join(&name),
                        bytes_total: snap.bytes_total,
                        downloaded_delta: 0,
                    })
                    .await;
                break;
            }
        }
        tokio::select! {
            _ = cancel_rx.changed() => {}
            _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
        }
    }
}

type RestoredMeta = (
    HashMap<DownloadId, Vec<TorrentFileEntry>>,
    HashMap<DownloadId, HttpResumeMeta>,
    HashMap<DownloadId, String>,
);

fn restore_persisted_metadata<S: DownloadStore>(service: &AppService<S>) -> RestoredMeta {
    let mut torrent_files = HashMap::new();
    let mut resume_meta = HashMap::new();
    let mut titles = HashMap::new();
    for dl in service.list_downloads() {
        let id = dl.id();
        titles.insert(id, dl.name().to_owned());
        match dl.kind() {
            DownloadKind::Http => {
                if let Some(meta) = service.load_resume_meta(id) {
                    resume_meta.insert(id, meta);
                }
            }
            DownloadKind::Torrent => {
                if let (Some(src), Some(selected)) =
                    (dl.source_url(), service.load_torrent_selection(id))
                    && !src.starts_with("magnet:?")
                    && let Ok(bytes) = std::fs::read(src)
                    && let Ok(meta) = inspect_torrent_bytes(&bytes)
                {
                    let mut entries = meta.files;
                    for entry in &mut entries {
                        entry.selected = selected.contains(&entry.index);
                    }
                    torrent_files.insert(id, entries);
                }
            }
        }
    }
    (torrent_files, resume_meta, titles)
}

fn normalize_section(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "active" | "queued" | "paused" | "completed" | "seeding" | "settings" | "quota"
        | "schedules" | "about" => raw.trim().to_ascii_lowercase(),
        _ => String::from("all"),
    }
}

fn section_matches(section: &str, status: DownloadStatus) -> bool {
    match section {
        "active" => matches!(
            status,
            DownloadStatus::Downloading | DownloadStatus::Checking
        ),
        "queued" => status == DownloadStatus::Queued,
        "paused" => status == DownloadStatus::Paused,
        "completed" | "seeding" => status == DownloadStatus::Completed,
        _ => true,
    }
}

fn compute_counts(downloads: &[Download]) -> SectionCountsDto {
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
                counts.seeding += 1;
            }
            DownloadStatus::Stopped | DownloadStatus::Failed => {}
        }
    }
    counts
}

fn serve_protocol_request(
    uri_path: &str,
    shared: &Arc<Mutex<ArtworkLookup>>,
) -> Response<Cow<'static, [u8]>> {
    let clean = uri_path.split('?').next().unwrap_or(uri_path);
    let (body, mime): (Cow<'static, [u8]>, &'static str) = match clean {
        "/" | "/index.html" => (Cow::Borrowed(INDEX_HTML), "text/html; charset=utf-8"),
        "/styles.css" => (Cow::Borrowed(STYLES_CSS), "text/css; charset=utf-8"),
        "/app.js" => (
            Cow::Borrowed(APP_JS),
            "application/javascript; charset=utf-8",
        ),
        "/hero.jpg" => (Cow::Borrowed(HERO_JPG), "image/jpeg"),
        path if path.starts_with("/artwork/") => {
            let raw_id = path.trim_start_matches("/artwork/");
            let (bytes, content_type) = serve_artwork_bytes(raw_id, shared);
            (Cow::Owned(bytes), content_type)
        }
        _ => {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(header::CONTENT_TYPE, "text/plain")
                .body(Cow::Borrowed(&b"Not Found"[..]))
                .unwrap_or_default();
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap_or_default()
}

fn serve_artwork_bytes(
    raw_id: &str,
    shared: &Arc<Mutex<ArtworkLookup>>,
) -> (Vec<u8>, &'static str) {
    let id = raw_id.parse::<u64>().ok().map(DownloadId::new);
    if let (Some(id), Ok(guard)) = (id, shared.lock()) {
        if let Some(resolver) = &guard.resolver
            && let Some(hit) = resolver.cached_artwork(id)
        {
            return hit;
        }
        let title = guard
            .titles
            .get(&id)
            .map(String::as_str)
            .unwrap_or("BioTorrent");
        let parsed = parse_media_title(title);
        return (
            fallback_svg(title, parsed.category).into_bytes(),
            "image/svg+xml",
        );
    }
    (
        fallback_svg("BioTorrent", MediaCategory::Generic).into_bytes(),
        "image/svg+xml",
    )
}

/// Opens the native `wry` + `tao` desktop window with the Ember Glassmorphism WebView UI.
///
/// # Errors
///
/// Returns an error string if window or WebView creation fails.
pub fn launch_window<S: DownloadStore + 'static>(service: AppService<S>) -> Result<(), String> {
    launch_window_with_torrent(service, None)
}

/// Opens the desktop window and, when `initial_torrent` is `Some`, opens the `.torrent`
/// file-selection modal immediately on startup.
///
/// # Errors
///
/// Returns an error string if window or WebView creation fails.
pub fn launch_window_with_torrent<S: DownloadStore + 'static>(
    service: AppService<S>,
    initial_torrent: Option<PathBuf>,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let mut app = DesktopApp::new(service);
    app.set_event_proxy(proxy.clone());
    if let Some(path) = initial_torrent {
        app.open_torrent_preview(&path);
    }

    let window = WindowBuilder::new()
        .with_title("BioTorrent")
        .with_inner_size(LogicalSize::new(1280.0, 780.0))
        .with_min_inner_size(LogicalSize::new(920.0, 600.0))
        .build(&event_loop)
        .map_err(|err| format!("failed to create window: {err}"))?;

    let artwork_shared = Arc::clone(&app.artwork_shared);
    let ipc_proxy = proxy.clone();
    let drop_proxy = proxy;

    #[cfg(target_os = "windows")]
    let entry_url = "http://biotorrent.localhost/";
    #[cfg(not(target_os = "windows"))]
    let entry_url = "biotorrent://localhost/";

    let webview = WebViewBuilder::new()
        .with_custom_protocol(String::from("biotorrent"), move |_id, request| {
            serve_protocol_request(request.uri().path(), &artwork_shared)
        })
        .with_ipc_handler(move |request| {
            let _ = ipc_proxy.send_event(UserEvent::Ipc(request.body().to_owned()));
        })
        .with_drag_drop_handler(move |event| {
            if let DragDropEvent::Drop { paths, .. } = event
                && let Some(torrent_path) = paths.into_iter().find(|p| {
                    p.extension()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
                })
            {
                let _ = drop_proxy.send_event(UserEvent::FileDrop(torrent_path));
            }
            false
        })
        .with_url(entry_url)
        .build(&window)
        .map_err(|err| format!("failed to build WebView: {err}"))?;

    let push_state = |app: &DesktopApp<S>, webview: &wry::WebView| {
        let json = app.snapshot_json();
        let script = format!("if(window.__biotorrentUpdate){{window.__biotorrentUpdate({json});}}");
        let _ = webview.evaluate_script(&script);
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = if app.has_active_transfers() {
            ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200))
        } else {
            ControlFlow::Wait
        };

        match event {
            Event::UserEvent(UserEvent::Ipc(msg)) => {
                app.handle_ipc_json(&msg);
                push_state(&app, &webview);
            }
            Event::UserEvent(UserEvent::FileDrop(path))
            | Event::UserEvent(UserEvent::BrowseResult(path)) => {
                app.open_torrent_preview(&path);
                push_state(&app, &webview);
            }
            Event::UserEvent(UserEvent::ArtworkReady(id)) => {
                app.bump_artwork_revision(id);
                push_state(&app, &webview);
            }
            Event::MainEventsCleared if app.tick_background() => {
                push_state(&app, &webview);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                app.shutdown();
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

fn pick_torrent_file_dialog() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Select a .torrent file",
                "--file-filter=Torrent files (*.torrent) | *.torrent",
            ])
            .output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        if let Ok(out) = std::process::Command::new("kdialog")
            .args(["--getopenfilename", ".", "*.torrent"])
            .output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        None
    }
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Filter = 'Torrent files (*.torrent)|*.torrent'; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }";
        if let Ok(out) = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", script])
            .output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("osascript")
            .args([
                "-e",
                "POSIX path of (choose file of type {\"torrent\"} with prompt \"Select a .torrent file\")",
            ])
            .output()
            && out.status.success()
        {
            let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::InMemoryStore;

    fn bencode_bytes(raw: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", raw.len()).into_bytes();
        out.extend_from_slice(raw);
        out
    }

    fn make_synthetic_multifile_torrent(name: &str, files: &[(&str, u64)]) -> Vec<u8> {
        let mut info = Vec::new();
        info.push(b'd');
        info.extend_from_slice(&bencode_bytes(b"files"));
        info.push(b'l');
        for (file_name, len) in files {
            info.push(b'd');
            info.extend_from_slice(&bencode_bytes(b"length"));
            info.extend_from_slice(format!("i{len}e").as_bytes());
            info.extend_from_slice(&bencode_bytes(b"path"));
            info.push(b'l');
            info.extend_from_slice(&bencode_bytes(file_name.as_bytes()));
            info.push(b'e');
            info.push(b'e');
        }
        info.push(b'e');
        info.extend_from_slice(&bencode_bytes(b"name"));
        info.extend_from_slice(&bencode_bytes(name.as_bytes()));
        info.extend_from_slice(&bencode_bytes(b"piece length"));
        info.extend_from_slice(b"i16384e");
        info.extend_from_slice(&bencode_bytes(b"pieces"));
        info.extend_from_slice(&bencode_bytes(&[0x11u8; 20]));
        info.push(b'e');

        let mut root = Vec::new();
        root.push(b'd');
        root.extend_from_slice(&bencode_bytes(b"info"));
        root.extend_from_slice(&info);
        root.push(b'e');
        root
    }

    #[test]
    fn desktop_app_adds_pauses_resumes_and_handles_invalid_ipc() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.handle_ipc_json(
            r#"{"cmd":"add_download","input":"https://example.com/ubuntu.iso","kind":"http"}"#,
        );
        assert_eq!(app.snapshot().counts.all, 1);

        app.handle_ipc_json(r#"{"cmd":"pause_all"}"#);
        assert_eq!(app.snapshot().counts.paused, 1);

        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert!(app.snapshot().counts.active == 1 || app.snapshot().counts.queued == 1);

        app.handle_ipc_json("{bad-json");
        assert!(app.snapshot().last_error.is_some());
        app.shutdown();
    }

    #[test]
    fn torrent_preview_and_per_file_selection_work_end_to_end() {
        let path =
            std::env::temp_dir().join(format!("biotorrent-webview-{}.torrent", std::process::id()));
        std::fs::write(
            &path,
            make_synthetic_multifile_torrent(
                "ResidentEvil4",
                &[("bin1.pak", 2048), ("bonus.mp4", 4096)],
            ),
        )
        .expect("write torrent");

        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.open_torrent_preview(&path);
        assert!(app.pending_torrent.is_some());

        app.confirm_pending_torrent(&[0]);
        let id = app.service.list_downloads()[0].id();
        app.cancel_task(id);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(2048));
        assert_eq!(app.snapshot().downloads[0].full_bytes, Some(6144));

        app.toggle_torrent_file(id, 1, true);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(6144));

        app.set_all_torrent_files(id, false);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(0));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn network_policy_and_speed_history_enforce_invariants() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.apply_network_policy(
            true,
            String::from("wg0"),
            String::from("http://127.0.0.1:8080"),
            true,
        );
        assert!(app.service.network_policy().kill_switch_enabled);
        app.enforce_kill_switch_with_interfaces(&[NetworkInterfaceInfo {
            name: String::from("eth0"),
            is_up: true,
            is_vpn_like: false,
        }]);
        assert!(app.last_error.as_deref().is_some_and(|e| e.contains("wg0")));

        for i in 1..=50_u64 {
            app.record_speed_sample(i * 100);
        }
        assert_eq!(app.speed_history.len(), MAX_SPEED_SAMPLES);
        assert_eq!(app.speed_history.front(), Some(&1100));
    }

    #[test]
    fn toggle_theme_switches_snapshot_theme_label() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        assert_eq!(app.snapshot().theme, "dark");
        app.toggle_theme();
        assert_eq!(app.snapshot().theme, "light");
    }

    #[test]
    fn serve_protocol_serves_embedded_assets_and_svg_fallback() {
        let shared = Arc::new(Mutex::new(ArtworkLookup {
            resolver: None,
            titles: HashMap::from([(DownloadId::new(1), String::from("Elden Ring"))]),
        }));
        let html = serve_protocol_request("/", &shared);
        assert_eq!(html.status(), StatusCode::OK);
        let art = serve_protocol_request("/artwork/1?v=2", &shared);
        assert_eq!(art.status(), StatusCode::OK);
        assert!(String::from_utf8_lossy(art.body()).contains("<svg"));
        let missing = serve_protocol_request("/nope", &shared);
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}
