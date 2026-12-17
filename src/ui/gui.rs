//! Desktop GUI shell built with `eframe` / `egui`.
//!
//! Express.js + React mental model:
//! - Think of this module as a thin immediate-mode view that talks to [`AppService`] instead of
//!   a database. Background HTTP downloads run on a `tokio` runtime and send `TransferEvent`s
//!   back over a bounded `mpsc` channel; the UI drains those events on each frame without ever
//!   blocking on network or disk I/O.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use tokio::sync::{OnceCell, mpsc, watch};

use crate::adapters::http::{HttpDownloader, HttpResumeMeta, TransferEvent, TransferProgress};
use crate::adapters::os::{AppPaths, install_linux_desktop_entry, set_linux_autostart};
use crate::adapters::torrent::TorrentAdapter;
use crate::application::{AppService, DownloadStore, RemoveMode};
use crate::domain::quota::{QuotaStatus, RateLimit};
use crate::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy,
};
use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, Priority, format_bytes};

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
            Self::Active => matches!(status, DownloadStatus::Downloading),
            Self::Queued => matches!(status, DownloadStatus::Queued),
            Self::Paused => matches!(status, DownloadStatus::Paused),
            Self::Completed => matches!(status, DownloadStatus::Completed),
        }
    }
}

/// Visual theme preference for the desktop shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    /// Low-glare dark palette (default).
    #[default]
    Dark,
    /// High-contrast light palette.
    Light,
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
}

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
    new_name: String,
    new_kind: DownloadKind,
    last_error: Option<String>,
    runtime: Option<tokio::runtime::Runtime>,
    downloader: Option<HttpDownloader>,
    torrent_adapter: Arc<OnceCell<TorrentAdapter>>,
    event_tx: mpsc::Sender<TransferEvent>,
    event_rx: mpsc::Receiver<TransferEvent>,
    telemetry_tx: mpsc::Sender<(DownloadId, usize, u64)>,
    telemetry_rx: mpsc::Receiver<(DownloadId, usize, u64)>,
    torrent_telemetry: HashMap<DownloadId, (usize, u64)>,
    rate_limit_tx: watch::Sender<Option<u64>>,
    rate_limit_kbps_input: String,
    quota_limit_mb_input: String,
    active_cancels: HashMap<DownloadId, watch::Sender<bool>>,
    resume_meta: HashMap<DownloadId, HttpResumeMeta>,
}

