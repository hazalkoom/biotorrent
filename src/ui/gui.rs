//! Desktop GUI shell built with `eframe` / `egui`.
//!
//! Express.js + React mental model:
//! - Think of this module as a thin immediate-mode view that talks to [`AppService`] instead of
//!   a database. Background HTTP downloads run on a `tokio` runtime and send `TransferEvent`s
//!   back over a bounded `mpsc` channel; the UI drains those events on each frame without ever
//!   blocking on network or disk I/O.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use tokio::sync::{OnceCell, mpsc, watch};

use crate::adapters::http::{HttpDownloader, HttpResumeMeta, TransferEvent, TransferProgress};
use crate::adapters::os::{
    AppPaths, install_linux_desktop_entry, list_network_interfaces, open_folder_in_file_manager,
    register_linux_mime_defaults, set_linux_autostart,
};
use crate::adapters::torrent::{TorrentAdapter, inspect_torrent_bytes};
use crate::application::{AppService, DownloadStore, RemoveMode};
use crate::domain::network::{KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy};
use crate::domain::quota::{QuotaStatus, RateLimit};
use crate::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy,
};
use crate::domain::{
    Download, DownloadId, DownloadKind, DownloadStatus, Priority, TorrentFileEntry,
    TorrentSizeSummary, format_bytes, format_eta, summarize_torrent_files,
};
pub use crate::ui::theme::ThemeMode;
use crate::ui::theme::{
    ThemePalette, accent_button, apply_ember_theme, circle_action_button, paint_brand_mark,
    paint_progress_bar, paint_speed_sparkline, palette, pill_button, status_pill,
};

const MAX_SPEED_SAMPLES: usize = 40;

/// Left-sidebar navigation filter for the download list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NavSection {
    /// Show every download regardless of status.
    #[default]
    All,
    /// Show downloads currently transferring (`Downloading`).
    Active,
    /// Show downloads waiting in the queue (`Queued`).
    Queued,
    /// Show paused downloads (`Paused`).
    Paused,
    /// Show finished downloads (`Completed`).
    Completed,
    /// Dedicated Bandwidth & Quota configuration and counters screen.
    Quota,
    /// Time-based schedule rules screen.
    Schedules,
    /// Application paths, theme, and opt-in OS integration settings.
    Settings,
}

impl NavSection {
    const ALL_SECTIONS: [Self; 8] = [
        Self::All,
        Self::Active,
        Self::Queued,
        Self::Paused,
        Self::Completed,
        Self::Quota,
        Self::Schedules,
        Self::Settings,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All downloads",
            Self::Active => "Active",
            Self::Queued => "Queued",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
            Self::Quota => "Bandwidth & Quota",
            Self::Schedules => "Schedules",
            Self::Settings => "Settings",
        }
    }

    const fn matches(self, status: DownloadStatus) -> bool {
        match self {
            Self::All | Self::Quota | Self::Schedules | Self::Settings => true,
            Self::Active => matches!(
                status,
                DownloadStatus::Downloading | DownloadStatus::Checking
            ),
            Self::Queued => matches!(status, DownloadStatus::Queued),
            Self::Paused => matches!(status, DownloadStatus::Paused),
            Self::Completed => matches!(status, DownloadStatus::Completed),
        }
    }
}

/// Action requested by clicking a widget during a UI frame.
///
/// Why this exists (borrow-checker rule):
/// While we iterate over `self.filtered_downloads()`, `self.service` is immutably borrowed.
/// Rust forbids mutating `self.service` inside that same loop. Collecting the clicked
/// `UiAction` first and applying it *after* the UI panels finish rendering keeps borrowing
/// clean and explicit.
enum UiAction {
    Start(DownloadId),
    Pause(DownloadId),
    Stop(DownloadId),
    SetPriority(DownloadId, Priority),
    RequestRemove(DownloadId),
    ConfirmRemove(RemoveMode),
    CancelRemove,
    Select(DownloadId),
    PauseAll,
    ResumeAll,
    ToggleTorrentFile(DownloadId, usize, bool),
    SetAllTorrentFiles(DownloadId, bool),
    OpenFolder,
}

/// Parsed `.torrent` metadata and file selection state shown in the confirmation modal
/// before queuing a torrent download.
#[derive(Debug, Clone)]
pub struct PendingTorrentPreview {
    pub path: PathBuf,
    pub name: String,
    pub info_hash: String,
    pub total_bytes: u64,
    pub files: Vec<TorrentFileEntry>,
}

type TorrentTelemetry = (DownloadId, usize, u64, Vec<u64>);

/// Top-level `eframe` application state for Rustorrent's Milestone `0.0.3` shell.
pub struct RustorrentApp<S: DownloadStore> {
    service: AppService<S>,
    active_section: NavSection,
    theme: ThemeMode,
    search_query: String,
    save_dir_input: String,
    os_paths: AppPaths,
    os_status_msg: Option<String>,
    selected_id: Option<DownloadId>,
    pending_remove: Option<DownloadId>,
    pending_torrent: Option<PendingTorrentPreview>,
    torrent_files: HashMap<DownloadId, Vec<TorrentFileEntry>>,
    browse_tx: mpsc::Sender<PathBuf>,
    browse_rx: mpsc::Receiver<PathBuf>,
    new_name: String,
    new_kind: DownloadKind,
    last_error: Option<String>,
    runtime: Option<tokio::runtime::Runtime>,
    downloader: Option<HttpDownloader>,
    torrent_adapter: Arc<OnceCell<TorrentAdapter>>,
    event_tx: mpsc::Sender<TransferEvent>,
    event_rx: mpsc::Receiver<TransferEvent>,
    telemetry_tx: mpsc::Sender<TorrentTelemetry>,
    telemetry_rx: mpsc::Receiver<TorrentTelemetry>,
    torrent_telemetry: HashMap<DownloadId, (usize, u64)>,
    torrent_file_progress: HashMap<DownloadId, Vec<u64>>,
    rate_limit_tx: watch::Sender<Option<u64>>,
    rate_limit_kbps_input: String,
    quota_limit_mb_input: String,
    active_cancels: HashMap<DownloadId, watch::Sender<bool>>,
    resume_meta: HashMap<DownloadId, HttpResumeMeta>,
    last_persist_at: Instant,
    detected_interfaces: Vec<NetworkInterfaceInfo>,
    net_kill_switch_input: bool,
    net_interface_input: String,
    net_proxy_input: String,
    net_disable_dht_on_proxy: bool,
    last_kill_switch_check: Instant,
    kill_switch_status_msg: Option<String>,
    speed_history: VecDeque<u64>,
    last_speed_sample_at: Instant,
}

impl<S: DownloadStore> RustorrentApp<S> {
    /// Creates a new GUI state wrapping the given [`AppService`].
    pub fn new(service: AppService<S>) -> Self {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (telemetry_tx, telemetry_rx) = mpsc::channel(64);
        let (browse_tx, browse_rx) = mpsc::channel(8);
        let (rate_limit_tx, _rate_limit_rx) = watch::channel(None);
        let runtime = tokio::runtime::Runtime::new().ok();
        let net_policy = service.network_policy().clone();
        let downloader = HttpDownloader::with_proxy(net_policy.proxy_url.as_deref()).ok();
        let os_paths = AppPaths::resolve();
        let save_dir_input = os_paths
            .default_downloads_dir
            .to_string_lossy()
            .into_owned();

        let mut torrent_files = HashMap::new();
        let mut resume_meta = HashMap::new();
        for dl in service.list_downloads() {
            let id = dl.id();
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

        Self {
            service,
            active_section: NavSection::default(),
            theme: ThemeMode::default(),
            search_query: String::new(),
            save_dir_input,
            os_paths,
            os_status_msg: None,
            selected_id: None,
            pending_remove: None,
            pending_torrent: None,
            torrent_files,
            browse_tx,
            browse_rx,
            new_name: String::new(),
            new_kind: DownloadKind::Http,
            last_error: None,
            runtime,
            downloader,
            torrent_adapter: Arc::new(OnceCell::new()),
            event_tx,
            event_rx,
            telemetry_tx,
            telemetry_rx,
            torrent_telemetry: HashMap::new(),
            torrent_file_progress: HashMap::new(),
            rate_limit_tx,
            rate_limit_kbps_input: String::new(),
            quota_limit_mb_input: String::new(),
            active_cancels: HashMap::new(),
            resume_meta,
            last_persist_at: Instant::now(),
            detected_interfaces: Vec::new(),
            net_kill_switch_input: net_policy.kill_switch_enabled,
            net_interface_input: net_policy.required_interface.unwrap_or_default(),
            net_proxy_input: net_policy.proxy_url.unwrap_or_default(),
            net_disable_dht_on_proxy: net_policy.disable_dht_on_proxy,
            last_kill_switch_check: Instant::now(),
            kill_switch_status_msg: None,
            speed_history: VecDeque::with_capacity(MAX_SPEED_SAMPLES),
            last_speed_sample_at: Instant::now(),
        }
    }

    /// Validates and submits the current "Add download" form input to [`AppService`].
    ///
    /// For [`DownloadKind::Http`], validates the URL via `add_http_download` and starts the
    /// background HTTP transfer immediately when a runtime is available. For local `.torrent`
    /// files, opens the file-selection preview modal instead of starting immediately.
    pub fn submit_new_download(&mut self) {
        let trimmed = self.new_name.trim().to_string();
        if self.new_kind == DownloadKind::Torrent && !trimmed.starts_with("magnet:?") {
            self.open_torrent_preview(Path::new(&trimmed));
            return;
        }

        let result = match self.new_kind {
            DownloadKind::Http => self.service.add_http_download(&trimmed, None),
            DownloadKind::Torrent => self.service.add_magnet_download(&trimmed),
        };

        match result {
            Ok(id) => {
                self.new_name.clear();
                self.last_error = None;
                self.selected_id = Some(id);
                self.start_next_queued();
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Reads and inspects a local `.torrent` file and opens the file-selection preview modal.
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
                self.pending_torrent = Some(PendingTorrentPreview {
                    path: path.to_path_buf(),
                    name: meta.name,
                    info_hash: meta.info_hash,
                    total_bytes: meta.total_bytes,
                    files: meta.files,
                });
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err);
            }
        }
    }

