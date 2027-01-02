//! Native `wry` + `tao` WebView desktop shell for BioTorrent.
//!
//! Renders the embedded HTML/CSS/JS Ember Glassmorphism frontend over a custom `biotorrent://`
//! protocol with zero open TCP ports and zero bundled Chromium. While idle the event loop
//! sleeps until the next schedule check, or indefinitely when no rules are enabled.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tao::event_loop::{ControlFlow, EventLoopProxy};
use tokio::sync::{OnceCell, mpsc, watch};

use crate::adapters::artwork::ArtworkResolver;
use crate::adapters::browser::{self, NativeRequest, NativeResponse, PROTOCOL_VERSION};
use crate::adapters::handoff::{HandoffCommand, HandoffRequest};
use crate::adapters::http::{HttpConfig, HttpDownloader};
use crate::adapters::os::{
    AppPaths, LINUX_DESKTOP_FILE, LaunchIntent, install_linux_desktop_entry,
    list_network_interfaces, open_folder_in_file_manager, register_linux_mime_defaults,
    set_linux_autostart,
};
use crate::adapters::torrent::{TorrentAdapter, inspect_torrent_bytes};
use crate::application::{AppService, DownloadStore, RemoveMode, UiPreferences};
use crate::domain::network::{ConnectionConfig, KillSwitchDecision, NetworkInterfaceInfo};
use crate::domain::quota::{QuotaStatus, RateLimit};
use crate::domain::schedule::{ScheduleAction, SeedingPolicy};
use crate::domain::{
    Download, DownloadId, DownloadKind, DownloadStatus, HttpResumeMeta, Priority, TorrentFileEntry,
    TransferEvent, format_bytes, summarize_torrent_files,
};
use crate::ui::bridge::{
    DownloadCardDto, PendingTorrentDto, SectionCountsDto, TorrentFileDto, build_download_card_dto,
    compute_counts, make_network_policy_dto, normalize_section, section_matches,
};
use crate::ui::reveal_source_url;
pub use crate::ui::theme::ThemeMode;

mod artwork;
mod drops;
mod dto;
mod live_updates;
mod policies;
mod torrent_worker;
mod webview;

#[cfg(test)]
use artwork::ArtworkSearchResult;
use artwork::{ArtworkLookup, ArtworkPicker, build_artwork_resolver};
use drops::{DropImport, DropReason};
use dto::DesktopCommand;
pub use dto::{
    ArtworkPickerStateDto, ConnectionConfigDto, DesktopDownloadCardDto, DesktopSnapshot,
    InterfaceViewDto, OsPathsViewDto, ScheduleViewDto, webview_data_dir,
};
use policies::effective_limits;
#[cfg(test)]
use policies::{SCHEDULE_PAUSE_MESSAGE, schedule_time};
pub use torrent_worker::compute_smooth_torrent_bytes;
use torrent_worker::{
    ResolvedTorrentMeta, TorrentAction, TorrentControls, TorrentTelemetry, TorrentWorker,
    restore_persisted_metadata,
};
#[cfg(test)]
use webview::serve_protocol_request;
use webview::{UserEvent, pick_torrent_file_dialog};
pub use webview::{launch_desktop, launch_window, launch_window_with_torrent};

const MAX_SPEED_SAMPLES: usize = 40;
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
    // First replaced sample per ID, released at the beginning of the next drain.
    changed_file_progress: HashMap<DownloadId, Option<Vec<u64>>>,
    artwork_revisions: HashMap<DownloadId, u64>,
    artwork_picker: Option<ArtworkPicker>,
    last_error: Option<String>,
    status_message: Option<String>,
    last_drop_request_id: Option<String>,
    // Cancel the import decision before dropping the runtime, which waits for
    // blocking workers to release their unconfirmed managed files.
    pending_drop: Option<DropImport>,
    runtime: Option<tokio::runtime::Runtime>,
    downloader: Option<HttpDownloader>,
    artwork_resolver: Option<ArtworkResolver>,
    artwork_shared: Arc<Mutex<ArtworkLookup>>,
    torrent_adapter: Arc<OnceCell<TorrentAdapter>>,
    torrent_adapter_stale: bool,
    event_tx: mpsc::Sender<TransferEvent>,
    event_rx: mpsc::Receiver<TransferEvent>,
    telemetry_tx: mpsc::Sender<TorrentTelemetry>,
    telemetry_rx: mpsc::Receiver<TorrentTelemetry>,
    resolved_meta_tx: mpsc::Sender<ResolvedTorrentMeta>,
    resolved_meta_rx: mpsc::Receiver<ResolvedTorrentMeta>,
    torrent_workers: HashMap<DownloadId, TorrentWorker>,
    // A cancelled worker still owns its partial until its terminal event.
    cancelling_http: HashSet<DownloadId>,
    pending_http_deletes: HashSet<DownloadId>,
    pending_manual_starts: HashSet<DownloadId>,
    torrent_bytes: (u64, u64),
    torrent_controls: watch::Sender<TorrentControls>,
    shutting_down: bool,
    launch_feedback_pending: bool,
    rate_limit_tx: watch::Sender<Option<u64>>,
    active_cancels: HashMap<DownloadId, watch::Sender<bool>>,
    resume_meta: HashMap<DownloadId, HttpResumeMeta>,
    last_persist_at: Instant,
    last_speed_sample_at: Instant,
    last_kill_switch_check: Instant,
    interface_probe: fn() -> Vec<NetworkInterfaceInfo>,
    next_schedule_check: Option<Instant>,
    active_schedule_action: ScheduleAction,
    speed_history: VecDeque<u64>,
    detected_interfaces: Vec<NetworkInterfaceInfo>,
    revealed_source_url: Option<String>,
    event_proxy: Option<EventLoopProxy<UserEvent>>,
}

impl DesktopApp<crate::adapters::InMemoryStore> {
    /// Seeds the snapshot benchmark's in-memory controller without starting any transfers.
    /// Each active torrent receives its own metadata and progress, as on a live desktop.
    #[doc(hidden)]
    pub fn snapshot_benchmark_fixture(
        service: AppService<crate::adapters::InMemoryStore>,
        files: &[TorrentFileEntry],
        progress: &[u64],
    ) -> Self {
        let mut app = Self::new(service);
        app.auto_fetch_artwork = false;
        app.os_paths = AppPaths {
            data_dir: "/sample/data".into(),
            config_dir: "/sample/config".into(),
            db_path: "/sample/data/db.sqlite3".into(),
            default_downloads_dir: "/sample/downloads".into(),
        };
        app.save_dir = app.os_paths.default_downloads_dir.display().to_string();
        for dl in app.service.list_downloads() {
            if dl.kind() == DownloadKind::Torrent && dl.is_active() {
                app.torrent_files.insert(dl.id(), files.to_vec());
                app.torrent_file_progress.insert(dl.id(), progress.to_vec());
                app.torrent_telemetry.insert(dl.id(), (8, 64 * 1024));
            }
        }
        app
    }
}