impl<S: DownloadStore> RustorrentApp<S> {
    /// Creates a new GUI state wrapping the given [`AppService`].
    pub fn new(service: AppService<S>) -> Self {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (telemetry_tx, telemetry_rx) = mpsc::channel(64);
        let (rate_limit_tx, _rate_limit_rx) = watch::channel(None);
        let runtime = tokio::runtime::Runtime::new().ok();
        let downloader = HttpDownloader::new().ok();
        let os_paths = AppPaths::resolve();
        let save_dir_input = os_paths
            .default_downloads_dir
            .to_string_lossy()
            .into_owned();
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
            rate_limit_tx,
            rate_limit_kbps_input: String::new(),
            quota_limit_mb_input: String::new(),
            active_cancels: HashMap::new(),
            resume_meta: HashMap::new(),
        }
    }

    /// Validates and submits the current "Add download" form input to [`AppService`].
    ///
    /// For [`DownloadKind::Http`], validates the URL via `add_http_download` and starts the
    /// background HTTP transfer immediately when a runtime is available.
    pub fn submit_new_download(&mut self) {
        let trimmed = self.new_name.trim().to_string();
        let result = match self.new_kind {
            DownloadKind::Http => self.service.add_http_download(&trimmed, None),
            DownloadKind::Torrent => {
                if trimmed.starts_with("magnet:?") {
                    self.service.add_magnet_download(&trimmed)
                } else {
                    self.service.add_torrent_file_download(Path::new(&trimmed))
                }
            }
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
                .filter(|d| d.status() == DownloadStatus::Downloading)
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

    fn start_task(&mut self, id: DownloadId) {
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
                let Some(downloader) = &self.downloader else {
                    self.active_cancels.remove(&id);
                    self.last_error = Some(String::from("HTTP background client is unavailable"));
                    return;
                };
                let downloader = downloader.clone();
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
                runtime.spawn(async move {
                    // Lazy initialization: no torrent sockets are opened until the user starts a torrent.
                    let adapter = match cell
                        .get_or_try_init(|| TorrentAdapter::new(save_dir.clone(), false))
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

                    let add_res = if source.starts_with("magnet:?") {
                        adapter.add_magnet(id, &source, None).await
                    } else {
                        adapter.add_torrent_file(id, Path::new(&source), None).await
                    };
                    if let Err(err) = add_res {
                        let _ = events_tx
                            .send(TransferEvent::Failed { id, error: err })
                            .await;
                        return;
                    }

                    loop {
                        if *cancel_rx.borrow() {
                            let _ = adapter.pause(id).await;
                            let bytes_done = adapter
                                .stats_snapshot(id)
                                .map(|s| s.bytes_done)
                                .unwrap_or(0);
                            let _ = events_tx
                                .send(TransferEvent::Paused {
                                    id,
                                    bytes_done,
                                    resume_meta: HttpResumeMeta::default(),
                                })
                                .await;
                            break;
                        }

                        if let Some(snap) = adapter.stats_snapshot(id) {
                            let _ =
                                telemetry_tx.try_send((id, snap.peers_live, snap.upload_speed_bps));
                            let _ = events_tx.try_send(TransferEvent::Progress(TransferProgress {
                                id,
                                bytes_done: snap.bytes_done,
                                bytes_total: Some(snap.bytes_total),
                                speed_bytes_per_sec: snap.download_speed_bps,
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
                                    })
                                    .await;
                                break;
                            }
                        }

                        tokio::select! {
                            _ = cancel_rx.changed() => {}
                            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                        }
                    }
                });
            }
        }
    }

    fn cancel_task(&mut self, id: DownloadId) {
        if let Some(cancel_tx) = self.active_cancels.remove(&id) {
            let _ = cancel_tx.send(true);
        }
    }

    fn drain_transfer_events(&mut self) {
        while let Ok((id, peers, up_bps)) = self.telemetry_rx.try_recv() {
            self.torrent_telemetry.insert(id, (peers, up_bps));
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
        }
    }
}