    /// Confirms the active [`PendingTorrentPreview`], queuing the torrent with its metadata
    /// display name and selected file indices.
    pub fn confirm_pending_torrent(&mut self) {
        let Some(preview) = self.pending_torrent.take() else {
            return;
        };
        if !preview.files.iter().any(|entry| entry.selected) {
            self.pending_torrent = Some(preview);
            self.last_error = Some(String::from("Select at least one file to download."));
            return;
        }

        match self
            .service
            .add_torrent_file_download_with_name(&preview.path, Some(&preview.name))
        {
            Ok(id) => {
                let selected_indices: Vec<usize> = preview
                    .files
                    .iter()
                    .filter(|entry| entry.selected)
                    .map(|entry| entry.index)
                    .collect();
                let selected_summary = summarize_torrent_files(&preview.files);
                self.service.save_torrent_selection(id, &selected_indices);
                self.service
                    .update_download_total(id, Some(selected_summary.selected_bytes));
                self.torrent_files.insert(id, preview.files);
                self.new_name.clear();
                self.last_error = None;
                self.selected_id = Some(id);
                self.start_next_queued();
            }
            Err(err) => {
                self.pending_torrent = Some(preview);
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Returns mutable access to the active `.torrent` preview modal, if open.
    pub fn pending_torrent_mut(&mut self) -> Option<&mut PendingTorrentPreview> {
        self.pending_torrent.as_mut()
    }

    /// Returns the stored file list for a `.torrent` task, if available.
    pub fn torrent_files(&self, id: DownloadId) -> Option<&[TorrentFileEntry]> {
        self.torrent_files.get(&id).map(Vec::as_slice)
    }

    /// Toggles selection (`Download` vs. `Skip`) for a single file inside a `.torrent` task,
    /// persisting the updated file list and updating the live `librqbit` session when active.
    pub fn toggle_torrent_file(&mut self, id: DownloadId, file_index: usize, download: bool) {
        let Some(entries) = self.torrent_files.get_mut(&id) else {
            return;
        };
        if let Some(entry) = entries.iter_mut().find(|e| e.index == file_index) {
            entry.selected = download;
            self.sync_torrent_file_selection(id);
        }
    }

    /// Selects or skips every file in a `.torrent` task cleanly in one action.
    pub fn set_all_torrent_files(&mut self, id: DownloadId, download: bool) {
        let Some(entries) = self.torrent_files.get_mut(&id) else {
            return;
        };
        for entry in entries {
            entry.selected = download;
        }
        self.sync_torrent_file_selection(id);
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

    /// Updates the live global download speed cap (`bytes/sec`, or `None` for unlimited).
    pub fn set_global_rate_limit(&mut self, limit: RateLimit) {
        self.rate_limit_tx.send_replace(limit.as_option());
    }

    /// Starts queued tasks up to `QueuePolicy::max_concurrent` when quota allows.
    pub fn start_next_queued(&mut self) {
        if matches!(self.service.quota_status(), QuotaStatus::Exceeded { .. })
            && self.service.quota_policy().auto_pause_on_limit
        {
            return;
        }
        for id in self.service.next_queued_to_start() {
            self.start_task(id);
        }
    }

    /// Pauses all active transfers when the monthly quota is exceeded and auto-pause is enabled.
    pub fn enforce_quota_policy(&mut self) {
        if !self.service.quota_policy().auto_pause_on_limit {
            return;
        }
        if let QuotaStatus::Exceeded {
            used_bytes,
            limit_bytes,
        } = self.service.quota_status()
        {
            let active_ids: Vec<DownloadId> = self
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
            for id in active_ids {
                self.cancel_task(id);
                let _ = self.service.pause_download(id);
            }
            self.last_error = Some(format!(
                "Monthly quota reached ({} / {}); active transfers paused.",
                format_bytes(used_bytes),
                format_bytes(limit_bytes)
            ));
        }
    }

    /// Returns downloads matching the active [`NavSection`] and case-insensitive `search_query`.
    pub fn filtered_downloads(&self) -> Vec<&Download> {
        let query = self.search_query.trim().to_ascii_lowercase();
        self.service
            .list_downloads()
            .iter()
            .filter(|dl| self.active_section.matches(dl.status()))
            .filter(|dl| query.is_empty() || dl.name().to_ascii_lowercase().contains(&query))
            .collect()
    }

    /// Toggles between [`ThemeMode::Dark`] and [`ThemeMode::Light`].
    pub fn toggle_theme(&mut self) {
        self.theme = match self.theme {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        };
    }

    /// Completes a pending task removal with the user's chosen [`RemoveMode`].
    pub fn confirm_remove(&mut self, mode: RemoveMode) {
        let Some(id) = self.pending_remove.take() else {
            return;
        };
        self.cancel_task(id);
        self.resume_meta.remove(&id);
        if let Some(adapter) = self.torrent_adapter.get().cloned()
            && let Some(runtime) = &self.runtime
        {
            let delete_files = mode == RemoveMode::DeleteFiles;
            runtime.spawn(async move {
                let _ = adapter.remove(id, delete_files).await;
            });
        }
        match self.service.remove_download(id, mode) {
            Ok(_) => {
                if self.selected_id == Some(id) {
                    self.selected_id = None;
                }
                self.last_error = None;
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
            }
        }
    }

    /// Returns the active [`ThemeMode`].
    pub const fn theme(&self) -> ThemeMode {
        self.theme
    }

    /// Returns the most recent user-visible validation or action error, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns a read-only slice of all downloads for testing or inspection.
    pub fn downloads(&self) -> &[Download] {
        self.service.list_downloads()
    }

    fn count_for(&self, section: NavSection) -> usize {
        self.service
            .list_downloads()
            .iter()
            .filter(|dl| section.matches(dl.status()))
            .count()
    }

    /// Validates and saves network privacy settings from UI inputs into [`AppService`].
    pub fn apply_network_policy(&mut self) {
        let policy = NetworkPolicy {
            kill_switch_enabled: self.net_kill_switch_input,
            required_interface: Some(self.net_interface_input.clone()),
            proxy_url: Some(self.net_proxy_input.clone()),
            disable_dht_on_proxy: self.net_disable_dht_on_proxy,
        };
        if let Err(err) = self.service.set_network_policy(policy) {
            self.kill_switch_status_msg = Some(err);
            return;
        }
        let saved = self.service.network_policy().clone();
        self.net_interface_input = saved.required_interface.clone().unwrap_or_default();
        self.net_proxy_input = saved.proxy_url.clone().unwrap_or_default();
        self.downloader = HttpDownloader::with_proxy(saved.proxy_url.as_deref()).ok();
        if self.active_cancels.is_empty() {
            self.torrent_adapter = Arc::new(OnceCell::new());
            self.kill_switch_status_msg = Some(String::from("Network privacy policy saved."));
        } else {
            self.kill_switch_status_msg = Some(String::from(
                "Policy saved. Pause active torrents to apply new torrent binding/proxy.",
            ));
        }
    }

    /// Enforces an active VPN Kill-Switch against `interfaces`, pausing active transfers if
    /// the required VPN tunnel or interface is down.
    pub fn enforce_kill_switch_with_interfaces(&mut self, interfaces: &[NetworkInterfaceInfo]) {
        if let KillSwitchDecision::Block { reason } = self.service.evaluate_kill_switch(interfaces)
        {
            let active_ids: Vec<DownloadId> = self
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
            for id in active_ids {
                self.cancel_task(id);
                let _ = self.service.pause_download(id);
            }
            self.service.persist_all();
            self.last_error = Some(reason.clone());
            self.kill_switch_status_msg = Some(reason);
        }
    }

    fn enforce_kill_switch(&mut self) {
        let interfaces = list_network_interfaces();
        self.enforce_kill_switch_with_interfaces(&interfaces);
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
        self.last_error = None;

        let Some(dl) = self.service.list_downloads().iter().find(|d| d.id() == id) else {
            return;
        };
        let kind = dl.kind();
        let Some(source) = dl.source_url().map(ToOwned::to_owned) else {
            return;
        };
        let name = dl.name().to_owned();

        let Some(runtime) = &self.runtime else {
            self.last_error = Some(String::from("background runtime is unavailable"));
            return;
        };

        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.active_cancels.insert(id, cancel_tx);

        let save_dir = PathBuf::from(self.save_dir_input.trim());
        let events_tx = self.event_tx.clone();

        match kind {
            DownloadKind::Http => {
                let downloader = match &self.downloader {
                    Some(dl) => dl.clone(),
                    None => {
                        let proxy = self.service.network_policy().proxy_url.as_deref();
                        match HttpDownloader::with_proxy(proxy) {
                            Ok(dl) => dl,
                            Err(err) => {
                                self.active_cancels.remove(&id);
                                self.last_error = Some(err.clone());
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
            DownloadKind::Torrent => {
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
                    // Lazy initialization: no torrent sockets are opened until the user starts a torrent.
                    let adapter = match cell
                        .get_or_try_init(|| {
                            TorrentAdapter::with_network_policy(
                                save_dir.clone(),
                                false,
                                &network_policy,
                            )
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
                        adapter.resume(id).await.map(|()| {
                            crate::adapters::torrent::TorrentMetadata {
                                name: name.clone(),
                                info_hash: String::new(),
                                total_bytes: 0,
                                files: Vec::new(),
                            }
                        })
                    } else if source.starts_with("magnet:?") {
                        adapter.add_magnet(id, &source, only_files).await
                    } else {
                        adapter
                            .add_torrent_file(id, Path::new(&source), only_files)
                            .await
                    };
                    if let Err(err) = add_res {
                        let _ = events_tx
                            .send(TransferEvent::Failed { id, error: err })
                            .await;
                        return;
                    }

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
                });
            }
        }
    }

    /// Pauses every active (`Downloading` or `Checking`) transfer and persists state.
    pub fn pause_all_active(&mut self) {
        let active_ids: Vec<DownloadId> = self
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
        for id in active_ids {
            self.cancel_task(id);
            let _ = self.service.pause_download(id);
        }
        self.service.persist_all();
    }

    /// Starts every paused or queued transfer in priority order when kill-switch/quota allow.
    pub fn resume_all_paused(&mut self) {
        let resume_ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| matches!(d.status(), DownloadStatus::Paused | DownloadStatus::Queued))
            .map(Download::id)
            .collect();
        for id in resume_ids {
            self.start_task(id);
        }
    }

    /// Appends one aggregate speed sample (`bytes/sec`) to the sparkline ring buffer (max 40).
    pub fn record_speed_sample(&mut self, speed_bps: u64) {
        if self.speed_history.len() >= MAX_SPEED_SAMPLES {
            self.speed_history.pop_front();
        }
        self.speed_history.push_back(speed_bps);
    }

    fn record_speed_sample_if_due(&mut self) {
        if self.last_speed_sample_at.elapsed() >= Duration::from_secs(1) {
            let total_bps: u64 = self
                .service
                .list_downloads()
                .iter()
                .map(Download::speed_bytes_per_sec)
                .sum();
            self.record_speed_sample(total_bps);
            self.last_speed_sample_at = Instant::now();
        }
    }

    fn cancel_task(&mut self, id: DownloadId) {
        if let Some(cancel_tx) = self.active_cancels.remove(&id) {
            let _ = cancel_tx.send(true);
        }
    }

    fn drain_transfer_events(&mut self) {
        while let Ok(path) = self.browse_rx.try_recv() {
            self.new_kind = DownloadKind::Torrent;
            self.open_torrent_preview(&path);
        }
        while let Ok((id, peers, up_bps, file_progress)) = self.telemetry_rx.try_recv() {
            self.torrent_telemetry.insert(id, (peers, up_bps));
            if !file_progress.is_empty() {
                self.torrent_file_progress.insert(id, file_progress);
            }
        }
        let mut saw_event = false;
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
    }

    fn apply_action(&mut self, action: UiAction) {
        match action {
            UiAction::Start(id) => self.start_task(id),
            UiAction::Pause(id) => {
                self.cancel_task(id);
                self.last_error = self
                    .service
                    .pause_download(id)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::Stop(id) => {
                self.cancel_task(id);
                self.last_error = self
                    .service
                    .stop_download(id)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::SetPriority(id, priority) => {
                self.last_error = self
                    .service
                    .set_priority(id, priority)
                    .err()
                    .map(|err| err.to_string());
            }
            UiAction::RequestRemove(id) => {
                self.pending_remove = Some(id);
            }
            UiAction::ConfirmRemove(mode) => {
                self.confirm_remove(mode);
            }
            UiAction::CancelRemove => {
                self.pending_remove = None;
            }
            UiAction::Select(id) => {
                self.selected_id = Some(id);
            }
            UiAction::PauseAll => {
                self.pause_all_active();
            }
            UiAction::ResumeAll => {
                self.resume_all_paused();
            }
            UiAction::ToggleTorrentFile(id, file_index, download) => {
                self.toggle_torrent_file(id, file_index, download);
            }
            UiAction::SetAllTorrentFiles(id, download) => {
                self.set_all_torrent_files(id, download);
            }
            UiAction::OpenFolder => {
                let target = Path::new(self.save_dir_input.trim());
                if let Err(err) = open_folder_in_file_manager(target) {
                    self.last_error = Some(err);
                }
            }
        }
    }
}

impl<S: DownloadStore> eframe::App for RustorrentApp<S> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_transfer_events();

        // Only wake the UI loop periodically while transfers are active (zero idle polling).
        if !self.active_cancels.is_empty() {
            self.record_speed_sample_if_due();
            if self.service.network_policy().kill_switch_enabled
                && self.last_kill_switch_check.elapsed() >= Duration::from_secs(3)
            {
                self.last_kill_switch_check = Instant::now();
                self.enforce_kill_switch();
            }
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }

        apply_ember_theme(ui.ctx(), self.theme);
        self.handle_file_drops(ui);

        let mut pending_action: Option<UiAction> = None;
        self.handle_shortcuts(ui, &mut pending_action);
        self.render_bottom_status_bar(ui, &mut pending_action);
        self.render_sidebar(ui);
        self.render_details_panel(ui, &mut pending_action);
        self.render_central_panel(ui, &mut pending_action);

        if let Some(action) = pending_action {
            self.apply_action(action);
        }

        self.render_pending_torrent_modal(ui.ctx());
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for (_, tx) in self.active_cancels.drain() {
            let _ = tx.send(true);
        }
        self.drain_transfer_events();
        self.service.persist_all();
    }
}

impl<S: DownloadStore> RustorrentApp<S> {
    fn handle_shortcuts(&self, ui: &egui::Ui, pending_action: &mut Option<UiAction>) {
        if ui.ctx().egui_wants_keyboard_input() || self.pending_torrent.is_some() {
            return;
        }
        let Some(selected_id) = self.selected_id else {
            return;
        };
        let space_pressed = ui.ctx().input(|i| i.key_pressed(egui::Key::Space));
        let delete_pressed = ui.ctx().input(|i| i.key_pressed(egui::Key::Delete));
        if !space_pressed && !delete_pressed {
            return;
        }
        if delete_pressed {
            *pending_action = Some(UiAction::RequestRemove(selected_id));
            return;
        }
        if let Some(dl) = self
            .service
            .list_downloads()
            .iter()
            .find(|dl| dl.id() == selected_id)
        {
            match dl.status() {
                DownloadStatus::Downloading | DownloadStatus::Checking => {
                    *pending_action = Some(UiAction::Pause(selected_id));
                }
                DownloadStatus::Queued
                | DownloadStatus::Paused
                | DownloadStatus::Stopped
                | DownloadStatus::Failed => {
                    *pending_action = Some(UiAction::Start(selected_id));
                }
                DownloadStatus::Completed => {}
            }
        }
    }

    fn render_bottom_status_bar(&self, ui: &mut egui::Ui, pending_action: &mut Option<UiAction>) {
        let p = palette(self.theme);
        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(p.sidebar_bg)
                    .stroke(egui::Stroke::new(1.0, p.card_border))
                    .inner_margin(egui::Margin::symmetric(14, 8)),
            )
            .show(ui, |ui| {
                let downloads = self.service.list_downloads();
                let active_count = downloads
                    .iter()
                    .filter(|d| {
                        matches!(
                            d.status(),
                            DownloadStatus::Downloading | DownloadStatus::Checking
                        )
                    })
                    .count();
                let total_peers: usize = self
                    .torrent_telemetry
                    .values()
                    .map(|(peers, _)| *peers)
                    .sum();
                let quota_used = format_bytes(self.service.quota().total_bytes());
                let quota_text = match self.service.quota_status() {
                    QuotaStatus::Warning { limit_bytes, .. }
                    | QuotaStatus::Exceeded { limit_bytes, .. } => {
                        format!("{quota_used} / {}", format_bytes(limit_bytes))
                    }
                    _ => quota_used,
                };

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("●").small().color(p.accent));
                    ui.label(
                        egui::RichText::new(format!(
                            "{active_count} active downloads  ·  Month Downloaded: {quota_text}"
                        ))
                        .color(p.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if pill_button(ui, "Open Folder", &p).clicked() {
                            *pending_action = Some(UiAction::OpenFolder);
                        }
                        let (peer_color, peer_label) = if active_count > 0 || total_peers > 0 {
                            (p.success, format!("Connected to {total_peers} peers"))
                        } else {
                            (p.text_muted, String::from("Idle"))
                        };
                        ui.label(egui::RichText::new(peer_label).color(p.text_muted));
                        ui.label(egui::RichText::new("●").small().color(peer_color));
                    });
                });
            });
    }

    fn handle_file_drops(&mut self, ui: &egui::Ui) {
        let dropped_torrent = ui.ctx().input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .find(|p| {
                    p.extension()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
                })
        });
        if let Some(path) = dropped_torrent {
            self.new_kind = DownloadKind::Torrent;
            self.open_torrent_preview(&path);
        } else if !ui.ctx().input(|i| i.raw.hovered_files.is_empty()) {
            egui::Area::new(egui::Id::unique("drop_torrent_hint"))
                .anchor(egui::Align2::CENTER_TOP, [0.0, 12.0])
                .show(ui.ctx(), |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.colored_label(
                            egui::Color32::LIGHT_BLUE,
                            "Drop a .torrent file to inspect and select files",
                        );
                    });
                });
        }
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let p = palette(self.theme);
        egui::Panel::left("sidebar")
            .resizable(false)
            .default_size(220.0)
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(p.sidebar_bg)
                    .stroke(egui::Stroke::new(1.0, p.card_border))
                    .inner_margin(egui::Margin::symmetric(14, 14)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    paint_brand_mark(ui, 30.0, &p);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            egui::RichText::new("BioTorrent")
                                .size(18.0)
                                .strong()
                                .color(p.text_primary),
                        );
                        ui.label(
                            egui::RichText::new("Download. Seed. Share.")
                                .small()
                                .color(p.text_muted),
                        );
                    });
                });
                ui.add_space(10.0);

                for section in NavSection::ALL_SECTIONS {
                    let count = if matches!(
                        section,
                        NavSection::Quota | NavSection::Schedules | NavSection::Settings
                    ) {
                        None
                    } else {
                        Some(self.count_for(section))
                    };
                    if render_sidebar_nav_item(
                        ui,
                        section.label(),
                        count,
                        self.active_section == section,
                        &p,
                    ) {
                        self.active_section = section;
                    }
                }

                ui.add_space(10.0);
                self.render_sidebar_speed_card(ui, &p);
                ui.add_space(8.0);
                let theme_label = match self.theme {
                    ThemeMode::Dark => "Theme: Dark  (Switch Light)",
                    ThemeMode::Light => "Theme: Light  (Switch Dark)",
                };
                if pill_button(ui, theme_label, &p).clicked() {
                    self.toggle_theme();
                }
            });
    }

    fn render_sidebar_speed_card(&self, ui: &mut egui::Ui, p: &ThemePalette) {
        let down_bps: u64 = self
            .service
            .list_downloads()
            .iter()
            .map(Download::speed_bytes_per_sec)
            .sum();
        let up_bps: u64 = self.torrent_telemetry.values().map(|(_, up)| *up).sum();
        let samples: Vec<u64> = self.speed_history.iter().copied().collect();

        egui::Frame::NONE
            .fill(p.card_bg)
            .stroke(egui::Stroke::new(1.0, p.card_border))
            .corner_radius(egui::CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("↑ {}/s", format_bytes(up_bps)))
                            .small()
                            .color(p.text_muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("↓ {}/s", format_bytes(down_bps)))
                                .small()
                                .strong()
                                .color(p.accent),
                        );
                    });
                });
                ui.add_space(4.0);
                paint_speed_sparkline(ui, &samples, 50.0, p);
                ui.add_space(4.0);
                let used = format_bytes(self.service.quota().total_bytes());
                ui.label(
                    egui::RichText::new(format!("Month: {used}"))
                        .small()
                        .color(p.text_muted),
                );
                if let QuotaStatus::Warning {
                    used_bytes,
                    limit_bytes,
                } = self.service.quota_status()
                {
                    ui.colored_label(
                        p.accent_hover,
                        format!(
                            "Quota: {} / {}",
                            format_bytes(used_bytes),
                            format_bytes(limit_bytes)
                        ),
                    );
                }
            });
    }

    fn render_details_panel(&self, ui: &mut egui::Ui, pending_action: &mut Option<UiAction>) {
        let Some(selected_id) = self.selected_id else {
            return;
        };
        let Some(selected) = self
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == selected_id)
        else {
            return;
        };
        let p = palette(self.theme);

        egui::Panel::right("details")
            .default_size(395.0)
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(p.sidebar_bg)
                    .stroke(egui::Stroke::new(1.0, p.card_border))
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ui, |ui| {
                status_pill(ui, selected.status(), &p);
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(selected.name())
                        .size(17.0)
                        .strong()
                        .color(p.text_primary),
                );
                if let Some(url) = selected.source_url() {
                    ui.label(egui::RichText::new(url).small().color(p.text_muted));
                }
                ui.add_space(8.0);

                let summary = self
                    .torrent_files
                    .get(&selected.id())
                    .map(|entries| summarize_torrent_files(entries));
                if let Some(frac) = effective_progress(selected, summary) {
                    let pct_label = progress_percent_text(selected.status(), frac);
                    ui.horizontal(|ui| {
                        let bar_w = (ui.available_width() - 88.0).max(80.0);
                        paint_progress_bar(ui, frac, bar_w, 7.0, &p);
                        ui.label(
                            egui::RichText::new(pct_label)
                                .size(15.0)
                                .strong()
                                .color(p.text_primary),
                        );
                    });
                    ui.add_space(8.0);
                }

                self.render_details_metrics_grid(ui, selected, summary, &p);
                ui.add_space(8.0);

                let samples: Vec<u64> = self.speed_history.iter().copied().collect();
                egui::Frame::NONE
                    .fill(p.card_bg)
                    .stroke(egui::Stroke::new(1.0, p.card_border))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        paint_speed_sparkline(ui, &samples, 54.0, &p);
                    });

                if selected.kind() == DownloadKind::Torrent {
                    ui.add_space(8.0);
                    self.render_torrent_details(ui, selected.id(), &p, pending_action);
                }
                if let Some(err) = selected.last_error() {
                    ui.add_space(4.0);
                    ui.colored_label(p.danger, err);
                }

                self.render_details_controls(ui, selected, &p, pending_action);
            });
    }

    fn render_details_metrics_grid(
        &self,
        ui: &mut egui::Ui,
        selected: &Download,
        summary: Option<TorrentSizeSummary>,
        p: &ThemePalette,
    ) {
        let up_bps = self
            .torrent_telemetry
            .get(&selected.id())
            .map_or(0, |(_, up)| *up);
        let target_total = summary
            .filter(|s| s.selected_bytes > 0)
            .map(|s| s.selected_bytes)
            .or_else(|| selected.bytes_total());
        let eta = format_eta(
            selected.bytes_done(),
            target_total,
            selected.speed_bytes_per_sec(),
        );

        egui::Frame::NONE
            .fill(p.card_bg)
            .stroke(egui::Stroke::new(1.0, p.card_border))
            .corner_radius(egui::CornerRadius::same(10))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                egui::Grid::new("details_metrics_grid")
                    .num_columns(2)
                    .spacing([28.0, 8.0])
                    .show(ui, |ui| {
                        render_metric_cell(
                            ui,
                            "Download",
                            &format!("{}/s", format_bytes(selected.speed_bytes_per_sec())),
                            p,
                        );
                        render_metric_cell(ui, "Upload", &format!("{}/s", format_bytes(up_bps)), p);
                        ui.end_row();
                        render_metric_cell(ui, "Left", &eta, p);
                        render_metric_cell(
                            ui,
                            "Downloaded",
                            &format_bytes(selected.bytes_done()),
                            p,
                        );
                        ui.end_row();
                    });
            });
    }

    fn render_torrent_details(
        &self,
        ui: &mut egui::Ui,
        id: DownloadId,
        p: &ThemePalette,
        pending_action: &mut Option<UiAction>,
    ) {
        let (peers, _) = self.torrent_telemetry.get(&id).copied().unwrap_or((0, 0));
        ui.label(
            egui::RichText::new(format!("Peers: {peers}"))
                .small()
                .color(p.text_muted),
        );
        let Some(files) = self.torrent_files.get(&id) else {
            return;
        };

        let summary = summarize_torrent_files(files);
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new(format!(
                "Full Torrent: {} ({} files)",
                format_bytes(summary.full_bytes),
                summary.total_count
            ))
            .small()
            .color(p.text_muted),
        );
        ui.label(
            egui::RichText::new(format!(
                "Selected to Download: {} ({} files)",
                format_bytes(summary.selected_bytes),
                summary.selected_count
            ))
            .strong()
            .color(p.accent),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if accent_button(ui, "Download All", p).clicked() {
                *pending_action = Some(UiAction::SetAllTorrentFiles(id, true));
            }
            if pill_button(ui, "Skip All", p).clicked() {
                *pending_action = Some(UiAction::SetAllTorrentFiles(id, false));
            }
        });
        ui.add_space(6.0);

        let file_prog = self.torrent_file_progress.get(&id);
        egui::ScrollArea::vertical()
            .id_salt("details_torrent_files")
            .max_height(250.0)
            .show(ui, |ui| {
                for entry in files {
                    let done_bytes = file_prog
                        .and_then(|v| v.get(entry.index).copied())
                        .unwrap_or(0)
                        .min(entry.length_bytes);
                    render_torrent_file_row(ui, id, entry, done_bytes, p, pending_action);
                }
            });
    }

    fn render_details_controls(
        &self,
        ui: &mut egui::Ui,
        selected: &Download,
        p: &ThemePalette,
        pending_action: &mut Option<UiAction>,
    ) {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Priority:").small().color(p.text_muted));
            for prio in [Priority::Low, Priority::Normal, Priority::High] {
                if ui
                    .selectable_label(selected.priority() == prio, prio.to_string())
                    .clicked()
                {
                    *pending_action = Some(UiAction::SetPriority(selected.id(), prio));
                }
            }
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            render_start_pause_button(ui, selected, p, pending_action);
            if matches!(
                selected.status(),
                DownloadStatus::Queued
                    | DownloadStatus::Checking
                    | DownloadStatus::Downloading
                    | DownloadStatus::Paused
            ) && pill_button(ui, "Stop", p).clicked()
            {
                *pending_action = Some(UiAction::Stop(selected.id()));
            }
            if pill_button(ui, "Remove", p).clicked() {
                *pending_action = Some(UiAction::RequestRemove(selected.id()));
            }
        });
    }

    fn render_central_panel(&mut self, ui: &mut egui::Ui, pending_action: &mut Option<UiAction>) {
        let p = palette(self.theme);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ui.style())
                    .fill(p.canvas_bg)
                    .inner_margin(egui::Margin::symmetric(20, 16)),
            )
            .show(ui, |ui| match self.active_section {
                NavSection::Quota => self.render_quota_panel(ui),
                NavSection::Schedules => self.render_schedules_panel(ui),
                NavSection::Settings => self.render_settings_panel(ui),
                _ => self.render_downloads_view(ui, &p, pending_action),
            });
    }

    fn render_downloads_view(
        &mut self,
        ui: &mut egui::Ui,
        p: &ThemePalette,
        pending_action: &mut Option<UiAction>,
    ) {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .hint_text("Search torrents...")
                    .desired_width(240.0),
            );
            if !self.search_query.is_empty() && pill_button(ui, "Clear", p).clicked() {
                self.search_query.clear();
            }
            ui.label(egui::RichText::new("Save to:").small().color(p.text_muted));
            ui.add(egui::TextEdit::singleline(&mut self.save_dir_input).desired_width(210.0));
        });
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            let response = ui.add(
                egui::TextEdit::singleline(&mut self.new_name)
                    .hint_text("Paste http://, magnet:? or .torrent path...")
                    .desired_width(280.0),
            );
            ui.selectable_value(&mut self.new_kind, DownloadKind::Http, "HTTP");
            ui.selectable_value(&mut self.new_kind, DownloadKind::Torrent, "Torrent");

            let enter_pressed =
                response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if accent_button(ui, "Add", p).clicked() || enter_pressed {
                self.submit_new_download();
            }
            if pill_button(ui, "Browse .torrent...", p).clicked() {
                let tx = self.browse_tx.clone();
                std::thread::spawn(move || {
                    if let Some(path) = pick_torrent_file_dialog() {
                        let _ = tx.blocking_send(path);
                    }
                });
            }
        });

        if let Some(err) = &self.last_error {
            ui.add_space(4.0);
            ui.colored_label(p.danger, err);
        }

        if let Some(target_id) = self.pending_remove {
            render_remove_confirmation(ui, target_id, p, pending_action);
        }

        ui.add_space(12.0);
        let downloads = self.filtered_downloads();
        let section_heading = match self.active_section {
            NavSection::All => "All Downloads",
            NavSection::Active => "Active Downloads",
            NavSection::Queued => "Queued Downloads",
            NavSection::Paused => "Paused Downloads",
            NavSection::Completed => "Completed Downloads",
            _ => "Downloads",
        };
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{section_heading} ({})", downloads.len()))
                    .size(18.0)
                    .strong()
                    .color(p.text_primary),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if pill_button(ui, "Resume All", p).clicked() {
                    *pending_action = Some(UiAction::ResumeAll);
                }
                if pill_button(ui, "Pause All", p).clicked() {
                    *pending_action = Some(UiAction::PauseAll);
                }
            });
        });

        ui.add_space(10.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            if downloads.is_empty() {
                ui.label(
                    egui::RichText::new(
                        "No matching downloads. Paste a URL or drop a .torrent file to begin.",
                    )
                    .color(p.text_muted),
                );
                return;
            }
            for dl in downloads {
                let is_selected = self.selected_id == Some(dl.id());
                let summary = self
                    .torrent_files
                    .get(&dl.id())
                    .map(|entries| summarize_torrent_files(entries));
                render_download_row(ui, dl, is_selected, summary, p, pending_action);
                ui.add_space(10.0);
            }
        });
    }

    fn render_pending_torrent_modal(&mut self, ctx: &egui::Context) {
        let mut confirm_torrent = false;
        let mut cancel_torrent = false;
        if let Some(preview) = self.pending_torrent.as_mut() {
            egui::Window::new("Add Torrent — Select Files")
                .collapsible(false)
                .resizable(true)
                .default_width(480.0)
                .show(ctx, |ui| {
                    render_modal_header(ui, preview);
                    ui.separator();
                    render_modal_file_list(ui, preview);
                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Start Download").clicked() {
                            confirm_torrent = true;
                        }
                        if ui.button("Cancel").clicked() {
                            cancel_torrent = true;
                        }
                    });
                });
        }
        if confirm_torrent {
            self.confirm_pending_torrent();
        } else if cancel_torrent {
            self.pending_torrent = None;
            self.last_error = None;
        }
    }
}