impl<S: DownloadStore> DesktopApp<S> {
    /// Overrides the profile data directory used for managed torrent imports and caches.
    #[doc(hidden)]
    pub fn with_data_dir(mut self, data_dir: PathBuf) -> Self {
        self.os_paths.data_dir = data_dir;
        self
    }

    /// Creates a new headless [`DesktopApp`] wrapping `service` and restoring persisted metadata.
    pub fn new(service: AppService<S>) -> Self {
        let (event_tx, event_rx) = mpsc::channel(128);
        let (telemetry_tx, telemetry_rx) = mpsc::channel(64);
        let (resolved_meta_tx, resolved_meta_rx) = mpsc::channel(32);
        let prefs = service.ui_preferences().clone();
        let initial_theme = if prefs.theme.eq_ignore_ascii_case("light") {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        let (down, up) = effective_limits(&prefs, ScheduleAction::Allow);
        let (rate_limit_tx, _rate_limit_rx) = watch::channel(down);
        let runtime = tokio::runtime::Runtime::new().ok();
        let net_policy = service.network_policy().clone();
        let downloader = Self::http_downloader(&service).ok();
        let (torrent_controls, _) = watch::channel(TorrentControls {
            down,
            up,
            seeding: service.seeding_policy(),
        });
        let os_paths = AppPaths::resolve();
        let save_dir = prefs.save_dir.unwrap_or_else(|| {
            os_paths
                .default_downloads_dir
                .to_string_lossy()
                .into_owned()
        });
        let artwork_resolver = build_artwork_resolver(
            &os_paths.data_dir,
            net_policy.proxy_url.as_deref(),
            service.tmdb_token(),
        );

        let (torrent_files, resume_meta, titles, restore_error) =
            restore_persisted_metadata(&service);
        let last_error = service
            .last_storage_error()
            .map(ToOwned::to_owned)
            .or(restore_error);
        let selected_id = service.list_downloads().first().map(Download::id);
        let artwork_shared = Arc::new(Mutex::new(ArtworkLookup {
            resolver: artwork_resolver.clone(),
            titles,
        }));

        let mut app = Self {
            service,
            active_section: String::from("all"),
            theme: initial_theme,
            search_query: String::new(),
            save_dir,
            os_paths,
            auto_fetch_artwork: prefs.auto_fetch_artwork,
            selected_id,
            pending_torrent: None,
            torrent_files,
            torrent_telemetry: HashMap::new(),
            torrent_file_progress: HashMap::new(),
            changed_file_progress: HashMap::new(),
            artwork_revisions: HashMap::new(),
            artwork_picker: None,
            last_error,
            status_message: None,
            last_drop_request_id: None,
            pending_drop: None,
            runtime,
            downloader,
            artwork_resolver,
            artwork_shared,
            torrent_adapter: Arc::new(OnceCell::new()),
            torrent_adapter_stale: false,
            event_tx,
            event_rx,
            telemetry_tx,
            telemetry_rx,
            resolved_meta_tx,
            resolved_meta_rx,
            torrent_workers: HashMap::new(),
            cancelling_http: HashSet::new(),
            pending_http_deletes: HashSet::new(),
            pending_manual_starts: HashSet::new(),
            torrent_bytes: (0, 0),
            torrent_controls,
            shutting_down: false,
            launch_feedback_pending: false,
            rate_limit_tx,
            active_cancels: HashMap::new(),
            resume_meta,
            last_persist_at: Instant::now(),
            last_speed_sample_at: Instant::now(),
            last_kill_switch_check: Instant::now(),
            interface_probe: list_network_interfaces,
            next_schedule_check: None,
            active_schedule_action: ScheduleAction::Allow,
            speed_history: VecDeque::with_capacity(MAX_SPEED_SAMPLES),
            detected_interfaces: Vec::new(),
            revealed_source_url: None,
            event_proxy: None,
        };
        app.refresh_schedule();
        app
    }

    fn set_event_proxy(&mut self, proxy: EventLoopProxy<UserEvent>) {
        self.event_proxy = Some(proxy);
    }

    /// Reveals the raw source URL/magnet for `id` once, for an explicit copy request.
    ///
    /// The value is delivered in exactly one snapshot and is never written to logs.
    fn reveal_source(&mut self, id: DownloadId) {
        self.revealed_source_url = reveal_source_url(self.service.list_downloads(), id);
    }

    /// Drops any revealed source URL after it has been pushed to the WebView exactly once.
    pub fn clear_revealed_source(&mut self) {
        self.revealed_source_url = None;
    }

    fn handle_launch_intents(&mut self, intents: Vec<LaunchIntent>) {
        self.launch_feedback_pending = !intents.is_empty();
        // Process every argument but keep the first failure visible at startup.
        let mut first_error = self.last_error.take();
        for intent in intents {
            self.handle_handoff(HandoffCommand::Open(intent));
            first_error = first_error.or_else(|| self.last_error.take());
        }
        self.last_error = first_error;
    }

    fn handle_live_handoff(&mut self, request: HandoffRequest) -> bool {
        // A timeout can leave a queued event behind while the desktop is busy.
        if request.reply.is_closed() {
            return false;
        }
        let is_ping = matches!(&request.command, HandoffCommand::Browser(req) if browser::is_ping_request(req));
        let show_rejection = matches!(&request.command, HandoffCommand::Open(_));
        let response = self.handle_handoff(request.command);
        let activate = !is_ping && !self.shutting_down && (response.ok || show_rejection);
        // The caller may have gone away during submission. The desktop still
        // needs to render any changes that were already committed.
        let _ = request.reply.send(response);
        activate
    }

    /// Applies a launch or browser request to the desktop's live queue.
    /// A successful add acknowledges registration even when policy defers the transfer.
    /// A local file only opens a preview until the user confirms their selection.
    pub fn handle_handoff(&mut self, command: HandoffCommand) -> NativeResponse {
        if self.shutting_down {
            return NativeResponse::err("Desktop is shutting down.");
        }
        let from_browser = matches!(&command, HandoffCommand::Browser(_));
        let request = match command {
            HandoffCommand::Focus => {
                return NativeResponse::accepted("Desktop activated.");
            }
            HandoffCommand::Open(LaunchIntent::OpenTorrentFile(path)) => {
                self.open_torrent_preview(&path);
                return match &self.last_error {
                    Some(err) => NativeResponse::err(err.clone()),
                    None => NativeResponse::accepted("Torrent preview opened."),
                };
            }
            // Preserve the OS classification of HTTP links ending in .torrent.
            HandoffCommand::Open(
                LaunchIntent::OpenHttpUrl(url) | LaunchIntent::OpenMagnet(url),
            ) => NativeRequest {
                version: PROTOCOL_VERSION,
                action: "add".into(),
                url,
                filename: None,
            },
            HandoffCommand::Browser(request) if browser::is_ping_request(&request) => {
                return NativeResponse::pong(true);
            }
            HandoffCommand::Browser(request) => request,
        };
        let response = browser::handle_request(&mut self.service, request);
        // Browser errors can include untrusted action text. Return them only
        // to the caller, keeping the desktop's copyable diagnostics unchanged.
        if from_browser && !response.ok {
            return response;
        }
        self.status_message = None;
        if let Some(id) = response.id {
            // An external add should be visible even from Settings or a filtered list.
            self.active_section = "all".into();
            self.search_query.clear();
            self.download_added(DownloadId::new(id));
        } else {
            self.last_error = Some(response.message.clone());
        }
        response
    }

    /// Parses and runs a single JSON command string received from the WebView.
    pub fn handle_ipc_json(&mut self, raw_json: &str) {
        if raw_json.len() > drops::MAX_DROP_IPC_BYTES {
            self.last_error = Some(DropReason::TooLarge.message().into());
            self.status_message = None;
            return;
        }
        let command = serde_json::from_str::<DesktopCommand>(raw_json);
        // Preserve launch feedback until the initial WebView state request.
        // Later commands retain the usual acknowledgement behavior.
        let keep_launch_feedback = std::mem::take(&mut self.launch_feedback_pending)
            && matches!(command, Ok(DesktopCommand::GetState));
        if !keep_launch_feedback {
            self.last_error = None;
            self.status_message = None;
        }
        match command {
            Ok(cmd) => self.apply_command(cmd),
            Err(_) => {
                self.last_error = Some(String::from("Invalid UI command."));
            }
        }
        if let Some(err) = self.service.take_storage_error() {
            self.last_error = Some(err);
            self.status_message = None;
        }
    }

    fn select_download(&mut self, id: Option<DownloadId>) {
        if self
            .artwork_picker
            .as_ref()
            .is_some_and(|picker| Some(*picker.request) != id)
        {
            self.artwork_picker = None;
        }
        self.selected_id = id;
    }

    fn apply_command(&mut self, cmd: DesktopCommand) {
        match cmd {
            DesktopCommand::GetState => {}
            DesktopCommand::SetSection { section } => {
                self.active_section = normalize_section(&section);
            }
            DesktopCommand::SetSearch { query } => self.search_query = query,
            DesktopCommand::ToggleTheme => self.toggle_theme(),
            DesktopCommand::SetAutoFetchArtwork { enabled } => {
                if self.edit_ui_preferences(|prefs| prefs.auto_fetch_artwork = enabled) {
                    self.auto_fetch_artwork = enabled;
                }
            }
            DesktopCommand::SetSaveDir { path } => {
                let trimmed = path.trim();
                if !trimmed.is_empty()
                    && self.edit_ui_preferences(|prefs| prefs.save_dir = Some(trimmed.to_owned()))
                {
                    self.save_dir = trimmed.to_owned();
                }
            }
            DesktopCommand::Select { id } => {
                let id = DownloadId::new(id);
                if self.service.list_downloads().iter().any(|d| d.id() == id) {
                    self.select_download(Some(id));
                } else {
                    self.last_error = Some(String::from("Download no longer available."));
                }
            }
            DesktopCommand::AddDownload { input, kind } => self.submit_download(&input, &kind),
            DesktopCommand::BrowseTorrent => self.spawn_browse_dialog(),
            DesktopCommand::DropInput { input, request_id } => {
                if self.acknowledge_drop_request(request_id) {
                    self.drop_input(input);
                }
            }
            DesktopCommand::DropTorrent {
                name,
                bytes,
                request_id,
            } => {
                if self.acknowledge_drop_request(request_id) {
                    self.drop_torrent(name, bytes);
                }
            }
            DesktopCommand::DropError { reason } => {
                self.last_error = Some(reason.message().into());
            }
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
            DesktopCommand::CancelPendingTorrent => self.cancel_pending_torrent(),
            DesktopCommand::CopySource { id } => self.reveal_source(DownloadId::new(id)),
            DesktopCommand::SetRateLimit { bytes_per_sec } => {
                self.set_global_rate_limit(RateLimit::bytes_per_sec(bytes_per_sec.unwrap_or(0)));
            }
            DesktopCommand::SetUploadLimit { bytes_per_sec } => {
                self.set_global_upload_limit(RateLimit::bytes_per_sec(bytes_per_sec.unwrap_or(0)));
            }
            DesktopCommand::SetMaxConcurrent { max } => {
                if self.service.set_max_concurrent(max.clamp(1, 16)) {
                    self.start_next_queued();
                }
            }
            DesktopCommand::SetQuotaPolicy {
                monthly_limit_bytes,
                auto_pause_on_limit,
            } => self.update_quota_policy(monthly_limit_bytes, auto_pause_on_limit),
            DesktopCommand::ResetQuota => {
                self.sample_torrent_payload();
                if self.service.reset_quota() {
                    self.status_message = Some(String::from("Monthly quota counters reset."));
                }
            }
            DesktopCommand::SetSeedingPolicy { policy } => self.update_seeding_policy(&policy),
            DesktopCommand::AddSchedulePreset { preset } => self.add_schedule_preset(&preset),
            DesktopCommand::ToggleSchedule { id } => {
                let saved = self.service.toggle_schedule(id);
                self.finish_schedule_edit(saved);
            }
            DesktopCommand::RemoveSchedule { id } => {
                let saved = self.service.remove_schedule(id);
                self.finish_schedule_edit(saved);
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
            DesktopCommand::SaveConnectionConfig {
                http_connections,
                listen_port,
                enable_upnp,
                enable_utp,
                peer_limit,
                allow_upload_and_seeding,
            } => self.apply_connection_config(ConnectionConfig {
                http_connections,
                listen_port,
                enable_upnp,
                enable_utp,
                peer_limit,
                allow_upload_and_seeding,
            }),
            DesktopCommand::RefreshInterfaces => {
                self.detected_interfaces = (self.interface_probe)();
            }
            DesktopCommand::InstallDesktopEntry => self.install_desktop_entry(),
            DesktopCommand::InstallBrowserHosts => self.install_browser_extension_hosts(),
            DesktopCommand::SetAutostart { enabled } => self.set_autostart(enabled),
            DesktopCommand::RefreshArtwork { id } => {
                self.spawn_artwork_fetch(DownloadId::new(id), true);
            }
            DesktopCommand::SaveTmdbToken { token } => self.save_tmdb_token(token),
            DesktopCommand::SearchArtwork {
                id,
                query,
                category,
            } => self.spawn_artwork_search(DownloadId::new(id), query, category),
            DesktopCommand::ApplyArtworkUrl { id, image_url } => {
                self.spawn_apply_artwork_url(DownloadId::new(id), image_url);
            }
            DesktopCommand::PickLocalArtwork { id } => {
                self.spawn_local_artwork_picker(DownloadId::new(id));
            }
            DesktopCommand::CloseArtworkPicker => self.artwork_picker = None,
            DesktopCommand::OpenFolder => {
                if let Err(err) = open_folder_in_file_manager(Path::new(&self.save_dir)) {
                    self.last_error = Some(err);
                }
            }
        }
    }

    /// Reads and inspects a local `.torrent` file, opening the file-selection modal.
    /// Leaves an unconfirmed preview intact until the user confirms or cancels it.
    pub fn open_torrent_preview(&mut self, path: &Path) {
        self.status_message = None;
        if self.pending_torrent.is_some() || self.pending_drop.is_some() {
            self.last_error =
                Some("Finish the current torrent preview before opening another file.".into());
            return;
        }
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
            Ok(id) => self.download_added(id),
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    fn download_added(&mut self, id: DownloadId) {
        self.sync_artwork_title(id);
        self.select_download(Some(id));
        self.last_error = None;
        self.start_next_queued();
        self.spawn_artwork_fetch(id, false);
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
        let pending_path = Path::new(&pending.path);
        let (managed_path, created_copy) =
            if drops::is_managed_import_path(&self.os_paths.data_dir, pending_path) {
                (pending_path.to_path_buf(), false)
            } else {
                match drops::copy_external_torrent_to_managed(&self.os_paths.data_dir, pending_path)
                {
                    Ok(path) => (path, true),
                    Err(err) => {
                        self.pending_torrent = Some(pending);
                        self.last_error = Some(err);
                        return;
                    }
                }
            };
        match self
            .service
            .add_torrent_file_download_with_name(&managed_path, Some(&pending.name))
        {
            Ok(id) => {
                self.keep_dropped_torrent();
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
                self.service.save_torrent_files(id, &entries);
                self.service.save_torrent_selection(id, selected_indices);
                self.service
                    .update_download_total(id, Some(summary.selected_bytes));
                self.torrent_files.insert(id, entries);
                self.sync_artwork_title(id);
                self.select_download(Some(id));
                self.start_next_queued();
                self.spawn_artwork_fetch(id, false);
            }
            Err(err) => {
                if created_copy {
                    drops::remove_managed_import_if_unused(
                        &self.os_paths.data_dir,
                        &managed_path,
                        false,
                    );
                }
                self.pending_torrent = Some(pending);
                self.last_error = Some(err.to_string());
            }
        }
    }

    fn editable_torrent_files(&mut self, id: DownloadId) -> Option<&mut [TorrentFileEntry]> {
        // The worker snapshots the selection before registering a handle. Check
        // registration first, then verification, which may continue while paused.
        let adapter = self.torrent_adapter.get();
        let starting = self
            .torrent_workers
            .get(&id)
            .is_some_and(|worker| worker.action == TorrentAction::Transfer)
            && !adapter.is_some_and(|adapter| adapter.is_managed(id));
        if starting || adapter.is_some_and(|adapter| adapter.is_checking(id)) {
            self.last_error = Some(String::from(
                "Wait for file verification to finish before changing the selection. Resume the torrent if paused.",
            ));
            return None;
        }
        self.torrent_files.get_mut(&id).map(Vec::as_mut_slice)
    }

    /// Toggles selection (`Download` vs `Skip`) for one file inside a `.torrent` task.
    pub fn toggle_torrent_file(&mut self, id: DownloadId, file_index: usize, download: bool) {
        let Some(entries) = self.editable_torrent_files(id) else {
            return;
        };
        if let Some(entry) = entries.iter_mut().find(|e| e.index == file_index) {
            entry.selected = download;
            self.sync_torrent_file_selection(id);
        }
    }

    /// Selects or skips every file in a `.torrent` task.
    pub fn set_all_torrent_files(&mut self, id: DownloadId, download: bool) {
        let Some(entries) = self.editable_torrent_files(id) else {
            return;
        };
        for entry in entries {
            entry.selected = download;
        }
        self.sync_torrent_file_selection(id);
    }

    /// Pauses all active or queued transfers and persists state.
    pub fn pause_all_active(&mut self) {
        self.pending_manual_starts.clear();
        self.stop_seeders();
        let ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| d.is_active() || d.status() == DownloadStatus::Queued)
            .map(Download::id)
            .collect();
        for id in ids {
            self.cancel_task(id);
            if let Err(err) = self.service.pause_download(id) {
                self.last_error = Some(err.to_string());
            }
        }
        self.service.persist_all();
    }

    /// Returns paused transfers to the priority queue when start policies allow it.
    pub fn resume_all_paused(&mut self) {
        if !self.policies_allow_start() {
            return;
        }
        let ids: Vec<DownloadId> = self
            .service
            .list_downloads()
            .iter()
            .filter(|d| {
                d.status() == DownloadStatus::Paused
                    && !self.removing_torrent(d.id())
                    && !self.pending_http_deletes.contains(&d.id())
            })
            .map(Download::id)
            .collect();
        for id in ids {
            self.pending_manual_starts.remove(&id);
            if let Err(err) = self.service.requeue_download(id) {
                self.last_error = Some(err.to_string());
            }
        }
        self.start_next_queued();
    }

    fn edit_ui_preferences(&mut self, edit: impl FnOnce(&mut UiPreferences)) -> bool {
        // Runtime caps and the resolved default folder are not user preferences.
        let mut prefs = self.service.ui_preferences().clone();
        edit(&mut prefs);
        if self.service.set_ui_preferences(prefs) {
            true
        } else {
            self.last_error = self.service.take_storage_error();
            false
        }
    }

    /// Updates the global HTTP + BitTorrent download rate limit (`bytes/sec`, `0` = unlimited).
    pub fn set_global_rate_limit(&mut self, limit: RateLimit) {
        if self.edit_ui_preferences(|prefs| prefs.download_limit_bps = limit.as_option()) {
            self.apply_effective_limits();
        }
    }

    /// Updates the global BitTorrent upload rate limit (`bytes/sec`, `0` = unlimited).
    pub fn set_global_upload_limit(&mut self, limit: RateLimit) {
        if self.edit_ui_preferences(|prefs| prefs.upload_limit_bps = limit.as_option()) {
            self.apply_effective_limits();
        }
    }

    /// Toggles between [`ThemeMode::Dark`] and [`ThemeMode::Light`].
    pub fn toggle_theme(&mut self) {
        let (theme, name) = match self.theme {
            ThemeMode::Dark => (ThemeMode::Light, "light"),
            ThemeMode::Light => (ThemeMode::Dark, "dark"),
        };
        if self.edit_ui_preferences(|prefs| prefs.theme = name.to_owned()) {
            self.theme = theme;
        }
    }

    /// Appends one aggregate download speed sample (`bytes/sec`) to the 40-sample ring buffer.
    pub fn record_speed_sample(&mut self, speed_bps: u64) {
        if self.speed_history.len() >= MAX_SPEED_SAMPLES {
            self.speed_history.pop_front();
        }
        self.speed_history.push_back(speed_bps);
    }

    /// Enforces an active VPN Kill-Switch against `interfaces`.
    fn event_loop_control_flow(&self) -> ControlFlow {
        if self.has_active_transfers() || self.drop_needs_poll() {
            ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200))
        } else if let Some(deadline) = self.next_schedule_check {
            ControlFlow::WaitUntil(deadline)
        } else {
            ControlFlow::Wait
        }
    }