impl<S: DownloadStore> eframe::App for RustorrentApp<S> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_transfer_events();

        // Only wake the UI loop periodically while transfers are active (zero idle polling).
        if !self.active_cancels.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }

        let visuals = match self.theme {
            ThemeMode::Dark => egui::Visuals::dark(),
            ThemeMode::Light => egui::Visuals::light(),
        };
        ui.ctx().set_visuals(visuals);

        let mut pending_action: Option<UiAction> = None;

        // Left navigation sidebar: section filters + theme toggle.
        egui::Panel::left("sidebar")
            .resizable(false)
            .default_size(175.0)
            .show(ui, |ui| {
                ui.heading("Rustorrent");
                ui.separator();

                for section in NavSection::ALL_SECTIONS {
                    let label = if matches!(
                        section,
                        NavSection::Quota | NavSection::Schedules | NavSection::Settings
                    ) {
                        String::from(section.label())
                    } else {
                        let count = self.count_for(section);
                        format!("{} ({count})", section.label())
                    };
                    if ui
                        .selectable_label(self.active_section == section, label)
                        .clicked()
                    {
                        self.active_section = section;
                    }
                }

                ui.separator();
                let used = format_bytes(self.service.quota().total_bytes());
                ui.label(format!("Session/Month: {used}"));
                if let QuotaStatus::Warning {
                    used_bytes,
                    limit_bytes,
                } = self.service.quota_status()
                {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!(
                            "Quota warning: {} / {}",
                            format_bytes(used_bytes),
                            format_bytes(limit_bytes)
                        ),
                    );
                }

                ui.separator();
                let theme_label = match self.theme {
                    ThemeMode::Dark => "Theme: Dark (switch)",
                    ThemeMode::Light => "Theme: Light (switch)",
                };
                if ui.button(theme_label).clicked() {
                    self.toggle_theme();
                }
            });

        // Right details panel: shown whenever a valid task is selected.
        if let Some(selected_id) = self.selected_id
            && let Some(selected) = self
                .service
                .list_downloads()
                .iter()
                .find(|d| d.id() == selected_id)
        {
            egui::Panel::right("details")
                .default_size(270.0)
                .show(ui, |ui| {
                    ui.heading("Details");
                    ui.separator();
                    ui.label(format!("ID: {}", selected.id()));
                    ui.label(format!("Name: {}", selected.name()));
                    if let Some(url) = selected.source_url() {
                        ui.label(format!("URL: {url}"));
                    }
                    ui.label(format!("Type: {}", selected.kind()));
                    ui.label(format!("Status: {}", selected.status()));

                    let total_label = match selected.bytes_total() {
                        Some(bytes) => format_bytes(bytes),
                        None => String::from("unknown"),
                    };
                    ui.label(format!(
                        "Progress: {} / {total_label}",
                        format_bytes(selected.bytes_done())
                    ));
                    ui.label(format!(
                        "Speed: {}/s",
                        format_bytes(selected.speed_bytes_per_sec())
                    ));
                    if selected.kind() == DownloadKind::Torrent {
                        let (peers, up_bps) = self
                            .torrent_telemetry
                            .get(&selected.id())
                            .copied()
                            .unwrap_or((0, 0));
                        ui.label(format!("Peers (live): {peers}"));
                        ui.label(format!("Upload speed: {}/s", format_bytes(up_bps)));
                    }
                    if let Some(frac) = selected.progress_fraction() {
                        ui.add(egui::ProgressBar::new(frac).show_percentage());
                    }
                    if let Some(err) = selected.last_error() {
                        ui.colored_label(egui::Color32::LIGHT_RED, err);
                    }

                    ui.separator();
                    ui.label("Priority:");
                    ui.horizontal(|ui| {
                        for prio in [Priority::Low, Priority::Normal, Priority::High] {
                            let label = prio.to_string();
                            if ui
                                .selectable_label(selected.priority() == prio, label)
                                .clicked()
                            {
                                pending_action = Some(UiAction::SetPriority(selected.id(), prio));
                            }
                        }
                    });

                    ui.separator();
                    ui.horizontal(|ui| {
                        match selected.status() {
                            DownloadStatus::Queued
                            | DownloadStatus::Paused
                            | DownloadStatus::Stopped
                            | DownloadStatus::Failed => {
                                if ui.button("Start").clicked() {
                                    pending_action = Some(UiAction::Start(selected.id()));
                                }
                            }
                            DownloadStatus::Downloading => {
                                if ui.button("Pause").clicked() {
                                    pending_action = Some(UiAction::Pause(selected.id()));
                                }
                            }
                            DownloadStatus::Completed => {}
                        }
                        if matches!(
                            selected.status(),
                            DownloadStatus::Queued
                                | DownloadStatus::Downloading
                                | DownloadStatus::Paused
                        ) && ui.button("Stop").clicked()
                        {
                            pending_action = Some(UiAction::Stop(selected.id()));
                        }
                        if ui.button("Remove").clicked() {
                            pending_action = Some(UiAction::RequestRemove(selected.id()));
                        }
                    });
                });
        }

        // Main panel: Bandwidth & Quota, Schedules, or download list.
        egui::CentralPanel::default().show(ui, |ui| {
            if self.active_section == NavSection::Quota {
                self.render_quota_panel(ui);
                return;
            }
            if self.active_section == NavSection::Schedules {
                self.render_schedules_panel(ui);
                return;
            }
            if self.active_section == NavSection::Settings {
                self.render_settings_panel(ui);
                return;
            }

            ui.horizontal(|ui| {
                ui.label("Search:");
                ui.text_edit_singleline(&mut self.search_query);
                if !self.search_query.is_empty() && ui.button("Clear").clicked() {
                    self.search_query.clear();
                }
                ui.separator();
                ui.label("Save to:");
                ui.text_edit_singleline(&mut self.save_dir_input);
            });

            ui.horizontal(|ui| {
                ui.label("Add URL:");
                let response = ui.text_edit_singleline(&mut self.new_name);
                ui.selectable_value(&mut self.new_kind, DownloadKind::Http, "HTTP");
                ui.selectable_value(&mut self.new_kind, DownloadKind::Torrent, "Torrent");

                let enter_pressed =
                    response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Add").clicked() || enter_pressed {
                    self.submit_new_download();
                }
            });

            if let Some(err) = &self.last_error {
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            }

            if let Some(target_id) = self.pending_remove {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.colored_label(
                        egui::Color32::YELLOW,
                        format!("Remove {target_id}? Choose what to do with downloaded files:"),
                    );
                    if ui.button("Keep files").clicked() {
                        pending_action = Some(UiAction::ConfirmRemove(RemoveMode::KeepFiles));
                    }
                    if ui.button("Delete files").clicked() {
                        pending_action = Some(UiAction::ConfirmRemove(RemoveMode::DeleteFiles));
                    }
                    if ui.button("Cancel").clicked() {
                        pending_action = Some(UiAction::CancelRemove);
                    }
                });
            }

            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| {
                let downloads = self.filtered_downloads();
                if downloads.is_empty() {
                    ui.label(
                        "No matching downloads. Paste an http:// or https:// URL above to start.",
                    );
                    return;
                }

                for dl in downloads {
                    let is_selected = self.selected_id == Some(dl.id());
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            let total = match dl.bytes_total() {
                                Some(bytes) => format_bytes(bytes),
                                None => String::from("unknown"),
                            };
                            let speed_txt = if dl.speed_bytes_per_sec() > 0 {
                                format!(" @ {}/s", format_bytes(dl.speed_bytes_per_sec()))
                            } else {
                                String::new()
                            };
                            let row_text = format!(
                                "{} [{}] {} ({}) — {} ({} / {total}{speed_txt})",
                                dl.id(),
                                dl.kind(),
                                dl.status(),
                                dl.priority(),
                                dl.name(),
                                format_bytes(dl.bytes_done()),
                            );
                            if ui.selectable_label(is_selected, row_text).clicked() {
                                pending_action = Some(UiAction::Select(dl.id()));
                            }

                            match dl.status() {
                                DownloadStatus::Queued
                                | DownloadStatus::Paused
                                | DownloadStatus::Stopped
                                | DownloadStatus::Failed => {
                                    if ui.button("Start").clicked() {
                                        pending_action = Some(UiAction::Start(dl.id()));
                                    }
                                }
                                DownloadStatus::Downloading => {
                                    if ui.button("Pause").clicked() {
                                        pending_action = Some(UiAction::Pause(dl.id()));
                                    }
                                }
                                DownloadStatus::Completed => {}
                            }
                        });

                        if let Some(frac) = dl.progress_fraction() {
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_width(420.0)
                                    .show_percentage(),
                            );
                        }
                    });
                    ui.add_space(4.0);
                }
            });
        });

        if let Some(action) = pending_action {
            self.apply_action(action);
        }
    }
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
                        self.os_status_msg = Some(format!("Installed {}", path.display()));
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
}

/// Opens the native `eframe` desktop window and runs the event loop until closed.
///
/// # Errors
///
/// Returns [`eframe::Error`] if window creation or OpenGL/Wayland/X11 initialization fails.
pub fn launch_window<S: DownloadStore + 'static>(
    service: AppService<S>,
) -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([980.0, 640.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Rustorrent",
        options,
        Box::new(|_cc| Ok(Box::new(RustorrentApp::new(service)))),
    )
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
}