fn render_modal_header(ui: &mut egui::Ui, preview: &mut PendingTorrentPreview) {
    ui.label(format!("Name: {}", preview.name));
    ui.label(format!("Info Hash: {}", preview.info_hash));

    let selected_count = preview.files.iter().filter(|f| f.selected).count();
    let selected_bytes: u64 = preview
        .files
        .iter()
        .filter(|f| f.selected)
        .map(|f| f.length_bytes)
        .sum();
    ui.label(format!(
        "Selected: {selected_count} / {} files ({} / {})",
        preview.files.len(),
        format_bytes(selected_bytes),
        format_bytes(preview.total_bytes),
    ));

    ui.horizontal(|ui| {
        if ui.button("Select All").clicked() {
            for entry in &mut preview.files {
                entry.selected = true;
            }
        }
        if ui.button("Select None").clicked() {
            for entry in &mut preview.files {
                entry.selected = false;
            }
        }
    });
}

fn render_modal_file_list(ui: &mut egui::Ui, preview: &mut PendingTorrentPreview) {
    egui::ScrollArea::vertical()
        .id_salt("pending_torrent_files")
        .max_height(260.0)
        .show(ui, |ui| {
            for entry in &mut preview.files {
                let label = format!(
                    "{} ({})",
                    entry.relative_path,
                    format_bytes(entry.length_bytes)
                );
                ui.checkbox(&mut entry.selected, label);
            }
        });
}