    /// Drains worker events and checks enabled schedules even when the queue is idle.
    pub fn tick_background(&mut self) -> bool {
        let mut changed = self.drain_transfer_events() | self.drain_drop_events();
        if self
            .next_schedule_check
            .is_some_and(|due| Instant::now() >= due)
        {
            let previous = self.active_schedule_action;
            self.refresh_schedule();
            changed |= previous != self.active_schedule_action;
        }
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
                let interfaces = (self.interface_probe)();
                self.enforce_kill_switch_with_interfaces(&interfaces);
                changed = true;
            }
        }
        changed
    }

    /// Keep polling through cancellation so a final worker event can release the queue.
    pub fn has_active_transfers(&self) -> bool {
        !self.active_cancels.is_empty()
            || !self.torrent_workers.is_empty()
            || !self.cancelling_http.is_empty()
    }

    /// Cancels workers and persists all application state before shutdown.
    pub fn shutdown(&mut self) {
        self.shutting_down = true;
        self.artwork_picker = None;
        self.cancel_pending_torrent();
        self.pending_manual_starts.clear();
        for id in self.active_cancels.keys().copied().collect::<Vec<_>>() {
            self.cancel_task(id);
        }
        // Drain bounded queues while workers finish so terminal sends cannot deadlock shutdown.
        let deadline = Instant::now() + Duration::from_secs(2);
        while (self.has_active_transfers() || self.pending_drop.is_some())
            && Instant::now() < deadline
        {
            self.drain_transfer_events();
            self.drain_drop_events();
            if self.has_active_transfers() || self.pending_drop.is_some() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if self.has_active_transfers() {
            self.last_error = Some(String::from("Timed out waiting for transfer shutdown."));
            for worker in self.torrent_workers.values() {
                worker.task.abort();
            }
        }
        if let Some(adapter) = self.torrent_adapter.get() {
            adapter.cancel_session();
        }
        self.drain_transfer_events();
        self.drain_drop_events();
        self.service.persist_all();
    }

    /// Builds the complete immutable [`DesktopSnapshot`] sent to the frontend.
    pub fn snapshot(&self) -> DesktopSnapshot {
        let metrics = self.live_metrics();
        let downloads = self
            .visible_downloads()
            .map(|dl| DesktopDownloadCardDto {
                card: self.build_card_dto(dl),
                is_seeding: self.is_seeding(dl),
            })
            .collect();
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

        let (rate_limit_bps, upload_limit_bps) =
            effective_limits(self.service.ui_preferences(), self.active_schedule_action);
        DesktopSnapshot {
            theme: match self.theme {
                ThemeMode::Dark => String::from("dark"),
                ThemeMode::Light => String::from("light"),
            },
            active_section: self.active_section.clone(),
            search_query: self.search_query.clone(),
            save_dir: self.save_dir.clone(),
            auto_fetch_artwork: self.auto_fetch_artwork,
            counts: metrics.counts,
            total_download_bps: metrics.total_download_bps,
            total_upload_bps: metrics.total_upload_bps,
            total_peers: metrics.total_peers,
            month_downloaded_bytes: metrics.month_downloaded_bytes,
            quota_warning: metrics.quota_warning,
            speed_history: metrics.speed_history,
            selected_id: self.selected_id.map(DownloadId::as_u64),
            last_error: self.last_error.clone(),
            status_message: self.status_message.clone(),
            revealed_source_url: self.revealed_source_url.clone(),
            downloads,
            pending_torrent: self.pending_torrent.clone(),
            drop_import_pending: self.pending_drop.is_some(),
            drop_request_id: self.last_drop_request_id.clone(),
            artwork_revisions: self
                .artwork_revisions
                .iter()
                .map(|(k, v)| (k.as_u64(), *v))
                .collect(),
            tmdb_configured: self.service.tmdb_token().is_some(),
            artwork_picker: self.artwork_picker.as_ref().map(|p| p.state.clone()),
            rate_limit_bps,
            upload_limit_bps,
            max_concurrent: self.service.queue_policy().max_concurrent(),
            monthly_limit_bytes: qpolicy.monthly_limit_bytes,
            auto_pause_on_limit: qpolicy.auto_pause_on_limit,
            seeding_policy: match self.service.seeding_policy() {
                SeedingPolicy::SeedUntilStopped => String::from("seed_until_stopped"),
                SeedingPolicy::StopOnCompletion => String::from("stop_on_completion"),
            },
            schedules,
            network_policy: make_network_policy_dto(policy),
            connection_config: {
                let cc = self.service.connection_config();
                ConnectionConfigDto {
                    http_connections: cc.http_connections,
                    listen_port: cc.listen_port,
                    enable_upnp: cc.enable_upnp,
                    enable_utp: cc.enable_utp,
                    peer_limit: cc.peer_limit,
                    allow_upload_and_seeding: cc.allow_upload_and_seeding,
                    active_listen_port: self
                        .torrent_adapter
                        .get()
                        .and_then(TorrentAdapter::listen_port),
                }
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

    fn is_seeding(&self, dl: &Download) -> bool {
        dl.kind() == DownloadKind::Torrent
            && dl.status() == DownloadStatus::Completed
            && self.active_cancels.contains_key(&dl.id())
            && self
                .torrent_workers
                .get(&dl.id())
                .is_some_and(|w| !w.task.is_finished())
            && self.service.seeding_policy() == SeedingPolicy::SeedUntilStopped
            && self
                .torrent_adapter
                .get()
                .is_some_and(|a| !a.is_upload_disabled())
    }

    fn stop_seeders(&mut self) {
        let ids: Vec<_> = self
            .service
            .list_downloads()
            .iter()
            .filter(|dl| {
                dl.status() == DownloadStatus::Completed
                    && self.active_cancels.contains_key(&dl.id())
            })
            .map(Download::id)
            .collect();
        for id in ids {
            self.cancel_task(id);
        }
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
        let download = self
            .service
            .list_downloads()
            .iter()
            .find(|dl| dl.id() == id);
        if download.is_some_and(|dl| self.is_seeding(dl)) {
            self.cancel_task(id);
            return;
        }
        let was_active = download.is_some_and(Download::is_active);
        // A rejected stop (including a verification in progress) must leave the worker running.
        if let Err(err) = self.service.stop_download(id) {
            self.last_error = Some(err.to_string());
            return;
        }
        self.last_error = None;
        self.cancel_task(id);
        // A late pause acknowledgement is ignored for stopped or removed downloads.
        if was_active {
            self.start_next_queued();
        }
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
        if self.cancelling_http.contains(&id) {
            if delete_files {
                // A final checkpoint or promotion can race the cancel signal.
                self.pending_http_deletes.insert(id);
                let download = self.service.list_downloads().iter().find(|d| d.id() == id);
                let was_active = download.is_some_and(Download::is_active);
                if was_active || download.is_some_and(|d| d.status() == DownloadStatus::Queued) {
                    if let Err(err) = self.service.pause_download(id) {
                        self.last_error = Some(err.to_string());
                    } else if was_active {
                        self.start_next_queued();
                    }
                }
                return;
            }
            self.pending_http_deletes.remove(&id);
        }
        if let Some(worker) = self.torrent_workers.get_mut(&id) {
            if worker.action == TorrentAction::Transfer {
                worker.action = TorrentAction::RemoveAfterPause { delete_files };
                if self.service.list_downloads().iter().any(|d| {
                    d.id() == id && (d.is_active() || d.status() == DownloadStatus::Queued)
                }) && let Err(err) = self.service.pause_download(id)
                {
                    self.last_error = Some(err.to_string());
                }
            }
            return;
        }
        if let Some(adapter) = self
            .torrent_adapter
            .get()
            .filter(|a| a.has_handle(id))
            .cloned()
        {
            let Some(runtime) = &self.runtime else {
                self.last_error = Some(String::from(
                    "Background runtime unavailable for torrent removal.",
                ));
                return;
            };
            let task = runtime.spawn(async move { adapter.remove(id, delete_files).await });
            self.torrent_workers.insert(
                id,
                TorrentWorker {
                    task,
                    action: TorrentAction::Removing,
                },
            );
            return;
        }
        self.finish_removal(id, delete_files);
    }

    fn clear_task_runtime_state(&mut self, id: DownloadId) {
        self.resume_meta.remove(&id);
        self.torrent_files.remove(&id);
        self.torrent_telemetry.remove(&id);
        self.torrent_file_progress.remove(&id);
        self.changed_file_progress.remove(&id);
        if self
            .artwork_picker
            .as_ref()
            .is_some_and(|p| *p.request == id)
        {
            self.artwork_picker = None;
        }
        if let Ok(mut guard) = self.artwork_shared.lock() {
            guard.titles.remove(&id);
        }
    }

    fn finish_removal(&mut self, id: DownloadId, delete_files: bool) {
        let mode = if delete_files {
            RemoveMode::DeleteFiles
        } else {
            RemoveMode::KeepFiles
        };
        let remove_res = self
            .service
            .remove_download_in_dir(id, mode, Path::new(&self.save_dir));
        match remove_res {
            Ok(removed) => {
                if removed.kind() == DownloadKind::Torrent
                    && let Some(src) = removed.source_url().map(Path::new)
                {
                    let still_referenced = self
                        .service
                        .list_downloads()
                        .iter()
                        .any(|dl| dl.source_url().map(Path::new) == Some(src));
                    drops::remove_managed_import_if_unused(
                        &self.os_paths.data_dir,
                        src,
                        still_referenced,
                    );
                }
                self.clear_task_runtime_state(id);
                if self.selected_id == Some(id) {
                    let next = self.service.list_downloads().first().map(Download::id);
                    self.select_download(next);
                }
                if removed.is_active() {
                    self.start_next_queued();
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
        let selected_done: Option<u64> = self
            .torrent_file_progress
            .get(&id)
            .filter(|progress| !progress.is_empty())
            .map(|progress| {
                entries
                    .iter()
                    .filter(|e| e.selected)
                    .map(|e| {
                        progress
                            .get(e.index)
                            .copied()
                            .unwrap_or(0)
                            .min(e.length_bytes)
                    })
                    .fold(0u64, u64::saturating_add)
            });
        self.service.save_torrent_selection(id, &selected_indices);
        let reopened = self.service.update_download_selection_progress(
            id,
            selected_done,
            summary.selected_bytes,
        );

        if reopened && !selected_indices.is_empty() {
            self.cancel_task(id);
            // `spawn_torrent_worker` applies `only_files` sequentially before calling `resume`,
            // avoiding a race where `unpause` runs before `update_only_files`.
            self.start_task(id);
        } else if let (Some(adapter), Some(runtime)) =
            (self.torrent_adapter.get().cloned(), &self.runtime)
            && adapter.is_managed(id)
        {
            runtime.spawn(async move {
                let _ = adapter.update_selected_files(id, &selected_indices).await;
            });
        }
    }

    fn start_next_queued(&mut self) {
        if self.shutting_down || self.quota_blocks_start() {
            return;
        }
        // Report invalid saved paths once. The queue also excludes them if saving the pause fails.
        let invalid: Vec<_> = self
            .service
            .list_downloads()
            .iter()
            .filter(|dl| dl.status() == DownloadStatus::Queued && dl.has_invalid_saved_partial())
            .map(Download::id)
            .collect();
        if !invalid.is_empty() {
            let mut first_error = None;
            for id in invalid {
                if let Err(err) = self.service.pause_download(id) {
                    first_error.get_or_insert(err);
                }
            }
            self.last_error = Some(first_error.map_or_else(
                || String::from("Invalid saved HTTP partial path."),
                |err| err.to_string(),
            ));
        }
        // Check the current window before assigning a slot to a torrent.
        // A restored cap may already be in the channel without a change event.
        if self
            .service
            .list_downloads()
            .iter()
            .any(|dl| dl.kind() == DownloadKind::Torrent && dl.status() == DownloadStatus::Queued)
        {
            if !self.schedule_allows_start() {
                return;
            }
            self.apply_effective_limits();
        }
        // A cancelling worker keeps its place in priority order until it exits.
        // A live torrent (including a seeder) can defer settings indefinitely,
        // so in that case let HTTP transfers use the available slots.
        let waiting_for_live_torrent = self.torrent_adapter_stale
            && self
                .torrent_workers
                .keys()
                .any(|id| self.active_cancels.contains_key(id));
        let ids =
            self.service
                .queue_policy()
                .next_ready_to_start(self.service.list_downloads(), |d| {
                    !self.pending_http_deletes.contains(&d.id())
                        && (d.kind() != DownloadKind::Torrent
                            || (!waiting_for_live_torrent && !self.removing_torrent(d.id())))
                });
        for id in ids {
            self.start_task(id);
        }
    }

    fn quota_blocks_start(&self) -> bool {
        self.service.quota_policy().auto_pause_on_limit
            && matches!(self.service.quota_status(), QuotaStatus::Exceeded { .. })
    }

    fn sample_torrent_payload(&mut self) -> bool {
        let Some(adapter) = self.torrent_adapter.get() else {
            return false;
        };
        self.account_torrent_payload(adapter.session_payload_bytes())
    }

    // A dropped UI update must never drop traffic. Both counters are monotonic
    // for the whole session, including the time spent seeding after completion.
    fn account_torrent_payload(&mut self, totals: (u64, u64)) -> bool {
        let down = totals.0.saturating_sub(self.torrent_bytes.0);
        let up = totals.1.saturating_sub(self.torrent_bytes.1);
        if down == 0 && up == 0 {
            return false;
        }
        self.torrent_bytes = totals;
        self.service.record_torrent_payload(down, up);
        true
    }

    fn maybe_reset_stale_torrent_adapter(&mut self) {
        if self.torrent_adapter_stale && self.torrent_workers.is_empty() {
            if let Some(adapter) = self.torrent_adapter.get() {
                adapter.cancel_session();
            }
            if self.sample_torrent_payload() {
                self.service.persist_quota();
            }
            self.torrent_bytes = (0, 0);
            self.torrent_adapter = Arc::new(OnceCell::new());
            self.torrent_adapter_stale = false;
        }
    }

    fn request_cancel(&mut self, id: DownloadId) -> bool {
        self.pending_manual_starts.remove(&id);
        self.torrent_telemetry.remove(&id);
        if let Some(cancel_tx) = self.active_cancels.remove(&id) {
            // Even a closed receiver can have a terminal event waiting in the queue.
            if !self.torrent_workers.contains_key(&id) {
                self.cancelling_http.insert(id);
            }
            let _ = cancel_tx.send(true);
            return true;
        }
        false
    }

    fn cancel_task(&mut self, id: DownloadId) {
        if self.request_cancel(id) {
            self.apply_effective_limits();
        }
    }

    fn policies_allow_start(&mut self) -> bool {
        if self.shutting_down || !self.schedule_allows_start() {
            return false;
        }
        self.sample_torrent_payload();
        if self.quota_blocks_start() {
            self.last_error = Some(String::from(
                "Monthly quota reached. Reset usage or change the limit before starting.",
            ));
            return false;
        }
        if self.service.network_policy().kill_switch_enabled
            && let KillSwitchDecision::Block { reason } =
                self.service.evaluate_kill_switch(&(self.interface_probe)())
        {
            self.last_error = Some(reason);
            return false;
        }
        true
    }

    fn removing_torrent(&self, id: DownloadId) -> bool {
        self.torrent_workers
            .get(&id)
            .is_some_and(|w| w.action != TorrentAction::Transfer)
    }

    fn start_task(&mut self, id: DownloadId) {
        if self.pending_http_deletes.contains(&id) || !self.policies_allow_start() {
            return;
        }
        let download = self.service.list_downloads().iter().find(|d| d.id() == id);
        let queued = download.is_some_and(|d| d.status() == DownloadStatus::Queued);
        if self.cancelling_http.contains(&id) {
            if !queued && download.is_some() {
                self.pending_manual_starts.insert(id);
            }
            return;
        }
        if download.is_some_and(|d| d.kind() == DownloadKind::Torrent) {
            self.maybe_reset_stale_torrent_adapter();
            if self.removing_torrent(id) {
                self.last_error = Some(String::from("Torrent removal in progress."));
                return;
            }
            if let Some(error) = self.torrent_start_rate_error() {
                self.pending_manual_starts.remove(&id);
                self.last_error = Some(error.to_owned());
                self.apply_effective_limits();
                return;
            }
            if self.torrent_adapter_stale || self.torrent_workers.contains_key(&id) {
                if !queued && !self.active_cancels.contains_key(&id) {
                    self.pending_manual_starts.insert(id);
                }
                if self.torrent_adapter_stale {
                    self.status_message = Some(String::from(
                        "Waiting for active torrents to pause before applying saved settings.",
                    ));
                }
                return;
            }
        }
        if self
            .service
            .list_downloads()
            .iter()
            .filter(|dl| dl.is_active())
            .count()
            >= self.service.queue_policy().max_concurrent()
        {
            self.status_message = Some(String::from("Maximum concurrent downloads reached."));
            return;
        }
        let save_dir = PathBuf::from(self.save_dir.trim());
        if let Err(err) = self.service.start_download_in_dir(id, &save_dir) {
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

        let http_output = dl.http_output().map(Path::to_path_buf);
        let events_tx = self.event_tx.clone();

        match kind {
            DownloadKind::Http => {
                let Some(part_path) = http_output else {
                    self.last_error = Some(String::from("Missing HTTP output path."));
                    return;
                };
                self.spawn_http_worker(id, source, name, part_path, events_tx, &runtime_handle);
            }
            DownloadKind::Torrent => {
                let cancel_rx = self.register_worker(id);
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

    fn http_downloader(service: &AppService<S>) -> Result<HttpDownloader, String> {
        HttpDownloader::with_proxy_and_config(
            service.network_policy().proxy_url.as_deref(),
            HttpConfig {
                connections: service.connection_config().http_connections,
                ..HttpConfig::default()
            },
        )
    }

    // Claim bandwidth only after setup succeeds. A failed HTTP client must never
    // displace a running torrent whose budget is already at the minimum.
    fn register_worker(&mut self, id: DownloadId) -> watch::Receiver<bool> {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.active_cancels.insert(id, cancel_tx);
        self.apply_effective_limits();
        cancel_rx
    }

    fn spawn_http_worker(
        &mut self,
        id: DownloadId,
        source: String,
        name: String,
        part_path: PathBuf,
        events_tx: mpsc::Sender<TransferEvent>,
        runtime: &tokio::runtime::Handle,
    ) {
        let downloader = match &self.downloader {
            Some(dl) => dl.clone(),
            None => match Self::http_downloader(&self.service) {
                Ok(dl) => dl,
                Err(err) => {
                    self.last_error = Some(match self.service.pause_download(id) {
                        Ok(()) => err,
                        Err(pause_err) => format!("{err}. Failed to pause download: {pause_err}"),
                    });
                    return;
                }
            },
        };
        let resume_meta = match self.resume_meta.remove(&id) {
            Some(meta) => meta,
            None => match self.service.load_resume_meta(id) {
                Ok(meta) => meta.unwrap_or_default(),
                Err(err) => {
                    self.last_error = Some(err);
                    HttpResumeMeta::default()
                }
            },
        };
        let Some(save_dir) = part_path.parent().map(Path::to_path_buf) else {
            self.last_error = Some(String::from("Missing HTTP output directory."));
            return;
        };
        let cancel_rx = self.register_worker(id);
        let rate_rx = self.rate_limit_tx.subscribe();
        runtime.spawn(async move {
            let _ = downloader
                .download_to_part(
                    id,
                    &source,
                    &save_dir,
                    Some(&part_path),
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
    fn handle_transfer_event(
        &mut self,
        event: TransferEvent,
        draining_error: &mut Option<String>,
        rebalance: &mut bool,
    ) -> bool {
        let (id, terminal) = match &event {
            TransferEvent::Progress(prog) => (prog.id, false),
            TransferEvent::Paused { id, .. }
            | TransferEvent::Completed { id, .. }
            | TransferEvent::Failed { id, .. } => (*id, true),
        };
        let draining_http = self.cancelling_http.contains(&id);
        let accepted = self.service.apply_worker_event(&event, draining_http);
        if terminal && draining_http {
            self.cancelling_http.remove(&id);
            // Accounting can succeed without a row transition. Keep the old
            // worker's failure visible even if the restart hits a policy limit.
            if !accepted
                && let TransferEvent::Failed { error, .. } = &event
                && self.service.list_downloads().iter().any(|dl| {
                    dl.id() == id
                        && matches!(dl.status(), DownloadStatus::Paused | DownloadStatus::Queued)
                })
            {
                *draining_error = Some(error.clone());
            }
        }
        if accepted {
            *rebalance |= terminal;
            self.apply_accepted_transfer_event(event);
        }
        if terminal && draining_http && self.pending_http_deletes.remove(&id) {
            // Record a promotion or pause checkpoint before cleanup in case deletion fails.
            self.finish_removal(id, true);
        }
        // Even a stopped or removed download can still report in-flight bytes.
        accepted || draining_http
    }

    fn apply_accepted_transfer_event(&mut self, event: TransferEvent) {
        match event {
            TransferEvent::Progress(_) => {}
            TransferEvent::Completed { id, .. } => {
                if !self.torrent_workers.contains_key(&id) {
                    self.pending_manual_starts.remove(&id);
                    self.active_cancels.remove(&id);
                    self.torrent_telemetry.remove(&id);
                }
                self.resume_meta.remove(&id);
            }
            TransferEvent::Paused {
                id, resume_meta, ..
            } => {
                self.active_cancels.remove(&id);
                if !self.torrent_workers.contains_key(&id) {
                    self.service.save_resume_meta(id, &resume_meta);
                    self.resume_meta.insert(id, resume_meta);
                }
            }
            TransferEvent::Failed { id, error, .. } => {
                self.active_cancels.remove(&id);
                self.last_error = Some(error);
            }
        }
    }

    fn resume_ready_manual_starts(&mut self) {
        if self.pending_manual_starts.is_empty() {
            return;
        }
        let ready: Vec<_> = self
            .pending_manual_starts
            .iter()
            .copied()
            .filter(|id| {
                !self.cancelling_http.contains(id) && !self.torrent_workers.contains_key(id)
            })
            .collect();
        for id in ready {
            self.pending_manual_starts.remove(&id);
            self.start_task(id);
        }
    }

    fn drain_transfer_events(&mut self) -> bool {
        self.changed_file_progress.clear();
        // A worker finishing during this drain is reaped on the next tick. This
        // keeps events from its last run out of any subsequent run of the same ID.
        let finished: Vec<_> = self
            .torrent_workers
            .iter()
            .filter(|(_, worker)| worker.task.is_finished())
            .map(|(&id, _)| id)
            .collect();
        let previous_error = self.last_error.take();
        let mut draining_error = None;
        let mut rebalance = !finished.is_empty();
        let mut saw_event = self.sample_torrent_payload()
            | self.drain_torrent_telemetry()
            | self.drain_resolved_torrent_metadata();
        while let Ok(event) = self.event_rx.try_recv() {
            saw_event |= self.handle_transfer_event(event, &mut draining_error, &mut rebalance);
        }
        if !finished.is_empty() {
            for id in finished {
                self.finish_torrent_worker(id);
            }
            self.service.persist_quota();
            self.maybe_reset_stale_torrent_adapter();
            saw_event = true;
        }
        if saw_event && !self.shutting_down {
            if rebalance {
                self.apply_effective_limits();
            }
            self.enforce_quota_policy();
            self.resume_ready_manual_starts();
            if self.last_persist_at.elapsed() >= Duration::from_secs(2) {
                self.service.persist_all();
                self.last_persist_at = Instant::now();
            }
            self.start_next_queued();
        }
        if let Some(err) = self.service.take_storage_error() {
            self.last_error = Some(err);
            saw_event = true;
        }
        // Quota enforcement or a pending restart can also report an error in this tick.
        if let Some(error) = draining_error {
            self.last_error = Some(match self.last_error.take() {
                Some(other) if other != error => format!("{error}\n{other}"),
                _ => error,
            });
        }
        self.last_error = self.last_error.take().or(previous_error);
        saw_event
    }

    fn install_desktop_entry(&mut self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("biotorrent"));
        let apps_dir = AppPaths::linux_applications_dir();
        match install_linux_desktop_entry(&apps_dir, &exe) {
            Ok(path) => {
                register_linux_mime_defaults(LINUX_DESKTOP_FILE);
                self.status_message = Some(format!(
                    "Installed {} and registered .torrent/magnet handlers.",
                    path.display()
                ));
            }
            Err(err) => self.last_error = Some(err),
        }
    }

    fn install_browser_extension_hosts(&mut self) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("biotorrent"));
        let base_dir = match browser::hosts::default_browser_hosts_base_dir() {
            Ok(dir) => dir,
            Err(err) => {
                self.last_error = Some(err);
                return;
            }
        };
        match browser::hosts::install_browser_hosts(
            &exe,
            &base_dir,
            browser::hosts::DEFAULT_FIREFOX_EXTENSION_ID,
            &[],
        ) {
            Ok(entries) => {
                self.status_message = Some(format!(
                    "Registered {} browsers (Chrome, Brave, Edge, Chromium, Firefox).",
                    entries.len()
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
        let rev = self.artwork_revisions.get(&id).copied().unwrap_or(0);
        let telemetry = if dl.is_active() || self.is_seeding(dl) {
            self.torrent_telemetry.get(&id).copied().unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        build_download_card_dto(
            dl,
            self.torrent_files.get(&id).map(Vec::as_slice),
            telemetry,
            self.torrent_file_progress.get(&id).map(Vec::as_slice),
            format!("artwork/{}?v={rev}", id.as_u64()),
        )
    }
}

/// Computes continuous real-time byte progress between BitTorrent piece verification steps.
///
/// While checking existing pieces, returns exact verified bytes. While downloading live, adds
/// session `fetched_bytes` to the initial verified baseline so counters advance smoothly by KB/MB
/// instead of jumping in 2 MiB piece increments, clamped below `bytes_total` until `finished`.
#[cfg(test)]
mod schedule_tests;

#[cfg(test)]
mod tests;