fn effective_progress(dl: &Download, summary: Option<TorrentSizeSummary>) -> Option<f32> {
    if let Some(s) = summary
        && s.selected_bytes > 0
        && dl.status() != DownloadStatus::Checking
    {
        return Some((dl.bytes_done() as f32 / s.selected_bytes as f32).clamp(0.0, 1.0));
    }
    dl.progress_fraction()
}

fn progress_percent_text(status: DownloadStatus, frac: f32) -> String {
    let pct = (frac * 100.0).clamp(0.0, 100.0);
    if status == DownloadStatus::Checking {
        format!("Checking {pct:.1}%")
    } else {
        format!("{pct:.1}%")
    }
}

fn render_metric_cell(ui: &mut egui::Ui, label: &str, value: &str, p: &ThemePalette) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.label(egui::RichText::new(label).small().color(p.text_muted));
        ui.label(
            egui::RichText::new(value)
                .size(15.0)
                .strong()
                .color(p.text_primary),
        );
    });
}

fn render_sidebar_nav_item(
    ui: &mut egui::Ui,
    label: &str,
    count: Option<usize>,
    active: bool,
    p: &ThemePalette,
) -> bool {
    let fill = if active {
        p.accent_soft
    } else {
        egui::Color32::TRANSPARENT
    };
    let stroke = if active {
        egui::Stroke::new(1.0, p.accent)
    } else {
        egui::Stroke::NONE
    };
    let text_color = if active { p.text_primary } else { p.text_muted };

    let resp = egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (bar_rect, _) =
                    ui.allocate_exact_size(egui::vec2(3.0, 16.0), egui::Sense::hover());
                if active {
                    ui.painter()
                        .rect_filled(bar_rect, egui::CornerRadius::same(2), p.accent);
                }
                ui.label(egui::RichText::new(label).color(text_color).strong());
                if let Some(n) = count {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (badge_fill, badge_text) = if active || n > 0 {
                            (p.accent, egui::Color32::WHITE)
                        } else {
                            (p.track_bg, p.text_muted)
                        };
                        egui::Frame::NONE
                            .fill(badge_fill)
                            .corner_radius(egui::CornerRadius::same(10))
                            .inner_margin(egui::Margin::symmetric(7, 1))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(n.to_string()).small().color(badge_text),
                                );
                            });
                    });
                }
            });
        })
        .response
        .interact(egui::Sense::click());
    resp.clicked()
}

fn render_row_context_menu(
    ui: &mut egui::Ui,
    dl: &Download,
    pending_action: &mut Option<UiAction>,
) {
    match dl.status() {
        DownloadStatus::Downloading | DownloadStatus::Checking => {
            if ui.button("Pause").clicked() {
                *pending_action = Some(UiAction::Pause(dl.id()));
                ui.close();
            }
        }
        DownloadStatus::Queued
        | DownloadStatus::Paused
        | DownloadStatus::Stopped
        | DownloadStatus::Failed => {
            if ui.button("Start").clicked() {
                *pending_action = Some(UiAction::Start(dl.id()));
                ui.close();
            }
        }
        DownloadStatus::Completed => {}
    }

    if ui.button("Open Folder").clicked() {
        *pending_action = Some(UiAction::OpenFolder);
        ui.close();
    }
    if let Some(url) = dl.source_url()
        && ui.button("Copy Source URL").clicked()
    {
        ui.ctx().copy_text(url.to_owned());
        ui.close();
    }
    ui.separator();
    if ui.button("Remove...").clicked() {
        *pending_action = Some(UiAction::RequestRemove(dl.id()));
        ui.close();
    }
}

fn render_torrent_file_row(
    ui: &mut egui::Ui,
    id: DownloadId,
    entry: &TorrentFileEntry,
    done_bytes: u64,
    p: &ThemePalette,
    pending_action: &mut Option<UiAction>,
) {
    let frac = if entry.length_bytes > 0 {
        (done_bytes as f32 / entry.length_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let pct = frac * 100.0;
    let state_label = if done_bytes >= entry.length_bytes && entry.length_bytes > 0 {
        "Completed"
    } else if entry.selected {
        "Selected"
    } else {
        "Skipped"
    };

    egui::Frame::NONE
        .fill(p.card_bg)
        .stroke(egui::Stroke::new(1.0, p.card_border))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new(&entry.relative_path).color(p.text_primary));
                    ui.label(
                        egui::RichText::new(format!(
                            "{} / {} ({pct:.0}%)  ·  {state_label}",
                            format_bytes(done_bytes),
                            format_bytes(entry.length_bytes),
                        ))
                        .small()
                        .color(p.text_muted),
                    );
                    paint_progress_bar(ui, frac, 190.0, 4.0, p);
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if entry.selected {
                        if pill_button(ui, "Skip", p).clicked() {
                            *pending_action =
                                Some(UiAction::ToggleTorrentFile(id, entry.index, false));
                        }
                    } else if accent_button(ui, "Download", p).clicked() {
                        *pending_action = Some(UiAction::ToggleTorrentFile(id, entry.index, true));
                    }
                });
            });
        });
    ui.add_space(5.0);
}

fn render_start_pause_button(
    ui: &mut egui::Ui,
    dl: &Download,
    p: &ThemePalette,
    pending_action: &mut Option<UiAction>,
) {
    match dl.status() {
        DownloadStatus::Queued => {
            if accent_button(ui, "Start", p).clicked() {
                *pending_action = Some(UiAction::Start(dl.id()));
            }
        }
        DownloadStatus::Paused | DownloadStatus::Stopped | DownloadStatus::Failed => {
            if accent_button(ui, "Resume", p).clicked() {
                *pending_action = Some(UiAction::Start(dl.id()));
            }
        }
        DownloadStatus::Downloading | DownloadStatus::Checking => {
            if pill_button(ui, "Pause", p).clicked() {
                *pending_action = Some(UiAction::Pause(dl.id()));
            }
        }
        DownloadStatus::Completed => {}
    }
}

fn render_remove_confirmation(
    ui: &mut egui::Ui,
    target_id: DownloadId,
    p: &ThemePalette,
    pending_action: &mut Option<UiAction>,
) {
    ui.add_space(6.0);
    egui::Frame::NONE
        .fill(p.card_selected_bg)
        .stroke(egui::Stroke::new(1.0, p.accent))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!("Remove {target_id}? Choose file handling:"))
                        .strong()
                        .color(p.accent_hover),
                );
                if pill_button(ui, "Keep files", p).clicked() {
                    *pending_action = Some(UiAction::ConfirmRemove(RemoveMode::KeepFiles));
                }
                if pill_button(ui, "Delete files", p).clicked() {
                    *pending_action = Some(UiAction::ConfirmRemove(RemoveMode::DeleteFiles));
                }
                if pill_button(ui, "Cancel", p).clicked() {
                    *pending_action = Some(UiAction::CancelRemove);
                }
            });
        });
}

fn format_size_line(dl: &Download, torrent_summary: Option<TorrentSizeSummary>) -> String {
    let done = format_bytes(dl.bytes_done());
    if let Some(summary) = torrent_summary
        && summary.full_bytes > 0
    {
        if summary.selected_bytes < summary.full_bytes {
            return format!(
                "{done} / {} selected ({} total)",
                format_bytes(summary.selected_bytes),
                format_bytes(summary.full_bytes),
            );
        }
        return format!("{done} / {}", format_bytes(summary.full_bytes));
    }
    let total = dl
        .bytes_total()
        .map_or_else(|| String::from("unknown"), format_bytes);
    format!("{done} / {total}")
}

fn render_row_header(
    ui: &mut egui::Ui,
    dl: &Download,
    p: &ThemePalette,
    pending_action: &mut Option<UiAction>,
) {
    ui.horizontal(|ui| {
        let title_resp = ui
            .label(
                egui::RichText::new(dl.name())
                    .size(16.0)
                    .strong()
                    .color(p.text_primary),
            )
            .interact(egui::Sense::click());
        if title_resp.clicked() {
            *pending_action = Some(UiAction::Select(dl.id()));
        }
        title_resp.context_menu(|ui| render_row_context_menu(ui, dl, pending_action));

        ui.label(
            egui::RichText::new(format!("[{}]", dl.kind()))
                .small()
                .color(p.text_muted),
        );
        status_pill(ui, dl.status(), p);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if pill_button(ui, "Remove", p).clicked() {
                *pending_action = Some(UiAction::RequestRemove(dl.id()));
            }
            if dl.kind() == DownloadKind::Torrent && pill_button(ui, "Files", p).clicked() {
                *pending_action = Some(UiAction::Select(dl.id()));
            }
        });
    });
}

fn render_row_metrics(
    ui: &mut egui::Ui,
    dl: &Download,
    torrent_summary: Option<TorrentSizeSummary>,
    p: &ThemePalette,
) {
    let size_line = format_size_line(dl, torrent_summary);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new(size_line).strong().color(p.accent));
        ui.label(egui::RichText::new("·").color(p.text_muted));
        if dl.status() == DownloadStatus::Checking {
            ui.label(egui::RichText::new("Verifying existing pieces...").color(p.text_muted));
            return;
        }
        let speed_text = if dl.speed_bytes_per_sec() > 0 {
            format!("{}/s", format_bytes(dl.speed_bytes_per_sec()))
        } else {
            String::from("0 B/s")
        };
        let target_total = torrent_summary
            .filter(|s| s.selected_bytes > 0)
            .map(|s| s.selected_bytes)
            .or_else(|| dl.bytes_total());
        let eta = format_eta(dl.bytes_done(), target_total, dl.speed_bytes_per_sec());

        ui.label(
            egui::RichText::new(speed_text)
                .strong()
                .color(p.text_primary),
        );
        ui.label(egui::RichText::new("·").color(p.text_muted));
        ui.label(egui::RichText::new(format!("{eta} left")).color(p.text_muted));
    });
}

fn render_row_progress(
    ui: &mut egui::Ui,
    dl: &Download,
    torrent_summary: Option<TorrentSizeSummary>,
    p: &ThemePalette,
    pending_action: &mut Option<UiAction>,
) {
    let frac = effective_progress(dl, torrent_summary).unwrap_or(0.0);
    let pct_label = progress_percent_text(dl.status(), frac);
    let is_active = matches!(
        dl.status(),
        DownloadStatus::Downloading | DownloadStatus::Checking
    );

    ui.horizontal(|ui| {
        let reserve = if dl.status() == DownloadStatus::Checking {
            175.0
        } else {
            125.0
        };
        let bar_w = (ui.available_width() - reserve).max(80.0);
        paint_progress_bar(ui, frac, bar_w, 7.0, p);
        ui.label(
            egui::RichText::new(pct_label)
                .size(15.0)
                .strong()
                .color(p.text_primary),
        );
        ui.with_layout(
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| match dl.status() {
                DownloadStatus::Downloading | DownloadStatus::Checking => {
                    if circle_action_button(ui, "⏸", is_active, p).clicked() {
                        *pending_action = Some(UiAction::Pause(dl.id()));
                    }
                }
                DownloadStatus::Queued
                | DownloadStatus::Paused
                | DownloadStatus::Stopped
                | DownloadStatus::Failed => {
                    if circle_action_button(ui, "▶", false, p).clicked() {
                        *pending_action = Some(UiAction::Start(dl.id()));
                    }
                }
                DownloadStatus::Completed => {}
            },
        );
    });
}

fn render_download_row(
    ui: &mut egui::Ui,
    dl: &Download,
    is_selected: bool,
    torrent_summary: Option<TorrentSizeSummary>,
    p: &ThemePalette,
    pending_action: &mut Option<UiAction>,
) {
    let fill = if is_selected {
        p.card_selected_bg
    } else {
        p.card_bg
    };
    let stroke = if is_selected {
        egui::Stroke::new(1.5, p.accent)
    } else {
        egui::Stroke::new(1.0, p.card_border)
    };
    let frame = egui::Frame::NONE
        .fill(fill)
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(16, 14));

    let card_resp = frame.show(ui, |ui| {
        render_row_header(ui, dl, p, pending_action);
        ui.add_space(8.0);
        render_row_progress(ui, dl, torrent_summary, p, pending_action);
        ui.add_space(6.0);
        render_row_metrics(ui, dl, torrent_summary, p);
    });

    let card_hit = card_resp.response.interact(egui::Sense::click());
    if card_hit.clicked() {
        *pending_action = Some(UiAction::Select(dl.id()));
    }
    card_hit.context_menu(|ui| render_row_context_menu(ui, dl, pending_action));
}

impl<S: DownloadStore> RustorrentApp<S> {
    fn render_quota_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Bandwidth & Quota Controls");
        ui.label("Application payload estimate -- may differ from your ISP meter.");
        ui.separator();

        let q = self.service.quota().clone();
        ui.label(format!(
            "HTTP Download: {}   |   HTTP Upload: {}",
            format_bytes(q.http_down_bytes),
            format_bytes(q.http_up_bytes)
        ));
        ui.label(format!(
            "Torrent Download: {}   |   Torrent Upload: {}",
            format_bytes(q.torrent_down_bytes),
            format_bytes(q.torrent_up_bytes)
        ));
        ui.label(format!("Combined Total: {}", format_bytes(q.total_bytes())));

        ui.separator();
        ui.heading("Global Download Speed Limit");
        ui.horizontal(|ui| {
            let current = *self.rate_limit_tx.borrow();
            if ui
                .selectable_label(current.is_none(), "Unlimited")
                .clicked()
            {
                self.set_global_rate_limit(RateLimit::unlimited());
            }
            for (label, bps) in [
                ("500 KB/s", 500 * 1024),
                ("1 MB/s", 1024 * 1024),
                ("3.5 MB/s", 3584 * 1024),
            ] {
                if ui.selectable_label(current == Some(bps), label).clicked() {
                    self.set_global_rate_limit(RateLimit::bytes_per_sec(bps));
                }
            }
        });

        ui.horizontal(|ui| {
            ui.label("Custom KB/s (0 = unlimited):");
            ui.text_edit_singleline(&mut self.rate_limit_kbps_input);
            if ui.button("Apply Speed").clicked()
                && let Ok(kbps) = self.rate_limit_kbps_input.trim().parse::<u64>()
            {
                self.set_global_rate_limit(RateLimit::bytes_per_sec(kbps.saturating_mul(1024)));
            }
        });

        ui.separator();
        ui.heading("Queue Concurrency & Monthly Quota");
        ui.horizontal(|ui| {
            ui.label("Max concurrent downloads:");
            let cur_max = self.service.queue_policy().max_concurrent();
            for n in [1usize, 2, 3, 5, 8] {
                if ui.selectable_label(cur_max == n, format!("{n}")).clicked() {
                    self.service.set_max_concurrent(n);
                    self.start_next_queued();
                }
            }
        });

        let mut policy = self.service.quota_policy().clone();
        ui.horizontal(|ui| {
            ui.label("Monthly limit (MB, empty = unlimited):");
            ui.text_edit_singleline(&mut self.quota_limit_mb_input);
            if ui.button("Apply Quota").clicked() {
                let trimmed = self.quota_limit_mb_input.trim();
                if trimmed.is_empty() {
                    policy.monthly_limit_bytes = None;
                } else if let Ok(mb) = trimmed.parse::<u64>() {
                    policy.monthly_limit_bytes = Some(mb.saturating_mul(1024 * 1024));
                }
                self.service.set_quota_policy(policy.clone());
                self.enforce_quota_policy();
            }
        });

        let mut auto_pause = policy.auto_pause_on_limit;
        if ui
            .checkbox(
                &mut auto_pause,
                "Automatically pause active transfers when quota is exceeded",
            )
            .changed()
        {
            policy.auto_pause_on_limit = auto_pause;
            self.service.set_quota_policy(policy);
            self.enforce_quota_policy();
        }

        if ui.button("Reset Quota Counters").clicked() {
            self.service.reset_quota();
            self.last_error = None;
        }
    }

    fn render_schedules_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Schedules & Seeding Policy");
        ui.separator();

        let cur_seed = self.service.seeding_policy();
        ui.horizontal(|ui| {
            ui.label("Torrent seeding policy:");
            if ui
                .selectable_label(
                    cur_seed == SeedingPolicy::SeedUntilStopped,
                    "Seed until stopped (default)",
                )
                .clicked()
            {
                self.service
                    .set_seeding_policy(SeedingPolicy::SeedUntilStopped);
            }
            if ui
                .selectable_label(
                    cur_seed == SeedingPolicy::StopOnCompletion,
                    "Stop on completion",
                )
                .clicked()
            {
                self.service
                    .set_seeding_policy(SeedingPolicy::StopOnCompletion);
            }
        });

        ui.separator();
        ui.heading("Quick Schedule Presets");
        ui.horizontal(|ui| {
            if ui.button("+ Night Owl (23:00-06:00 Allow)").clicked()
                && let (Some(start), Some(end)) = (LocalTime::new(23, 0), LocalTime::new(6, 0))
            {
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
            if ui
                .button("+ Work Hours (09:00-17:00 Limit 500 KB/s)")
                .clicked()
                && let (Some(start), Some(end)) = (LocalTime::new(9, 0), LocalTime::new(17, 0))
            {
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
            if ui.button("+ Evening Peak (19:00-23:00 Pause)").clicked()
                && let (Some(start), Some(end)) = (LocalTime::new(19, 0), LocalTime::new(23, 0))
            {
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
        });

        ui.separator();
        let rules = self.service.schedules().to_vec();
        if rules.is_empty() {
            ui.label("No schedules configured. Transfers run whenever started.");
            return;
        }
        for rule in rules {
            ui.horizontal(|ui| {
                let state = if rule.enabled { "Enabled" } else { "Disabled" };
                ui.label(format!(
                    "#{} {} [{} - {}] ({state}) -> {:?}",
                    rule.id, rule.name, rule.start, rule.end, rule.action
                ));
                if ui.button("Toggle").clicked() {
                    self.service.toggle_schedule(rule.id);
                }
                if ui.button("Remove").clicked() {
                    self.service.remove_schedule(rule.id);
                }
            });
        }
    }

    fn render_settings_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Settings & OS Integration");
        ui.separator();

        ui.label(format!(
            "Data directory: {}",
            self.os_paths.data_dir.display()
        ));
        ui.label(format!(
            "Config directory: {}",
            self.os_paths.config_dir.display()
        ));
        ui.label(format!(
            "SQLite database: {}",
            self.os_paths.db_path.display()
        ));
        ui.label(format!(
            "Default downloads: {}",
            self.os_paths.default_downloads_dir.display()
        ));

        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Appearance:");
            if ui.button("Toggle Dark / Light Theme").clicked() {
                self.toggle_theme();
            }
        });

        ui.separator();
        self.render_network_privacy_section(ui);

        ui.separator();
        ui.heading("Opt-in OS Handlers (Linux XDG)");
        ui.label("Nothing is registered automatically when opening Rustorrent.");
        ui.horizontal(|ui| {
            if ui
                .button("Install .torrent & magnet Desktop Entry")
                .clicked()
            {
                let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent"));
                let apps_dir = AppPaths::linux_applications_dir();
                match install_linux_desktop_entry(&apps_dir, &exe) {
                    Ok(path) => {
                        register_linux_mime_defaults("rustorrent.desktop");
                        self.os_status_msg = Some(format!(
                            "Installed {} and registered .torrent/magnet handlers.",
                            path.display()
                        ));
                    }
                    Err(err) => {
                        self.os_status_msg = Some(err);
                    }
                }
            }
            if ui.button("Enable Start with OS").clicked() {
                let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent"));
                let dir = AppPaths::linux_autostart_dir();
                match set_linux_autostart(&dir, &exe, true) {
                    Ok(()) => self.os_status_msg = Some(String::from("Autostart enabled.")),
                    Err(err) => self.os_status_msg = Some(err),
                }
            }
            if ui.button("Disable Start with OS").clicked() {
                let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("rustorrent"));
                let dir = AppPaths::linux_autostart_dir();
                match set_linux_autostart(&dir, &exe, false) {
                    Ok(()) => self.os_status_msg = Some(String::from("Autostart disabled.")),
                    Err(err) => self.os_status_msg = Some(err),
                }
            }
        });

        if let Some(msg) = &self.os_status_msg {
            ui.label(msg);
        }
    }

    fn render_network_privacy_section(&mut self, ui: &mut egui::Ui) {
        ui.heading("VPN Kill-Switch & Proxy Privacy");
        ui.checkbox(
            &mut self.net_kill_switch_input,
            "Enable VPN Kill-Switch (pause/block transfers if VPN drops)",
        );

        ui.horizontal(|ui| {
            ui.label("Required / Bound Interface:");
            ui.text_edit_singleline(&mut self.net_interface_input);
            if ui.button("Refresh Interfaces").clicked() {
                self.detected_interfaces = list_network_interfaces();
            }
            if ui.button("Auto (Any VPN)").clicked() {
                self.net_interface_input.clear();
            }
        });
        self.render_interface_quick_picks(ui);

        ui.horizontal(|ui| {
            ui.label("Proxy URL:");
            ui.text_edit_singleline(&mut self.net_proxy_input);
        });
        ui.small(
            "Supports http:// or https:// (HTTP) and socks5:// or socks5h:// (BitTorrent). Credentials are not stored.",
        );
        ui.checkbox(
            &mut self.net_disable_dht_on_proxy,
            "Disable BitTorrent DHT when proxy is configured",
        );

        if ui.button("Save Network Policy").clicked() {
            self.apply_network_policy();
        }
        if let Some(msg) = &self.kill_switch_status_msg {
            ui.label(msg);
        }
    }

    fn render_interface_quick_picks(&mut self, ui: &mut egui::Ui) {
        if self.detected_interfaces.is_empty() {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.small("Detected:");
            for iface in &self.detected_interfaces {
                let state = if iface.is_up { "UP" } else { "DOWN" };
                let kind = if iface.is_vpn_like { " [VPN]" } else { "" };
                let label = format!("{} ({state}{kind})", iface.name);
                let selected = self
                    .net_interface_input
                    .trim()
                    .eq_ignore_ascii_case(&iface.name);
                if ui.selectable_label(selected, label).clicked() {
                    self.net_interface_input = iface.name.clone();
                }
            }
        });
    }
}

/// Opens the native `eframe` desktop window and runs the event loop until closed.
///
/// # Errors
///
/// Returns [`eframe::Error`] if window creation or OpenGL/Wayland/X11 initialization fails.
pub fn launch_window<S: DownloadStore + 'static>(
    service: AppService<S>,
) -> Result<(), eframe::Error> {
    launch_window_with_torrent(service, None)
}

/// Opens the desktop window and, when `initial_torrent` is `Some`, opens the `.torrent`
/// file-selection preview modal immediately on startup.
///
/// # Errors
///
/// Returns [`eframe::Error`] if window creation or OpenGL/Wayland/X11 initialization fails.
pub fn launch_window_with_torrent<S: DownloadStore + 'static>(
    service: AppService<S>,
    initial_torrent: Option<PathBuf>,
) -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 740.0])
            .with_min_inner_size([880.0, 560.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "BioTorrent",
        options,
        Box::new(move |_cc| {
            let mut app = RustorrentApp::new(service);
            if let Some(path) = initial_torrent {
                app.new_kind = DownloadKind::Torrent;
                app.open_torrent_preview(&path);
            }
            Ok(Box::new(app))
        }),
    )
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

    #[test]
    fn submit_valid_http_url_clears_input_and_adds_task() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        app.new_name = String::from("https://example.com/ubuntu.iso");
        app.new_kind = DownloadKind::Http;

        app.submit_new_download();

        assert_eq!(app.downloads().len(), 1);
        assert_eq!(app.downloads()[0].name(), "ubuntu.iso");
        assert!(app.new_name.is_empty());
        assert_eq!(app.last_error(), None);
        app.cancel_task(app.downloads()[0].id());
    }

    #[test]
    fn submit_invalid_url_sets_error_without_adding_task() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        app.new_name = String::from("not-a-valid-url");
        app.new_kind = DownloadKind::Http;

        app.submit_new_download();

        assert!(app.downloads().is_empty());
        assert!(app.last_error().is_some());
    }

    #[test]
    fn filtered_downloads_respects_section_and_search_query() {
        let mut service = AppService::new(InMemoryStore::new());
        let id1 = service
            .add_download("Ubuntu-24.04.iso", DownloadKind::Torrent)
            .expect("valid");
        let id2 = service
            .add_download("Fedora-Workstation.iso", DownloadKind::Torrent)
            .expect("valid");
        service.start_download(id1).expect("start");
        service.pause_download(id2).expect("pause");

        let mut app = RustorrentApp::new(service);
        assert_eq!(app.filtered_downloads().len(), 2);

        app.active_section = NavSection::Active;
        let active = app.filtered_downloads();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id(), id1);

        app.active_section = NavSection::All;
        app.search_query = String::from("fedora");
        let searched = app.filtered_downloads();
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0].id(), id2);
    }

    #[test]
    fn toggle_theme_switches_between_dark_and_light() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        assert_eq!(app.theme(), ThemeMode::Dark);
        app.toggle_theme();
        assert_eq!(app.theme(), ThemeMode::Light);
        app.toggle_theme();
        assert_eq!(app.theme(), ThemeMode::Dark);
    }

    #[test]
    fn confirm_remove_deletes_selected_task_and_clears_selection() {
        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_download("sample.iso", DownloadKind::Torrent)
            .expect("valid");
        let mut app = RustorrentApp::new(service);
        app.selected_id = Some(id);
        app.pending_remove = Some(id);

        app.confirm_remove(RemoveMode::KeepFiles);

        assert!(app.downloads().is_empty());
        assert_eq!(app.selected_id, None);
        assert_eq!(app.pending_remove, None);
    }

    #[test]
    fn quota_auto_pause_pauses_active_transfers_when_exceeded() {
        use crate::domain::quota::QuotaPolicy;

        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_http_download("https://example.com/big.bin", None)
            .expect("valid");
        service.start_download(id).expect("start");
        service.set_quota_policy(QuotaPolicy {
            monthly_limit_bytes: Some(1000),
            warning_percent: 80,
            auto_pause_on_limit: true,
        });
        service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 1200,
            bytes_total: Some(5000),
            speed_bytes_per_sec: 1000,
            downloaded_delta: 1200,
            is_checking: false,
        }));

        let mut app = RustorrentApp::new(service);
        app.enforce_quota_policy();

        assert_eq!(app.downloads()[0].status(), DownloadStatus::Paused);
        assert!(app.last_error().is_some());
    }

    #[test]
    fn global_rate_limit_updates_watch_channel() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        assert_eq!(*app.rate_limit_tx.borrow(), None);
        app.set_global_rate_limit(RateLimit::bytes_per_sec(512 * 1024));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(512 * 1024));
    }

    #[test]
    fn schedules_and_seeding_policy_update_through_app_service() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        assert_eq!(
            app.service.seeding_policy(),
            SeedingPolicy::SeedUntilStopped
        );
        app.service
            .set_seeding_policy(SeedingPolicy::StopOnCompletion);
        assert_eq!(
            app.service.seeding_policy(),
            SeedingPolicy::StopOnCompletion
        );

        let id = app.service.add_schedule(ScheduleRule {
            id: 0,
            name: String::from("Night Owl"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(23, 0).expect("t"),
            end: LocalTime::new(6, 0).expect("t"),
            action: ScheduleAction::Allow,
        });
        assert_eq!(app.service.schedules().len(), 1);
        app.service.toggle_schedule(id);
        assert!(!app.service.schedules()[0].enabled);
        assert!(app.service.remove_schedule(id));
        assert!(app.service.schedules().is_empty());
    }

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
    fn torrent_preview_shows_real_name_and_filters_selected_files() {
        let bytes = make_synthetic_multifile_torrent(
            "Ubuntu-24.04-Bundle",
            &[("ubuntu.iso", 4096), ("SHA256SUMS", 256)],
        );
        let path =
            std::env::temp_dir().join(format!("rustorrent-gui-{}.torrent", std::process::id()));
        std::fs::write(&path, bytes).expect("write synthetic torrent");

        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        app.new_kind = DownloadKind::Torrent;
        app.new_name = path.to_string_lossy().into_owned();
        app.submit_new_download();

        // Preview modal opens first without queuing yet.
        assert!(app.downloads().is_empty());
        let preview = app.pending_torrent_mut().expect("preview should open");
        assert_eq!(preview.name, "Ubuntu-24.04-Bundle");
        assert_eq!(preview.files.len(), 2);

        // Selecting zero files must be rejected without closing the modal.
        for f in &mut preview.files {
            f.selected = false;
        }
        app.confirm_pending_torrent();
        assert!(app.downloads().is_empty());
        assert!(app.last_error().is_some());

        // Select only file 0 (`ubuntu.iso`) and confirm.
        let preview = app.pending_torrent_mut().expect("preview still open");
        preview.files[0].selected = true;
        preview.files[1].selected = false;
        app.confirm_pending_torrent();

        assert_eq!(app.downloads().len(), 1);
        let id = app.downloads()[0].id();
        assert_eq!(app.downloads()[0].name(), "Ubuntu-24.04-Bundle");
        let files = app.torrent_files(id).expect("stored file entries");
        assert!(files[0].selected);
        assert!(!files[1].selected);

        app.cancel_task(id);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn app_restart_restores_persisted_torrent_selection_and_http_resume_meta() {
        use crate::adapters::persistence::SqliteStore;

        let dir = std::env::temp_dir().join(format!("biotorrent-restart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let db_path = dir.join("biotorrent.db");
        let torrent_path = dir.join("bundle.torrent");
        std::fs::write(
            &torrent_path,
            make_synthetic_multifile_torrent("Show-S01", &[("ep1.mkv", 2048), ("ep2.mkv", 4096)]),
        )
        .expect("write torrent");

        let (torrent_id, http_id) = {
            let store = SqliteStore::open(&db_path).expect("open db");
            let mut app = RustorrentApp::new(AppService::new(store));
            app.new_kind = DownloadKind::Torrent;
            app.new_name = torrent_path.to_string_lossy().into_owned();
            app.submit_new_download();

            let preview = app.pending_torrent_mut().expect("preview");
            preview.files[0].selected = true;
            preview.files[1].selected = false;
            app.confirm_pending_torrent();

            let tid = app.downloads()[0].id();
            app.cancel_task(tid);

            let hid = app
                .service
                .add_http_download("https://example.com/archive.zip", None)
                .expect("add http");
            app.service.save_resume_meta(
                hid,
                &HttpResumeMeta {
                    etag: Some(String::from("\"etag-1\"")),
                    last_modified: Some(String::from("Wed, 21 Oct 2015 07:28:00 GMT")),
                    expected_total: Some(12345),
                },
            );
            (tid, hid)
        };

        // Reopen database in a fresh RustorrentApp instance.
        let store2 = SqliteStore::open(&db_path).expect("reopen db");
        let app2 = RustorrentApp::new(AppService::new(store2));
        let restored_torrent = app2
            .downloads()
            .iter()
            .find(|d| d.id() == torrent_id)
            .expect("restored torrent");
        assert_eq!(restored_torrent.name(), "Show-S01");

        let restored_files = app2.torrent_files(torrent_id).expect("restored files");
        assert_eq!(restored_files.len(), 2);
        assert!(restored_files[0].selected);
        assert!(!restored_files[1].selected);

        let restored_meta = app2.resume_meta.get(&http_id).expect("restored http meta");
        assert_eq!(restored_meta.etag.as_deref(), Some("\"etag-1\""));
        assert_eq!(restored_meta.expected_total, Some(12345));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn network_privacy_policy_and_kill_switch_enforce_invariants() {
        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_http_download("https://example.com/archive.tar.gz", None)
            .expect("add");
        service.start_download(id).expect("start");

        let mut app = RustorrentApp::new(service);
        app.net_kill_switch_input = true;
        app.net_interface_input = String::from("wg0");
        app.net_proxy_input = String::from("socks5://user:pass@127.0.0.1:1080");
        app.apply_network_policy();
        assert!(!app.service.network_policy().kill_switch_enabled);
        assert!(
            app.kill_switch_status_msg
                .as_deref()
                .is_some_and(|m| m.contains("credentials"))
        );

        app.net_proxy_input = String::from("http://127.0.0.1:8080");
        app.apply_network_policy();
        assert!(app.service.network_policy().kill_switch_enabled);
        assert_eq!(
            app.service.network_policy().required_interface.as_deref(),
            Some("wg0")
        );

        app.enforce_kill_switch_with_interfaces(&[NetworkInterfaceInfo {
            name: String::from("eth0"),
            is_up: true,
            is_vpn_like: false,
        }]);
        assert_eq!(app.downloads()[0].status(), DownloadStatus::Paused);
        assert!(app.last_error().is_some_and(|e| e.contains("wg0")));
    }

    #[test]
    fn toggle_torrent_file_updates_selection_persists_and_recomputes_selected_vs_full_size() {
        let path = std::env::temp_dir().join(format!(
            "biotorrent-live-toggle-{}.torrent",
            std::process::id()
        ));
        std::fs::write(
            &path,
            make_synthetic_multifile_torrent(
                "SeasonPack",
                &[("ep1.mkv", 2048), ("ep2.mkv", 4096), ("ep3.mkv", 1024)],
            ),
        )
        .expect("write torrent");

        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        app.new_kind = DownloadKind::Torrent;
        app.new_name = path.to_string_lossy().into_owned();
        app.submit_new_download();

        let preview = app.pending_torrent_mut().expect("preview");
        preview.files[0].selected = true;
        preview.files[1].selected = false;
        preview.files[2].selected = false;
        app.confirm_pending_torrent();

        let id = app.downloads()[0].id();
        app.cancel_task(id);
        assert_eq!(app.downloads()[0].bytes_total(), Some(2048));

        let initial_summary = summarize_torrent_files(app.torrent_files(id).expect("files"));
        assert_eq!(initial_summary.full_bytes, 7168);
        assert_eq!(initial_summary.selected_bytes, 2048);

        // User clicks "Download" on ep2.mkv
        app.toggle_torrent_file(id, 1, true);
        assert_eq!(app.downloads()[0].bytes_total(), Some(2048 + 4096));
        assert!(app.torrent_files(id).expect("files")[1].selected);

        // User clicks "Skip" on ep1.mkv
        app.toggle_torrent_file(id, 0, false);
        assert_eq!(app.downloads()[0].bytes_total(), Some(4096));
        assert!(!app.torrent_files(id).expect("files")[0].selected);

        // User clicks "Download All"
        app.set_all_torrent_files(id, true);
        assert_eq!(app.downloads()[0].bytes_total(), Some(7168));

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn pause_all_and_resume_all_toggle_eligible_tasks() {
        let mut service = AppService::new(InMemoryStore::new());
        let id1 = service
            .add_http_download("https://example.com/a.bin", None)
            .expect("valid");
        let id2 = service
            .add_http_download("https://example.com/b.bin", None)
            .expect("valid");
        service.start_download(id1).expect("start 1");
        service.start_download(id2).expect("start 2");

        let mut app = RustorrentApp::new(service);
        app.pause_all_active();
        assert_eq!(app.downloads()[0].status(), DownloadStatus::Paused);
        assert_eq!(app.downloads()[1].status(), DownloadStatus::Paused);

        app.resume_all_paused();
        assert!(matches!(
            app.downloads()[0].status(),
            DownloadStatus::Downloading | DownloadStatus::Queued
        ));
        assert!(matches!(
            app.downloads()[1].status(),
            DownloadStatus::Downloading | DownloadStatus::Queued
        ));
        app.pause_all_active();
    }

    #[test]
    fn speed_history_caps_at_forty_samples() {
        let mut app = RustorrentApp::new(AppService::new(InMemoryStore::new()));
        for i in 1..=50_u64 {
            app.record_speed_sample(i * 100);
        }
        assert_eq!(app.speed_history.len(), MAX_SPEED_SAMPLES);
        assert_eq!(app.speed_history.front(), Some(&1100));
        assert_eq!(app.speed_history.back(), Some(&5000));
    }
}
