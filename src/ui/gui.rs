//! Native `wry` + `tao` WebView desktop shell for BioTorrent.
//!
//! Renders the embedded HTML/CSS/JS Ember Glassmorphism frontend over a custom `biotorrent://`
//! protocol with zero open TCP ports and zero bundled Chromium. While idle the event loop
//! sleeps until the next schedule check, or indefinitely when no rules are enabled.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jiff::{ZonedDateTime, civil::Weekday as ClockWeekday};
use serde::{Deserialize, Serialize};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::WindowBuilder;
use tokio::sync::{OnceCell, mpsc, watch};
use wry::http::{Response, StatusCode, header};
use wry::{WebContext, WebViewBuilder};

use crate::adapters::artwork::{ArtworkCandidate, ArtworkResolver, fallback_svg};
use crate::adapters::browser::{self, NativeRequest, NativeResponse, PROTOCOL_VERSION};
use crate::adapters::handoff::{DesktopOwner, HandoffCommand, HandoffRequest};
use crate::adapters::http::{HttpConfig, HttpDownloader};
use crate::adapters::os::{
    AppPaths, LINUX_DESKTOP_FILE, LaunchIntent, install_linux_desktop_entry,
    list_network_interfaces, open_folder_in_file_manager, register_linux_mime_defaults,
    set_linux_autostart,
};
use crate::adapters::torrent::{
    MIN_TORRENT_RATE_BPS, TorrentAdapter, inspect_torrent_bytes, torrent_rate_too_low,
};
use crate::application::{AppService, DownloadStore, RemoveMode, UiPreferences};
use crate::domain::media_title::{MediaCategory, parse_media_title};
use crate::domain::network::{
    ConnectionConfig, KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy,
};
use crate::domain::quota::{QuotaStatus, RateLimit};
use crate::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy, Weekday,
};
use crate::domain::{
    Download, DownloadId, DownloadKind, DownloadStatus, HttpResumeMeta, Priority, TorrentFileEntry,
    TransferEvent, TransferProgress, format_bytes, summarize_torrent_files,
};
use crate::ui::bridge::{
    DownloadCardDto, NetworkPolicyDto, PendingTorrentDto, SectionCountsDto, TorrentFileDto,
    build_download_card_dto, compute_counts, make_network_policy_dto, normalize_section,
    section_matches,
};
use crate::ui::reveal_source_url;
pub use crate::ui::theme::ThemeMode;

mod drops;
mod live_updates;
use drops::{DropImport, DropReason};
use live_updates::{ProgressDelivery, push_state};

const MAX_SPEED_SAMPLES: usize = 40;
const SCHEDULE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
const SCHEDULE_PAUSE_MESSAGE: &str = "Transfers paused by active schedule.";
const INDEX_HTML: &[u8] = include_bytes!("../../assets/ui/index.html");
const STYLES_CSS: &[u8] = include_bytes!("../../assets/ui/styles.css");
const APP_JS: &[u8] = include_bytes!("../../assets/ui/app.js");
const HERO_JPG: &[u8] = include_bytes!("../../assets/ui/hero.jpg");

type TorrentTelemetry = (DownloadId, usize, u64, Vec<u64>);
type ResolvedTorrentMeta = (DownloadId, String, Vec<TorrentFileEntry>);

#[derive(Clone, Copy)]
struct TorrentControls {
    down: Option<u64>,
    up: Option<u64>,
    seeding: SeedingPolicy,
}

// A cancellation request does not release a session. Keep the worker until it
// has acknowledged the request, including during asynchronous magnet lookup.
struct TorrentWorker {
    task: tokio::task::JoinHandle<Result<(), String>>,
    action: TorrentAction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TorrentAction {
    Transfer,
    RemoveAfterPause { delete_files: bool },
    Removing,
}

#[derive(Debug)]
enum UserEvent {
    Ipc(String),
    Handoff(HandoffRequest),
    DropReady,
    BrowseResult(PathBuf),
    ArtworkReady(DownloadId),
    ArtworkCandidatesReady(ArtworkSearchResult),
    LocalArtworkPicked {
        request: Arc<DownloadId>,
        path: PathBuf,
    },
}

#[derive(Debug)]
struct ArtworkSearchResult {
    request: Arc<DownloadId>,
    candidates: Vec<ArtworkCandidate>,
}

struct ArtworkPicker {
    // An event can already be queued when its worker is aborted. A fresh allocation
    // distinguishes even identical searches for the same download.
    request: Arc<DownloadId>,
    search: Option<tokio::task::JoinHandle<()>>,
    state: ArtworkPickerStateDto,
}

impl ArtworkPicker {
    fn new(id: DownloadId, query: String, category: String) -> Self {
        Self {
            request: Arc::new(id),
            search: None,
            state: ArtworkPickerStateDto {
                download_id: id.as_u64(),
                query,
                category,
                loading: true,
                candidates: Vec::new(),
            },
        }
    }
}

impl Drop for ArtworkPicker {
    fn drop(&mut self) {
        if let Some(search) = &self.search {
            search.abort();
        }
    }
}

/// Interactive cover art picker modal state sent to the WebView frontend.
#[derive(Debug, Clone, Serialize)]
pub struct ArtworkPickerStateDto {
    pub download_id: u64,
    pub query: String,
    pub category: String,
    pub loading: bool,
    pub candidates: Vec<ArtworkCandidate>,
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

/// Serializable view of speed, connectivity, and quota-safety settings.
#[derive(Debug, Clone, Serialize)]
pub struct ConnectionConfigDto {
    pub http_connections: u8,
    pub listen_port: u16,
    pub enable_upnp: bool,
    pub enable_utp: bool,
    pub peer_limit: usize,
    pub allow_upload_and_seeding: bool,
    pub active_listen_port: Option<u16>,
}

/// Download card data with the desktop's live torrent-seeding state.
///
/// The shared card fields stay unchanged while the desktop UI can distinguish an active seeder
/// from a completed torrent whose worker has already stopped.
#[derive(Debug, Clone, Serialize)]
pub struct DesktopDownloadCardDto {
    #[serde(flatten)]
    pub card: DownloadCardDto,
    pub is_seeding: bool,
}

impl std::ops::Deref for DesktopDownloadCardDto {
    type Target = DownloadCardDto;

    fn deref(&self) -> &Self::Target {
        &self.card
    }
}

/// Returns the writable per-user directory used for WebView2 / WebKit2GTK profile data.
///
/// Keeping WebView user data inside `AppPaths::data_dir` prevents Windows WebView2 from failing
/// to initialize when `biotorrent.exe` is installed under read-only `Program Files`.
pub fn webview_data_dir(paths: &AppPaths) -> PathBuf {
    paths.data_dir.join("webview")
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
    /// One-shot raw source URL/magnet revealed by an explicit `copy_source` command.
    /// Always `null` in routine snapshots.
    pub revealed_source_url: Option<String>,
    pub downloads: Vec<DesktopDownloadCardDto>,
    pub pending_torrent: Option<PendingTorrentDto>,
    /// True while a dropped torrent owns background work or an unconfirmed preview.
    pub drop_import_pending: bool,
    /// Latest supplied drop request identifier, including rejected inputs.
    pub drop_request_id: Option<String>,
    pub artwork_revisions: HashMap<u64, u64>,
    pub tmdb_configured: bool,
    pub artwork_picker: Option<ArtworkPickerStateDto>,
    pub rate_limit_bps: Option<u64>,
    pub upload_limit_bps: Option<u64>,
    pub max_concurrent: usize,
    pub monthly_limit_bytes: Option<u64>,
    pub auto_pause_on_limit: bool,
    pub seeding_policy: String,
    pub schedules: Vec<ScheduleViewDto>,
    pub network_policy: NetworkPolicyDto,
    pub connection_config: ConnectionConfigDto,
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
    DropInput {
        input: String,
        #[serde(default)]
        request_id: Option<String>,
    },
    DropTorrent {
        name: String,
        #[serde(deserialize_with = "drops::deserialize_drop_bytes")]
        bytes: Vec<u8>,
        #[serde(default)]
        request_id: Option<String>,
    },
    DropError {
        reason: DropReason,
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
    SetRateLimit {
        bytes_per_sec: Option<u64>,
    },
    SetUploadLimit {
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
        // Omitted or null preserves the saved proxy. An empty string explicitly clears it.
        proxy_url: Option<String>,
        disable_dht_on_proxy: bool,
    },
    SaveConnectionConfig {
        http_connections: u8,
        listen_port: u16,
        enable_upnp: bool,
        enable_utp: bool,
        peer_limit: usize,
        allow_upload_and_seeding: bool,
    },
    RefreshInterfaces,
    InstallDesktopEntry,
    SetAutostart {
        enabled: bool,
    },
    RefreshArtwork {
        id: u64,
    },
    SaveTmdbToken {
        token: String,
    },
    SearchArtwork {
        id: u64,
        query: String,
        category: String,
    },
    ApplyArtworkUrl {
        id: u64,
        image_url: String,
    },
    PickLocalArtwork {
        id: u64,
    },
    CloseArtworkPicker,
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
        let show_rejection = matches!(&request.command, HandoffCommand::Open(_));
        let response = self.handle_handoff(request.command);
        let activate = !self.shutting_down && (response.ok || show_rejection);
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
            return NativeResponse {
                ok: false,
                id: None,
                message: "Desktop is shutting down.".into(),
            };
        }
        let from_browser = matches!(&command, HandoffCommand::Browser(_));
        let request = match command {
            HandoffCommand::Focus => {
                return NativeResponse {
                    ok: true,
                    id: None,
                    message: "Desktop activated.".into(),
                };
            }
            HandoffCommand::Open(LaunchIntent::OpenTorrentFile(path)) => {
                self.open_torrent_preview(&path);
                return NativeResponse {
                    ok: self.last_error.is_none(),
                    id: None,
                    message: self
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "Torrent preview opened.".into()),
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

    /// Enforces configured schedule rules for the given `(weekday, time)`.
    ///
    /// Applies runtime speed caps without overwriting the user's persisted [`UiPreferences`] so
    /// leaving a `Limited` window restores the user's own limits automatically.
    pub fn enforce_schedule_at(&mut self, weekday: Weekday, time: LocalTime) {
        self.active_schedule_action = self.service.evaluate_schedule(weekday, time);
        if self.active_schedule_action == ScheduleAction::Pause {
            if self.has_active_transfers() {
                self.pause_all_active();
                self.status_message = Some(SCHEDULE_PAUSE_MESSAGE.to_owned());
            }
        } else if self.status_message.as_deref() == Some(SCHEDULE_PAUSE_MESSAGE) {
            self.status_message = None;
        }
        self.apply_effective_limits();
    }

    fn active_download_counts(&self) -> (u64, bool) {
        let mut http_tasks = 0_u64;
        let mut torrent_active = false;
        for dl in self.service.list_downloads() {
            // A seeder still has a cancel handle, and a cancellation can precede
            // the domain transition. Count only downloads with both signals.
            if !dl.is_active() || !self.active_cancels.contains_key(&dl.id()) {
                continue;
            }
            match dl.kind() {
                DownloadKind::Http => http_tasks += 1,
                DownloadKind::Torrent => torrent_active = true,
            }
        }
        (http_tasks, torrent_active)
    }

    fn torrent_start_rate_error(&self) -> Option<&'static str> {
        let (down, up) =
            effective_limits(self.service.ui_preferences(), self.active_schedule_action);
        let uploads = self.service.connection_config().allow_upload_and_seeding;
        let http_tasks = down.map_or(0, |_| self.active_download_counts().0);
        torrent_rate_error(down, up, uploads, http_tasks)
    }

    fn apply_effective_limits(&mut self) {
        let (global_down, up) =
            effective_limits(self.service.ui_preferences(), self.active_schedule_action);
        let (http_tasks, torrent_active) =
            global_down.map_or((0, false), |_| self.active_download_counts());
        // Pending connection settings apply only to the next torrent session.
        let saved_uploads = self.service.connection_config().allow_upload_and_seeding;
        let live_uploads = self
            .torrent_adapter
            .get()
            .map_or(saved_uploads, |adapter| !adapter.is_upload_disabled());
        let live_error = torrent_rate_error(global_down, up, live_uploads, http_tasks);
        let queued_error = torrent_rate_error(global_down, up, saved_uploads, http_tasks);
        if live_error.is_some() || queued_error.is_some() {
            // Signal cancellation before publishing blocked controls, so a worker
            // finishing initialization cannot fail and discard a later resume.
            let seed_error = torrent_rate_error(None, up, live_uploads, 0);
            self.pause_limited_torrents(live_error, queued_error, seed_error);
        }

        let (http_down, down) = download_shares(
            global_down,
            http_tasks,
            torrent_active && live_error.is_none(),
        );
        // The HTTP share can change while the torrent session stays at its floor.
        if *self.rate_limit_tx.borrow() != http_down {
            self.rate_limit_tx.send_replace(http_down);
        }
        let previous = *self.torrent_controls.borrow();
        if previous.down == down && previous.up == up {
            return;
        }
        self.torrent_controls.send_replace(TorrentControls {
            down,
            up,
            seeding: self.service.seeding_policy(),
        });
        if let Some(adapter) = self.torrent_adapter.get() {
            if previous.down != down && !torrent_rate_too_low(down) {
                adapter.set_download_limit(down);
            }
            if previous.up != up && live_uploads && !torrent_rate_too_low(up) {
                adapter.set_upload_limit(up);
            }
        }
    }

    fn pause_limited_torrents(
        &mut self,
        live_error: Option<&str>,
        queued_error: Option<&str>,
        seed_error: Option<&str>,
    ) {
        // A resume waiting for an old worker to exit is also a future start.
        if let Some(reason) = queued_error {
            let pending_torrents: HashSet<DownloadId> = self
                .service
                .list_downloads()
                .iter()
                .filter(|dl| {
                    dl.kind() == DownloadKind::Torrent
                        && self.pending_manual_starts.contains(&dl.id())
                })
                .map(Download::id)
                .collect();
            if !pending_torrents.is_empty() {
                self.pending_manual_starts
                    .retain(|id| !pending_torrents.contains(id));
                self.last_error = Some(reason.to_owned());
            }
        }
        let mut affected = Vec::new();
        for dl in self.service.list_downloads() {
            if dl.kind() != DownloadKind::Torrent {
                continue;
            }
            let error = match dl.status() {
                DownloadStatus::Queued => queued_error,
                DownloadStatus::Completed if self.is_seeding(dl) => seed_error,
                _ if dl.is_active() => live_error,
                _ => None,
            };
            if let Some(error) = error {
                affected.push((dl.id(), dl.status(), error));
            }
        }
        let mut pause_error = None;
        for (id, status, reason) in affected {
            // The caller rebalances once for the entire batch of cancellations.
            self.request_cancel(id);
            self.last_error = Some(reason.to_owned());
            if status != DownloadStatus::Completed
                && let Err(err) = self.service.pause_download(id)
            {
                pause_error = Some(format!("{reason} Failed to pause torrent: {err}"));
            }
        }
        if pause_error.is_some() {
            self.last_error = pause_error;
        }
    }

    fn refresh_schedule(&mut self) {
        self.next_schedule_check = self
            .service
            .schedules()
            .iter()
            .any(|rule| rule.enabled)
            .then(|| Instant::now() + SCHEDULE_CHECK_INTERVAL);
        if self.next_schedule_check.is_none()
            && self.active_schedule_action == ScheduleAction::Allow
        {
            return;
        }
        if let Some((weekday, time)) = ZonedDateTime::try_from(std::time::SystemTime::now())
            .ok()
            .and_then(schedule_time)
        {
            self.enforce_schedule_at(weekday, time);
        } else {
            self.last_error = Some(String::from("Invalid local time for schedule evaluation."));
        }
    }

    fn schedule_allows_start(&mut self) -> bool {
        self.refresh_schedule();
        if self.active_schedule_action == ScheduleAction::Pause {
            self.status_message = Some(SCHEDULE_PAUSE_MESSAGE.to_owned());
            return false;
        }
        true
    }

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
                self.service.evaluate_kill_switch(&(self.interface_probe)()),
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
        let file_paths: Vec<String> = self
            .torrent_files
            .get(&id)
            .map(|entries| entries.iter().map(|e| e.relative_path.clone()).collect())
            .unwrap_or_default();
        let Some(runtime) = &self.runtime else {
            return;
        };
        let proxy = self.event_proxy.clone();
        runtime.spawn(async move {
            let path_refs: Vec<&str> = file_paths.iter().map(String::as_str).collect();
            if resolver
                .fetch_and_cache_with_files(id, &title, &path_refs, force)
                .await
                .is_ok()
                && let Some(p) = proxy
            {
                let _ = p.send_event(UserEvent::ArtworkReady(id));
            }
        });
    }

    fn rebuild_artwork_resolver(&mut self) {
        let resolver = build_artwork_resolver(
            &self.os_paths.data_dir,
            self.service.network_policy().proxy_url.as_deref(),
            self.service.tmdb_token(),
        );
        self.artwork_resolver = resolver.clone();
        if let Ok(mut guard) = self.artwork_shared.lock() {
            guard.resolver = resolver;
        }
    }

    fn save_tmdb_token(&mut self, token: String) {
        let trimmed = token.trim().to_owned();
        let next = (!trimmed.is_empty()).then_some(trimmed);
        let configured = next.is_some();
        if let Err(err) = self.service.set_tmdb_token(next) {
            self.last_error = Some(err);
            return;
        }
        self.rebuild_artwork_resolver();
        self.status_message = Some(String::from(if configured {
            "TMDB token saved locally."
        } else {
            "TMDB token cleared."
        }));
    }

    fn spawn_artwork_search(&mut self, id: DownloadId, query: String, category: String) {
        let parsed_cat = parse_category_param(&category);
        let Some(raw_title) = self
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .map(Download::name)
        else {
            self.last_error = Some(String::from("Download no longer available."));
            return;
        };
        let year = crate::domain::media_title::extract_release_year(&query.to_ascii_lowercase())
            .or_else(|| {
                crate::domain::media_title::extract_release_year(&raw_title.to_ascii_lowercase())
            });
        let q = if query.trim().is_empty() {
            parse_media_title(raw_title).query
        } else {
            query.trim().to_owned()
        };
        let picker = self
            .artwork_picker
            .insert(ArtworkPicker::new(id, q, category));
        let (Some(resolver), Some(runtime), Some(proxy)) = (
            self.artwork_resolver.clone(),
            &self.runtime,
            self.event_proxy.clone(),
        ) else {
            picker.state.loading = false;
            self.last_error = Some(String::from("Artwork search is unavailable."));
            return;
        };
        let request = Arc::clone(&picker.request);
        let q = picker.state.query.clone();
        picker.search = Some(runtime.spawn(async move {
            let candidates = resolver.search_candidates(&q, parsed_cat, year).await;
            let _ = proxy.send_event(UserEvent::ArtworkCandidatesReady(ArtworkSearchResult {
                request,
                candidates,
            }));
        }));
    }

    fn apply_artwork_candidates(&mut self, result: ArtworkSearchResult) -> bool {
        let Some(picker) = self.artwork_picker.as_mut() else {
            return false;
        };
        if !picker.state.loading || !Arc::ptr_eq(&picker.request, &result.request) {
            return false;
        }
        picker.search = None;
        picker.state.loading = false;
        picker.state.candidates = result.candidates;
        true
    }

    fn spawn_apply_artwork_url(&mut self, id: DownloadId, image_url: String) {
        self.artwork_picker = None;
        let Some(resolver) = self.artwork_resolver.clone() else {
            return;
        };
        let Some(runtime) = &self.runtime else {
            return;
        };
        let proxy = self.event_proxy.clone();
        runtime.spawn(async move {
            if resolver
                .fetch_from_url_and_cache(id, &image_url)
                .await
                .is_ok()
                && let Some(p) = proxy
            {
                let _ = p.send_event(UserEvent::ArtworkReady(id));
            }
        });
    }

    fn spawn_local_artwork_picker(&self, id: DownloadId) {
        let Some(picker) = self.artwork_picker.as_ref().filter(|p| *p.request == id) else {
            return;
        };
        let request = Arc::clone(&picker.request);
        let Some(proxy) = self.event_proxy.clone() else {
            return;
        };
        std::thread::spawn(move || {
            if let Some(path) = pick_image_file_dialog() {
                let _ = proxy.send_event(UserEvent::LocalArtworkPicked { request, path });
            }
        });
    }

    fn apply_local_artwork(&mut self, request: &Arc<DownloadId>, path: &Path) -> bool {
        let Some(picker) = self.artwork_picker.as_ref() else {
            return false;
        };
        if !Arc::ptr_eq(&picker.request, request) {
            return false;
        }
        let id = *picker.request;
        let Some(resolver) = &self.artwork_resolver else {
            return false;
        };
        match std::fs::read(path) {
            Ok(bytes) => match resolver.save_custom_artwork(id, &bytes) {
                Ok(_) => {
                    self.artwork_picker = None;
                    self.bump_artwork_revision(id);
                    self.status_message = Some(String::from("Custom cover artwork applied."));
                }
                Err(err) => self.last_error = Some(err),
            },
            Err(err) => self.last_error = Some(format!("Failed to read image: {err}")),
        }
        true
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
        let resolved_meta_tx = self.resolved_meta_tx.clone();
        let conn_config = self.service.connection_config();
        let controls = self.torrent_controls.subscribe();
        let network_policy = self.service.network_policy().clone();
        let only_files: Option<Vec<usize>> = self.torrent_files.get(&id).map(|entries| {
            entries
                .iter()
                .filter(|entry| entry.selected)
                .map(|entry| entry.index)
                .collect()
        });
        let task = runtime.spawn(async move {
            let adapter = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return Ok(()),
                result = cell.get_or_try_init(|| TorrentAdapter::with_policies(
                    save_dir.clone(), false, &network_policy, &conn_config,
                )) => result?.clone(),
            };
            {
                // Initialization can span a settings edit. Serialize this initial
                // application with changes to the effective limits on the UI thread.
                let limits = controls.borrow();
                if *cancel_rx.borrow() {
                    return Ok(());
                }
                let uploads = !adapter.is_upload_disabled();
                if let Some(error) = torrent_rate_error(limits.down, limits.up, uploads, 0) {
                    return Err(error.to_owned());
                }
                adapter.set_download_limit(limits.down);
                if uploads {
                    adapter.set_upload_limit(limits.up);
                }
            }
            let is_magnet = source.starts_with("magnet:?");
            let mut sent_resolved_meta = !is_magnet;
            let start = async {
                if adapter.is_managed(id) {
                    if let Some(ref selected) = only_files {
                        adapter.update_selected_files(id, selected).await?;
                    }
                    adapter.resume(id).await
                } else if is_magnet {
                    let meta = adapter.add_magnet(id, &source, only_files).await?;
                    let entries = adapter.file_entries(id).unwrap_or(meta.files);
                    if !entries.is_empty() {
                        sent_resolved_meta = true;
                        let _ = resolved_meta_tx.try_send((id, meta.name, entries));
                    }
                    Ok(())
                } else {
                    adapter
                        .add_torrent_file(id, Path::new(&source), only_files)
                        .await
                        .map(|_| ())
                }
            };
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => return Ok(()),
                result = start => result?,
            }
            poll_torrent_loop(
                adapter,
                id,
                save_dir.join(&name),
                controls,
                cancel_rx,
                telemetry_tx,
                events_tx,
                (!sent_resolved_meta).then_some((resolved_meta_tx, name)),
            )
            .await
        });
        self.torrent_workers.insert(
            id,
            TorrentWorker {
                task,
                action: TorrentAction::Transfer,
            },
        );
    }

    fn finish_torrent_worker(&mut self, id: DownloadId) {
        let Some(worker) = self.torrent_workers.remove(&id) else {
            return;
        };
        self.active_cancels.remove(&id);
        self.torrent_telemetry.remove(&id);
        // Only called for finished handles, after draining their final events.
        let Some(runtime) = &self.runtime else {
            return;
        };
        let result = runtime
            .block_on(worker.task)
            .map_err(|err| format!("Torrent task failed: {err}"))
            .and_then(|outcome| outcome);
        if let Err(error) = result {
            self.pending_manual_starts.remove(&id);
            if worker.action == TorrentAction::Transfer {
                self.service.apply_transfer_event(&TransferEvent::Failed {
                    id,
                    error: error.clone(),
                    downloaded_delta: 0, // Torrent usage comes from session counters.
                });
            }
            self.last_error = Some(error);
            return;
        }
        match worker.action {
            TorrentAction::Transfer => {}
            TorrentAction::RemoveAfterPause { delete_files } => {
                self.remove_download(id, delete_files)
            }
            TorrentAction::Removing => self.finish_removal(id, false),
        }
    }

    fn drain_torrent_telemetry(&mut self) -> bool {
        let mut saw_event = false;
        while let Ok((id, peers, up_bps, file_progress)) = self.telemetry_rx.try_recv() {
            if !self.active_cancels.contains_key(&id) {
                continue;
            }
            self.torrent_telemetry.insert(id, (peers, up_bps));
            if !file_progress.is_empty() {
                self.changed_file_progress
                    .entry(id)
                    .or_insert_with(|| self.torrent_file_progress.remove(&id));
                self.torrent_file_progress.insert(id, file_progress);
            }
            saw_event = true;
        }
        saw_event
    }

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

    fn drain_resolved_torrent_metadata(&mut self) -> bool {
        let mut saw_event = false;
        while let Ok((id, resolved_name, mut entries)) = self.resolved_meta_rx.try_recv() {
            if !self
                .service
                .list_downloads()
                .iter()
                .any(|dl| dl.id() == id && dl.kind() == DownloadKind::Torrent)
            {
                continue;
            }
            let saved_selection: Option<Vec<usize>> = self
                .torrent_files
                .get(&id)
                .map(|existing| {
                    existing
                        .iter()
                        .filter(|e| e.selected)
                        .map(|e| e.index)
                        .collect()
                })
                .or_else(|| self.service.load_torrent_selection(id).ok().flatten());
            if let Some(selected) = saved_selection {
                for entry in &mut entries {
                    entry.selected = selected.contains(&entry.index);
                }
            }
            self.service
                .apply_resolved_torrent_metadata(id, Some(&resolved_name), &entries);
            self.torrent_files.insert(id, entries);
            self.sync_artwork_title(id);
            if self.auto_fetch_artwork {
                self.spawn_artwork_fetch(id, false);
            }
            saw_event = true;
        }
        saw_event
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

    fn update_quota_policy(&mut self, monthly_limit_bytes: Option<u64>, auto_pause_on_limit: bool) {
        let mut policy = self.service.quota_policy().clone();
        policy.monthly_limit_bytes = monthly_limit_bytes;
        policy.auto_pause_on_limit = auto_pause_on_limit;
        if self.service.set_quota_policy(policy) {
            self.sample_torrent_payload();
            self.enforce_quota_policy();
            self.status_message = Some(String::from("Quota policy updated."));
        }
    }

    fn update_seeding_policy(&mut self, raw: &str) {
        let policy = if raw == "stop_on_completion" {
            SeedingPolicy::StopOnCompletion
        } else {
            SeedingPolicy::SeedUntilStopped
        };
        if self.service.set_seeding_policy(policy) {
            self.torrent_controls
                .send_modify(|current| current.seeding = policy);
            if policy == SeedingPolicy::StopOnCompletion {
                self.stop_seeders();
            }
        }
    }

    fn finish_schedule_edit(&mut self, saved: bool) {
        if saved {
            self.refresh_schedule();
        } else {
            self.last_error = Some(
                self.service
                    .take_storage_error()
                    .unwrap_or_else(|| String::from("Schedule no longer exists.")),
            );
        }
    }

    fn add_schedule_preset(&mut self, preset: &str) {
        let (name, start, end, action) = match preset {
            "night_owl" => ("Night Owl", 23, 6, ScheduleAction::Allow),
            "work_hours" => (
                "Work Hours",
                9,
                17,
                ScheduleAction::Limited {
                    download_bps: Some(500 * 1024),
                    upload_bps: None,
                },
            ),
            "evening_peak" => ("Evening Peak", 19, 23, ScheduleAction::Pause),
            _ => {
                self.last_error = Some(String::from("Unknown schedule preset."));
                return;
            }
        };
        let (Some(start), Some(end)) = (LocalTime::new(start, 0), LocalTime::new(end, 0)) else {
            self.last_error = Some(String::from("Invalid schedule preset hours."));
            return;
        };
        let id = self.service.add_schedule(ScheduleRule {
            id: 0,
            name: name.to_owned(),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start,
            end,
            action,
        });
        self.finish_schedule_edit(id != 0);
    }

    fn apply_network_policy(
        &mut self,
        kill_switch_enabled: bool,
        required_interface: String,
        proxy_url: Option<String>,
        disable_dht_on_proxy: bool,
    ) {
        let policy = NetworkPolicy {
            kill_switch_enabled,
            required_interface: Some(required_interface),
            proxy_url: proxy_url.or_else(|| self.service.network_policy().proxy_url.clone()),
            disable_dht_on_proxy,
        };
        if let Err(err) = self.service.set_network_policy(policy) {
            self.last_error = Some(err);
            return;
        }
        self.downloader = Self::http_downloader(&self.service).ok();
        self.rebuild_artwork_resolver();
        self.torrent_adapter_stale = true;
        self.maybe_reset_stale_torrent_adapter();
        if !self.torrent_adapter_stale {
            self.status_message = Some(String::from("Network privacy policy saved."));
        } else {
            self.status_message = Some(String::from(
                "Policy saved. Pause active torrents to apply new binding/proxy.",
            ));
        }
    }

    fn apply_connection_config(&mut self, config: ConnectionConfig) {
        if let Err(err) = self.service.set_connection_config(config) {
            self.last_error = Some(err);
            return;
        }
        self.downloader = Self::http_downloader(&self.service).ok();
        if !self.service.connection_config().allow_upload_and_seeding {
            self.stop_seeders();
        }
        self.torrent_adapter_stale = true;
        self.maybe_reset_stale_torrent_adapter();
        if !self.torrent_adapter_stale {
            self.status_message = Some(String::from("Speed & connection settings saved."));
        } else {
            self.status_message = Some(String::from(
                "Settings saved. Pause active torrents to apply new listener/upload settings.",
            ));
        }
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
pub fn compute_smooth_torrent_bytes(
    base_verified: u64,
    fetched_bytes: u64,
    verified_now: u64,
    bytes_total: u64,
    is_checking: bool,
    finished: bool,
) -> u64 {
    if finished {
        return bytes_total.max(verified_now);
    }
    if is_checking {
        return verified_now;
    }
    let smooth = base_verified
        .saturating_add(fetched_bytes)
        .max(verified_now);
    if bytes_total > 0 {
        smooth.min(bytes_total.saturating_sub(1))
    } else {
        smooth
    }
}

fn emit_torrent_progress(
    id: DownloadId,
    snap: &crate::adapters::torrent::TorrentStatsSnapshot,
    live_base_verified: &mut Option<u64>,
    events_tx: &mpsc::Sender<TransferEvent>,
) -> u64 {
    let poll_ms = if snap.is_checking {
        *live_base_verified = None;
        150
    } else {
        250
    };
    let base = if snap.is_checking {
        snap.bytes_done
    } else {
        *live_base_verified
            .get_or_insert_with(|| snap.bytes_done.saturating_sub(snap.fetched_bytes))
    };
    let display_done = compute_smooth_torrent_bytes(
        base,
        snap.fetched_bytes,
        snap.bytes_done,
        snap.bytes_total,
        snap.is_checking,
        snap.finished,
    );
    let speed = if snap.is_checking {
        0
    } else {
        snap.download_speed_bps
    };
    let _ = events_tx.try_send(TransferEvent::Progress(TransferProgress {
        id,
        bytes_done: display_done,
        bytes_total: (snap.bytes_total > 0).then_some(snap.bytes_total),
        speed_bytes_per_sec: speed,
        downloaded_delta: 0,
        is_checking: snap.is_checking,
    }));
    poll_ms
}

async fn finish_torrent_download(
    adapter: &TorrentAdapter,
    id: DownloadId,
    final_path: &Path,
    controls: &watch::Receiver<TorrentControls>,
    events_tx: &mpsc::Sender<TransferEvent>,
    bytes_total: u64,
) -> Result<bool, String> {
    let stop = adapter.is_upload_disabled()
        || controls.borrow().seeding == SeedingPolicy::StopOnCompletion;
    if stop {
        adapter.pause(id).await?;
    }
    let event = TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: final_path.to_path_buf(),
        bytes_total,
        downloaded_delta: 0,
    };
    if events_tx.send(event).await.is_err() && !stop {
        adapter.pause(id).await?;
        return Ok(true);
    }
    Ok(stop)
}

#[allow(clippy::too_many_arguments)]
async fn poll_torrent_loop(
    adapter: TorrentAdapter,
    id: DownloadId,
    final_path: PathBuf,
    controls: watch::Receiver<TorrentControls>,
    mut cancel_rx: watch::Receiver<bool>,
    telemetry_tx: mpsc::Sender<TorrentTelemetry>,
    events_tx: mpsc::Sender<TransferEvent>,
    mut pending_meta: Option<(mpsc::Sender<ResolvedTorrentMeta>, String)>,
) -> Result<(), String> {
    let mut completed = false;
    let mut cancelled = *cancel_rx.borrow();
    let mut live_base_verified: Option<u64> = None;
    loop {
        if cancelled || (completed && controls.borrow().seeding == SeedingPolicy::StopOnCompletion)
        {
            adapter.pause(id).await?;
            if !completed
                && let Some(snap) = adapter.stats_snapshot(id)
                && !snap.is_checking
            {
                let _ = events_tx
                    .send(TransferEvent::Paused {
                        id,
                        bytes_done: snap.bytes_done,
                        resume_meta: HttpResumeMeta::default(),
                        downloaded_delta: 0,
                    })
                    .await;
            }
            return Ok(());
        }
        let mut poll_ms = 250;
        let Some(snap) = adapter.stats_snapshot(id) else {
            return Err(String::from("Torrent handle unavailable."));
        };
        if let Some((tx, name)) = pending_meta.take() {
            if let Some(entries) = adapter.file_entries(id).filter(|e| !e.is_empty()) {
                let _ = tx.try_send((id, name, entries));
            } else {
                pending_meta = Some((tx, name));
            }
        }
        let _ = telemetry_tx.try_send((
            id,
            snap.peers_live,
            snap.upload_speed_bps,
            snap.file_progress.clone(),
        ));
        if !completed {
            poll_ms = emit_torrent_progress(id, &snap, &mut live_base_verified, &events_tx);
            if snap.finished
                && !snap.is_checking
                && finish_torrent_download(
                    &adapter,
                    id,
                    &final_path,
                    &controls,
                    &events_tx,
                    snap.bytes_total,
                )
                .await?
            {
                return Ok(());
            }
            if snap.finished && !snap.is_checking {
                completed = true;
            }
        }
        tokio::select! {
            _ = cancel_rx.changed() => cancelled = true,
            _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
        }
    }
}

type RestoredMeta = (
    HashMap<DownloadId, Vec<TorrentFileEntry>>,
    HashMap<DownloadId, HttpResumeMeta>,
    HashMap<DownloadId, String>,
    Option<String>,
);

fn restore_torrent_files<S: DownloadStore>(
    service: &AppService<S>,
    dl: &Download,
    first_error: &mut Option<String>,
) -> Option<Vec<TorrentFileEntry>> {
    let id = dl.id();
    let mut entries = dl
        .source_url()
        .filter(|src| !src.starts_with("magnet:?"))
        .and_then(|src| std::fs::read(src).ok())
        .and_then(|bytes| inspect_torrent_bytes(&bytes).ok())
        .map(|meta| meta.files)
        .or_else(|| match service.load_torrent_files(id) {
            Ok(files) => files,
            Err(err) => {
                first_error.get_or_insert(err);
                None
            }
        })?;
    match service.load_torrent_selection(id) {
        Ok(Some(selected)) => {
            for entry in &mut entries {
                entry.selected = selected.contains(&entry.index);
            }
        }
        Ok(None) => {}
        Err(err) => {
            first_error.get_or_insert(err);
        }
    }
    Some(entries)
}

fn restore_persisted_metadata<S: DownloadStore>(service: &AppService<S>) -> RestoredMeta {
    let mut torrent_files = HashMap::new();
    let mut resume_meta = HashMap::new();
    let mut titles = HashMap::new();
    let mut first_error = None;
    for dl in service.list_downloads() {
        let id = dl.id();
        titles.insert(id, dl.name().to_owned());
        match dl.kind() {
            DownloadKind::Http if !dl.has_valid_http_partial() => {}
            DownloadKind::Http => match service.load_resume_meta(id) {
                Ok(Some(meta)) => {
                    resume_meta.insert(id, meta);
                }
                Ok(None) => {}
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            },
            DownloadKind::Torrent => {
                if let Some(entries) = restore_torrent_files(service, dl, &mut first_error) {
                    torrent_files.insert(id, entries);
                }
            }
        }
    }
    (torrent_files, resume_meta, titles, first_error)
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
    let intents = initial_torrent
        .into_iter()
        .map(LaunchIntent::OpenTorrentFile)
        .collect();
    run_window(service, intents, None)
}

/// Opens the primary desktop and routes startup and subsequent requests to the same queue.
///
/// # Errors
///
/// Returns an error if window, WebView or handoff listener setup fails.
pub fn launch_desktop<S: DownloadStore + 'static>(
    service: AppService<S>,
    intents: Vec<LaunchIntent>,
    owner: DesktopOwner,
) -> Result<(), String> {
    run_window(service, intents, Some(owner))
}

fn run_window<S: DownloadStore + 'static>(
    service: AppService<S>,
    intents: Vec<LaunchIntent>,
    owner: Option<DesktopOwner>,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let mut app = DesktopApp::new(service);
    app.set_event_proxy(proxy.clone());

    let window = WindowBuilder::new()
        .with_title("BioTorrent")
        .with_inner_size(LogicalSize::new(1280.0, 780.0))
        .with_min_inner_size(LogicalSize::new(920.0, 600.0))
        .build(&event_loop)
        .map_err(|err| format!("failed to create window: {err}"))?;

    let artwork_shared = Arc::clone(&app.artwork_shared);
    let ipc_proxy = proxy.clone();

    #[cfg(target_os = "windows")]
    let entry_url = "http://biotorrent.localhost/";
    #[cfg(not(target_os = "windows"))]
    let entry_url = "biotorrent://localhost/";

    let webview_dir = webview_data_dir(&app.os_paths);
    let _ = std::fs::create_dir_all(&webview_dir);
    let mut web_context = WebContext::new(Some(webview_dir));

    let builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_custom_protocol(String::from("biotorrent"), move |_id, request| {
            serve_protocol_request(request.uri().path(), &artwork_shared)
        })
        .with_ipc_handler(move |request| {
            let body = drops::bounded_ipc_body(request.body()).to_owned();
            let _ = ipc_proxy.send_event(UserEvent::Ipc(body));
        })
        .with_url(entry_url);

    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window
            .default_vbox()
            .ok_or_else(|| String::from("GTK window container is unavailable"))?;
        builder
            .build_gtk(vbox)
            .map_err(|err| format!("failed to build WebView: {err}"))?
    };

    #[cfg(not(target_os = "linux"))]
    let webview = builder
        .build(&window)
        .map_err(|err| format!("failed to build WebView: {err}"))?;

    let mut listener = owner
        .map(|owner| {
            let proxy = event_loop.create_proxy();
            owner.listen(move |request| {
                let _ = proxy.send_event(UserEvent::Handoff(request));
            })
        })
        .transpose()?;
    app.handle_launch_intents(intents);
    let mut delivery = ProgressDelivery::default();

    let _web_context = web_context;
    event_loop.run(move |event, _, control_flow| {
        match event {
            Event::UserEvent(event) => {
                let refresh = match event {
                    UserEvent::Ipc(msg) => {
                        app.handle_ipc_json(&msg);
                        true
                    }
                    UserEvent::Handoff(request) => {
                        let activate = app.handle_live_handoff(request);
                        if activate {
                            window.set_minimized(false);
                            window.set_focus();
                        }
                        activate
                    }
                    UserEvent::BrowseResult(path) => {
                        app.open_torrent_preview(&path);
                        true
                    }
                    UserEvent::DropReady => app.drain_drop_events(),
                    UserEvent::ArtworkReady(id) => {
                        app.bump_artwork_revision(id);
                        true
                    }
                    UserEvent::ArtworkCandidatesReady(result) => {
                        app.apply_artwork_candidates(result)
                    }
                    UserEvent::LocalArtworkPicked { request, path } => {
                        app.apply_local_artwork(&request, &path)
                    }
                };
                if refresh {
                    push_state(&mut app, &webview, &mut delivery, true);
                    // Consume the one-shot source reveal so it is never re-sent on later ticks.
                    app.clear_revealed_source();
                }
            }
            Event::MainEventsCleared if app.tick_background() || delivery.retry => {
                push_state(&mut app, &webview, &mut delivery, false);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                let _ = &_web_context;
                app.shutdown();
                // Keep exclusive ownership through the final persistence pass.
                drop(listener.take());
                *control_flow = ControlFlow::Exit;
                return;
            }
            _ => {}
        }
        *control_flow = if delivery.retry {
            ControlFlow::WaitUntil(Instant::now() + Duration::from_millis(200))
        } else {
            app.event_loop_control_flow()
        };
    });
}

fn effective_limits(prefs: &UiPreferences, action: ScheduleAction) -> (Option<u64>, Option<u64>) {
    let (down, up) = match action {
        ScheduleAction::Limited {
            download_bps,
            upload_bps,
        } => (download_bps, upload_bps),
        ScheduleAction::Allow | ScheduleAction::Pause => (None, None),
    };
    (
        min_optional_limit(prefs.download_limit_bps, down),
        min_optional_limit(prefs.upload_limit_bps, up),
    )
}

fn torrent_rate_error(
    down: Option<u64>,
    up: Option<u64>,
    uploads_enabled: bool,
    http_tasks: u64,
) -> Option<&'static str> {
    if uploads_enabled && torrent_rate_too_low(up) {
        Some(
            "Torrent upload requires at least 16 KiB/s. Raise the limit or change the schedule before resuming.",
        )
    } else if torrent_rate_too_low(down) {
        Some(
            "Torrent download requires at least 16 KiB/s. Raise the limit or change the schedule before resuming.",
        )
    } else if down.is_some_and(|bps| bps > 0 && bps < MIN_TORRENT_RATE_BPS + http_tasks) {
        Some(
            "Torrent download requires 16 KiB/s plus 1 B/s per active HTTP download. Raise the limit or pause HTTP downloads before resuming.",
        )
    } else {
        None
    }
}

// Returns the per-HTTP-task and session-wide torrent caps after blocked torrents
// have been paused. Zero disables throttling, so every HTTP task needs 1 B/s.
fn download_shares(
    limit: Option<u64>,
    http_tasks: u64,
    torrent_active: bool,
) -> (Option<u64>, Option<u64>) {
    let Some(limit) = limit else {
        return (None, None);
    };
    if !torrent_active {
        return (Some((limit / http_tasks.max(1)).max(1)), Some(limit));
    }
    let equal = limit / (http_tasks + 1);
    if http_tasks > 0 && equal < MIN_TORRENT_RATE_BPS {
        let http_share = (limit - MIN_TORRENT_RATE_BPS) / http_tasks;
        (Some(http_share), Some(MIN_TORRENT_RATE_BPS))
    } else {
        (Some(equal), Some(equal))
    }
}

fn min_optional_limit(user: Option<u64>, schedule: Option<u64>) -> Option<u64> {
    match (
        user.filter(|&rate| rate > 0),
        schedule.filter(|&rate| rate > 0),
    ) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn schedule_time(now: ZonedDateTime) -> Option<(Weekday, LocalTime)> {
    // Jiff represents an undetected system zone as an unknown zone with a UTC offset.
    if now.time_zone().is_unknown() {
        return None;
    }
    let weekday = match now.weekday() {
        ClockWeekday::Monday => Weekday::Mon,
        ClockWeekday::Tuesday => Weekday::Tue,
        ClockWeekday::Wednesday => Weekday::Wed,
        ClockWeekday::Thursday => Weekday::Thu,
        ClockWeekday::Friday => Weekday::Fri,
        ClockWeekday::Saturday => Weekday::Sat,
        ClockWeekday::Sunday => Weekday::Sun,
    };
    let time = LocalTime::new(now.hour() as u8, now.minute() as u8)?;
    Some((weekday, time))
}

fn build_artwork_resolver(
    data_dir: &Path,
    proxy_url: Option<&str>,
    tmdb_token: Option<&str>,
) -> Option<ArtworkResolver> {
    let art_dir = data_dir.join("artwork");
    let token = tmdb_token.map(ToOwned::to_owned);
    ArtworkResolver::new(art_dir, proxy_url)
        .ok()
        .map(|r| r.with_tmdb_token(token))
}

fn parse_category_param(raw: &str) -> Option<MediaCategory> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "show" | "tv" => Some(MediaCategory::Show),
        "movie" => Some(MediaCategory::Movie),
        "game" => Some(MediaCategory::Game),
        "anime" => Some(MediaCategory::Anime),
        _ => None,
    }
}

fn pick_image_file_dialog() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = std::process::Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Select cover artwork image",
                "--file-filter=Images (*.jpg *.jpeg *.png *.webp) | *.jpg *.jpeg *.png *.webp",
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
    #[cfg(target_os = "windows")]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Filter = 'Images (*.jpg;*.jpeg;*.png;*.webp)|*.jpg;*.jpeg;*.png;*.webp'; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }";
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
                "POSIX path of (choose file of type {\"public.image\"} with prompt \"Select cover artwork image\")",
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
mod schedule_tests {
    use super::*;
    use crate::adapters::InMemoryStore;
    use crate::adapters::persistence::SqliteStore;

    const LIMITED: ScheduleAction = ScheduleAction::Limited {
        download_bps: Some(500_000),
        upload_bps: Some(200_000),
    };

    fn hour(h: u8) -> LocalTime {
        LocalTime::new(h, 0).expect("valid hour")
    }

    fn rule(start: u8, end: u8, action: ScheduleAction) -> ScheduleRule {
        ScheduleRule {
            id: 0,
            name: String::from("Test window"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: hour(start),
            end: hour(end),
            action,
        }
    }

    fn configured_service<S: DownloadStore>(store: S) -> AppService<S> {
        let mut service = AppService::new(store);
        assert!(service.set_ui_preferences(UiPreferences {
            download_limit_bps: Some(2_000_000),
            upload_limit_bps: Some(800_000),
            ..UiPreferences::default()
        }));
        service.add_schedule(rule(9, 12, LIMITED));
        service
    }

    #[test]
    fn torrent_rate_floor_blocks_queued_and_manual_starts_after_restart() {
        let dir = std::env::temp_dir().join(format!("biotorrent-rates-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("isolated directory");
        let path = dir.join("settings.db");
        let id = {
            let mut service = AppService::new(SqliteStore::open(&path).expect("open"));
            assert!(service.set_ui_preferences(UiPreferences {
                download_limit_bps: Some(1),
                ..UiPreferences::default()
            }));
            service
                .add_torrent_file_download(Path::new("fixture.torrent"))
                .expect("torrent")
        };
        let mut app = DesktopApp::new(AppService::new(SqliteStore::open(&path).expect("reopen")));
        app.runtime = None;
        app.start_next_queued();
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("download") && e.contains("16 KiB/s"))
        );
        app.last_error = None;
        app.start_task(id);
        assert!(app.last_error.is_some());
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert_eq!(app.snapshot().rate_limit_bps, Some(1));
        assert!(!app.has_active_transfers());
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("16 KiB/s"))
        );
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_rate_floor_cancels_a_deferred_resume_when_a_limit_drops() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("torrent");
        app.service.pause_download(id).expect("paused");
        app.pending_manual_starts.insert(id);
        app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
        assert!(app.pending_manual_starts.is_empty());
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("16 KiB/s"))
        );
        app.set_global_rate_limit(RateLimit::unlimited());
        assert_eq!(app.snapshot().counts.paused, 1);
    }

    #[test]
    fn torrent_rate_floor_refreshes_the_schedule_before_filling_the_last_slot() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        // Keep the worker unpolled so the test never opens a socket or a file.
        app.runtime = Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime"),
        );
        assert!(app.service.set_max_concurrent(1));
        let torrent = app
            .service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("torrent");
        let http = app
            .service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("http");
        let cap = ScheduleAction::Limited {
            download_bps: Some(12_288),
            upload_bps: None,
        };
        app.service.add_schedule(rule(0, 12, cap));
        app.service.add_schedule(rule(12, 0, cap));

        app.start_next_queued();
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(!app.active_cancels.contains_key(&torrent));
        assert!(app.active_cancels.contains_key(&http));
        assert_eq!(app.snapshot().rate_limit_bps, Some(12_288));
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("16 KiB/s"))
        );
    }

    #[test]
    fn torrent_rate_floor_does_not_let_an_unlimited_schedule_mask_a_saved_cap() {
        let mut app = DesktopApp::new(all_day_service(ScheduleAction::Limited {
            download_bps: Some(0),
            upload_bps: Some(0),
        }));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(12_288));
        assert_eq!(app.snapshot().rate_limit_bps, Some(12_288));
        app.set_global_rate_limit(RateLimit::unlimited());
        assert_eq!(app.snapshot().rate_limit_bps, None);
        assert_eq!(app.snapshot().upload_limit_bps, None);
    }

    #[test]
    fn torrent_rate_floor_cancels_before_publishing_blocked_controls() {
        use std::task::{Context, Wake, Waker};

        // Observe the cancellation flag at the instant the worker is notified.
        struct CheckCancellation(watch::Receiver<bool>);
        impl Wake for CheckCancellation {
            fn wake(self: Arc<Self>) {
                assert!(
                    *self.0.borrow(),
                    "blocked limits arrived before cancellation"
                );
            }
        }

        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("torrent");
        app.service.start_download(id).expect("start");
        let (tx, cancel) = watch::channel(false);
        app.active_cancels.insert(id, tx);
        let mut controls = app.torrent_controls.subscribe();
        let mut changed = std::pin::pin!(controls.changed());
        let waker = Waker::from(Arc::new(CheckCancellation(cancel)));
        let mut cx = Context::from_waker(&waker);
        assert!(changed.as_mut().poll(&mut cx).is_pending());
        app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
        assert!(changed.as_mut().poll(&mut cx).is_ready());
        assert_eq!(app.torrent_controls.borrow().down, Some(1));
    }

    #[test]
    fn torrent_rate_floor_pauses_checking_on_schedule_and_preserves_http() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let torrent = app
            .service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("torrent");
        let http = app
            .service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("http");
        app.service.start_download(torrent).expect("start");
        app.service.start_download(http).expect("start");
        assert!(
            app.service
                .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                    id: torrent,
                    bytes_done: 0,
                    bytes_total: Some(16_384),
                    speed_bytes_per_sec: 0,
                    downloaded_delta: 0,
                    is_checking: true,
                }))
        );
        let (tx, torrent_cancel) = watch::channel(false);
        app.active_cancels.insert(torrent, tx);
        let (tx, http_cancel) = watch::channel(false);
        app.active_cancels.insert(http, tx);
        app.set_global_rate_limit(RateLimit::bytes_per_sec(65_536));
        app.service.add_schedule(rule(
            9,
            12,
            ScheduleAction::Limited {
                download_bps: Some(16_383),
                upload_bps: None,
            },
        ));
        app.enforce_schedule_at(Weekday::Mon, hour(10));
        assert!(*torrent_cancel.borrow());
        assert!(!*http_cancel.borrow());
        assert_eq!(app.snapshot().counts.paused, 1);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(16_383));
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("16 KiB/s"))
        );
        app.enforce_schedule_at(Weekday::Mon, hour(12));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(65_536));
        assert_eq!(app.snapshot().counts.paused, 1);
    }

    #[test]
    fn global_download_limit_treats_zero_in_restored_preferences_as_unlimited() {
        for (down, up) in [(0, 0), (0, 16_384), (1, 0), (u64::MAX, u64::MAX)] {
            let prefs = UiPreferences {
                download_limit_bps: Some(down),
                upload_limit_bps: Some(up),
                ..UiPreferences::default()
            };
            let expected = ((down > 0).then_some(down), (up > 0).then_some(up));
            assert_eq!(effective_limits(&prefs, ScheduleAction::Allow), expected);
            assert_eq!(effective_limits(&prefs, ScheduleAction::Pause), expected);
        }
    }

    #[test]
    fn global_download_limit_splits_the_stricter_cap_and_keeps_uploads_independent() {
        let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
        for name in ["one", "two"] {
            let id = app
                .service
                .add_http_download(&format!("http://127.0.0.1/{name}"), None)
                .expect("add");
            app.service.start_download(id).expect("start");
            app.active_cancels.insert(id, watch::channel(false).0);
        }
        app.enforce_schedule_at(Weekday::Mon, hour(10));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(250_000));
        assert_eq!(app.snapshot().rate_limit_bps, Some(500_000));
        assert_eq!(app.snapshot().upload_limit_bps, Some(200_000));
        assert_eq!(
            app.service.ui_preferences().download_limit_bps,
            Some(2_000_000)
        );

        app.enforce_schedule_at(Weekday::Mon, hour(14));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1_000_000));
        assert_eq!(app.snapshot().upload_limit_bps, Some(800_000));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1));
        app.set_global_rate_limit(RateLimit::unlimited());
        assert_eq!(*app.rate_limit_tx.borrow(), None);
        app.service.add_schedule(rule(
            14,
            15,
            ScheduleAction::Limited {
                download_bps: Some(0),
                upload_bps: None,
            },
        ));
        app.enforce_schedule_at(Weekday::Mon, hour(14));
        assert_eq!(*app.rate_limit_tx.borrow(), None);
    }

    #[test]
    fn unrelated_edits_during_a_limit_preserve_user_rates_across_restart() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("biotorrent-schedule-{nanos}"));
        std::fs::create_dir(&dir).expect("create isolated directory");
        let path = dir.join("settings.db");
        let mut app = DesktopApp::new(configured_service(SqliteStore::open(&path).expect("open")));
        app.enforce_schedule_at(Weekday::Mon, hour(10));
        app.toggle_theme();
        app.handle_ipc_json(r#"{"cmd":"set_save_dir","path":"custom"}"#);
        app.handle_ipc_json(r#"{"cmd":"set_auto_fetch_artwork","enabled":false}"#);
        assert_eq!(app.snapshot().rate_limit_bps, Some(500_000));
        drop(app);

        let mut app = DesktopApp::new(AppService::new(SqliteStore::open(&path).expect("reopen")));
        app.enforce_schedule_at(Weekday::Mon, hour(12));
        let state = app.snapshot();
        drop(app);
        std::fs::remove_dir_all(dir).expect("remove isolated directory");
        assert_eq!(state.theme, "light");
        assert_eq!(state.save_dir, "custom");
        assert!(!state.auto_fetch_artwork);
        assert_eq!(state.rate_limit_bps, Some(2_000_000));
        assert_eq!(state.upload_limit_bps, Some(800_000));
    }

    #[test]
    fn rate_edits_keep_the_stricter_cap_without_overwriting_the_other_direction() {
        let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
        app.enforce_schedule_at(Weekday::Mon, hour(10));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(3_000_000));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
        assert_eq!(app.service.ui_preferences().upload_limit_bps, Some(800_000));
        app.set_global_upload_limit(RateLimit::unlimited());
        assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
        assert_eq!(
            app.service.ui_preferences().download_limit_bps,
            Some(3_000_000)
        );
        app.set_global_rate_limit(RateLimit::bytes_per_sec(50_000));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(50_000));
        app.enforce_schedule_at(Weekday::Mon, hour(12));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(50_000));
        assert_eq!(app.torrent_controls.borrow().up, None);
    }

    #[test]
    fn pause_between_limited_and_allow_restores_the_user_limits() {
        let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
        app.service
            .add_schedule(rule(12, 14, ScheduleAction::Pause));
        app.enforce_schedule_at(Weekday::Mon, hour(11));
        app.enforce_schedule_at(Weekday::Mon, hour(12));
        app.enforce_schedule_at(Weekday::Mon, hour(14));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(2_000_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(800_000));
    }

    #[test]
    fn lifecycle_schedule_cancels_mixed_workers_and_restores_edits_made_while_limited() {
        let (mut app, torrent, http, _) = super::tests::mixed_rate_fixture();
        app.set_global_rate_limit(RateLimit::bytes_per_sec(2_000_000));
        app.set_global_upload_limit(RateLimit::bytes_per_sec(800_000));
        app.start_task(torrent);
        app.start_task(http);
        let torrent_cancel = app.active_cancels[&torrent].subscribe();
        let http_cancel = app.active_cancels[&http].subscribe();
        // Install rules after starting so the host's wall clock cannot select the window.
        app.service.add_schedule(rule(9, 12, LIMITED));
        app.service
            .add_schedule(rule(12, 14, ScheduleAction::Pause));
        app.enforce_schedule_at(Weekday::Mon, hour(8));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1_000_000));
        assert_eq!(app.torrent_controls.borrow().down, Some(1_000_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(800_000));

        app.enforce_schedule_at(Weekday::Mon, hour(9));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(250_000));
        assert_eq!(app.torrent_controls.borrow().down, Some(250_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(1_200_000));
        app.set_global_upload_limit(RateLimit::bytes_per_sec(400_000));
        assert_eq!(app.snapshot().rate_limit_bps, Some(500_000));
        assert_eq!(app.snapshot().upload_limit_bps, Some(200_000));
        assert!(!*torrent_cancel.borrow() && !*http_cancel.borrow());

        app.enforce_schedule_at(Weekday::Mon, hour(12));
        assert!(*torrent_cancel.borrow() && *http_cancel.borrow());
        assert_eq!(app.snapshot().counts.paused, 3);
        assert_eq!(app.status_message.as_deref(), Some(SCHEDULE_PAUSE_MESSAGE));
        app.enforce_schedule_at(Weekday::Mon, hour(14));
        assert_eq!(app.status_message, None);
        assert_eq!(app.snapshot().counts.paused, 3);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1_200_000));
        assert_eq!(app.torrent_controls.borrow().down, Some(1_200_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(400_000));
    }

    #[test]
    fn removing_the_final_rule_immediately_restores_both_limits() {
        let mut app = DesktopApp::new(configured_service(InMemoryStore::new()));
        app.enforce_schedule_at(Weekday::Mon, hour(10));
        let id = app.service.schedules()[0].id;
        app.apply_command(DesktopCommand::RemoveSchedule { id });
        assert!(app.service.schedules().is_empty());
        assert_eq!(*app.rate_limit_tx.borrow(), Some(2_000_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(800_000));
    }

    fn all_day_service(action: ScheduleAction) -> AppService<InMemoryStore> {
        // Two half-open windows cover every minute, independent of the host clock.
        let mut service = AppService::new(InMemoryStore::new());
        service.add_schedule(rule(0, 12, action));
        service.add_schedule(rule(12, 0, action));
        service
    }

    #[test]
    fn handoff_respects_schedule_and_vpn_before_starting() {
        let mut app = DesktopApp::new(all_day_service(ScheduleAction::Pause));
        app.auto_fetch_artwork = false;
        let http = LaunchIntent::OpenHttpUrl("http://127.0.0.1:1/held.bin".into());
        let response = app.handle_handoff(HandoffCommand::Open(http.clone()));
        assert!(response.ok);
        assert_eq!(app.snapshot().counts.queued, 1);
        assert_eq!(app.status_message.as_deref(), Some(SCHEDULE_PAUSE_MESSAGE));
        assert!(!app.has_active_transfers());

        app.apply_network_policy(true, "missing-test-interface".into(), None, true);
        for id in [1, 2] {
            app.apply_command(DesktopCommand::ToggleSchedule { id });
        }
        assert!(app.handle_handoff(HandoffCommand::Open(http)).ok);
        assert_eq!(app.snapshot().counts.queued, 2);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("missing-test-interface"))
        );
        assert!(!app.has_active_transfers());
    }

    #[test]
    fn resume_all_keeps_paused_tasks_on_hold_during_schedule_or_vpn_block() {
        let mut app = DesktopApp::new(all_day_service(ScheduleAction::Pause));
        let id = app
            .service
            .add_download("held", DownloadKind::Http)
            .expect("add");
        app.service.pause_download(id).expect("pause");
        app.resume_all_paused();
        assert_eq!(app.snapshot().counts.paused, 1);
        assert_eq!(app.status_message.as_deref(), Some(SCHEDULE_PAUSE_MESSAGE));

        for id in [1, 2] {
            app.apply_command(DesktopCommand::ToggleSchedule { id });
        }
        app.apply_network_policy(true, "missing-test-interface".into(), None, true);
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("missing-test-interface"))
        );
    }

    #[test]
    fn startup_and_edits_apply_local_rules_without_waiting_for_a_tick() {
        let mut app = DesktopApp::new(all_day_service(LIMITED));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
        for id in [1, 2] {
            app.apply_command(DesktopCommand::ToggleSchedule { id });
        }
        assert_eq!(*app.rate_limit_tx.borrow(), None);
        assert_eq!(app.torrent_controls.borrow().up, None);
        assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
        for id in [1, 2] {
            app.apply_command(DesktopCommand::ToggleSchedule { id });
        }
        assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
    }

    #[test]
    fn adding_and_removing_the_first_preset_controls_idle_wakeups() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.handle_ipc_json(r#"{"cmd":"add_schedule_preset","preset":"work_hours"}"#);
        assert_eq!(app.service.schedules().len(), 1);
        assert!(matches!(
            app.event_loop_control_flow(),
            ControlFlow::WaitUntil(_)
        ));
        app.handle_ipc_json(r#"{"cmd":"remove_schedule","id":1}"#);
        assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
        assert_eq!(*app.rate_limit_tx.borrow(), None);
    }

    #[test]
    fn invalid_schedule_edits_report_an_error_without_changing_active_limits() {
        let mut app = DesktopApp::new(all_day_service(LIMITED));
        for command in [
            r#"{"cmd":"add_schedule_preset","preset":"unknown"}"#,
            r#"{"cmd":"toggle_schedule","id":999}"#,
            r#"{"cmd":"remove_schedule","id":999}"#,
        ] {
            app.handle_ipc_json(command);
            assert!(app.snapshot().last_error.is_some(), "{command}");
            assert_eq!(app.service.schedules().len(), 2);
            assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
            assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
        }
    }

    #[test]
    fn idle_controller_wakes_to_follow_enabled_rules() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        assert_eq!(app.event_loop_control_flow(), ControlFlow::Wait);
        app.service.add_schedule(rule(0, 12, LIMITED));
        app.service.add_schedule(rule(12, 0, LIMITED));
        let due = Instant::now();
        app.next_schedule_check = Some(due);
        assert_eq!(app.event_loop_control_flow(), ControlFlow::WaitUntil(due));
        assert!(app.tick_background());
        assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
        assert!(!app.has_active_transfers());
        assert!(app.next_schedule_check.is_some_and(|next| next > due));
        assert!(!app.tick_background());
    }

    #[test]
    fn schedule_clock_uses_the_local_weekday_and_minute_across_offset_changes() {
        for (timestamp, day, h, m) in [
            ("2026-12-28T00:15:42[+03:00]", Weekday::Mon, 0, 15),
            ("2026-12-27T23:45:59[-08:00]", Weekday::Sun, 23, 45),
            // A repeated wall-clock hour on the same day matches the same rule twice.
            ("2026-11-01T01:30:00[-04:00]", Weekday::Sun, 1, 30),
            ("2026-11-01T01:30:00[-05:00]", Weekday::Sun, 1, 30),
        ] {
            let now = timestamp.parse().expect("valid offset timestamp");
            assert_eq!(
                schedule_time(now),
                Some((day, LocalTime::new(h, m).expect("valid minute")))
            );
        }
    }

    #[test]
    fn schedule_clock_rejects_an_unknown_time_zone() {
        let now = ZonedDateTime::new(jiff::Timestamp::UNIX_EPOCH, jiff::tz::TimeZone::unknown());
        assert_eq!(schedule_time(now), None);
    }

    #[test]
    fn a_manual_start_rechecks_the_window_before_advancing_the_queue() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_http_download("http://127.0.0.1/test", None)
            .expect("queue");
        app.runtime = None;
        app.service.add_schedule(rule(0, 12, ScheduleAction::Pause));
        app.service.add_schedule(rule(12, 0, ScheduleAction::Pause));
        app.apply_command(DesktopCommand::Start { id: id.as_u64() });
        assert_eq!(
            app.service.list_downloads()[0].status(),
            DownloadStatus::Queued
        );
        assert!(!app.has_active_transfers());
        assert!(
            app.status_message
                .as_deref()
                .is_some_and(|s| s.contains("schedule"))
        );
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

    pub(super) fn make_synthetic_multifile_torrent(name: &str, files: &[(&str, u64)]) -> Vec<u8> {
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
    fn snapshot_benchmark_fixture_only_seeds_active_torrents() {
        let mut service = AppService::new(InMemoryStore::new());
        let active = service
            .add_download("Active", DownloadKind::Torrent)
            .expect("torrent");
        service.start_download(active).expect("activate torrent");
        service
            .add_download("Queued", DownloadKind::Torrent)
            .expect("queue torrent");
        let http = service
            .add_download("Package", DownloadKind::Http)
            .expect("HTTP");
        service.start_download(http).expect("activate HTTP");
        let files = [TorrentFileEntry {
            index: 0,
            relative_path: "part.bin".into(),
            length_bytes: 8,
            selected: true,
        }];
        let app = DesktopApp::snapshot_benchmark_fixture(service, &files, &[4]);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.total_peers, 8);
        assert_eq!(snapshot.downloads[0].files[0].done_bytes, 4);
        assert!(snapshot.downloads[1].files.is_empty());
        assert!(snapshot.downloads[2].files.is_empty());
        assert!(!app.has_active_transfers());
    }

    #[test]
    fn desktop_app_adds_pauses_resumes_and_handles_invalid_ipc() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.save_dir = std::env::temp_dir().to_string_lossy().into_owned();
        app.handle_ipc_json(
            r#"{"cmd":"add_download","input":"http://127.0.0.1:1/ubuntu.iso","kind":"http"}"#,
        );
        assert_eq!(app.snapshot().counts.all, 1);

        app.handle_ipc_json(r#"{"cmd":"pause_all"}"#);
        assert_eq!(app.snapshot().counts.paused, 1);

        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert_eq!(app.snapshot().counts.queued, 1);
        assert!(app.has_active_transfers());

        app.handle_ipc_json("{bad-json");
        assert!(app.snapshot().last_error.is_some());
        app.shutdown();
        assert!(!app.has_active_transfers());
    }

    // Drive spawned torrent work explicitly so tiny fixtures cannot finish checking
    // between UI commands on a background thread.
    pub(super) fn manual_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[test]
    fn dropped_http_metadata_url_uses_the_http_queue() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.runtime = Some(manual_runtime());
        app.handle_ipc_json(
            r#"{"cmd":"drop_input","input":"https://example.invalid/archive.torrent"}"#,
        );
        assert!(app.last_error.is_none(), "{:?}", app.last_error);
        assert_eq!(app.service.list_downloads().len(), 1);
        assert_eq!(app.service.list_downloads()[0].kind(), DownloadKind::Http);
        assert!(app.pending_torrent.is_none());
    }

    #[test]
    fn invalid_drop_ipc_does_not_echo_untrusted_input() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.handle_ipc_json(r#"{"cmd":"drop_error","reason":"secret-passkey"}"#);
        assert!(app.last_error.is_some());
        assert!(!app.last_error.unwrap().contains("secret-passkey"));
        assert!(app.service.list_downloads().is_empty());
    }

    #[test]
    fn handoff_starts_cold_links_and_queues_browser_overflow_in_the_live_view() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        // Register workers without polling either transfer or contacting any peers.
        app.runtime = Some(manual_runtime());
        assert!(app.service.set_max_concurrent(2));
        app.handle_launch_intents(vec![
            LaunchIntent::OpenHttpUrl("https://example.invalid/archive.torrent".into()),
            LaunchIntent::OpenMagnet(format!("magnet:?xt=urn:btih:{}", "ab".repeat(20))),
        ]);
        assert!(app.pending_torrent.is_none());
        assert_eq!(app.service.list_downloads()[0].kind(), DownloadKind::Http);
        assert!(app.active_cancels.contains_key(&DownloadId::new(1)));
        assert!(app.torrent_workers.contains_key(&DownloadId::new(2)));

        app.active_section = "completed".into();
        app.search_query = "old filter".into();
        let response = app.handle_handoff(HandoffCommand::Browser(NativeRequest {
            version: PROTOCOL_VERSION,
            action: "add".into(),
            url: "https://example.invalid/new?private=value".into(),
            filename: Some("browser.bin".into()),
        }));
        assert!(response.ok);
        assert_eq!(response.id, Some(3));
        let state = app.snapshot();
        assert_eq!(state.selected_id, response.id);
        assert_eq!(state.downloads[2].name, "browser.bin");
        assert_eq!(state.downloads[2].status, "Queued");
        assert_eq!(state.counts.active, 2);
        assert!(!app.snapshot_json().contains("private=value"));
    }

    #[test]
    fn handoff_skips_expired_requests_and_replies_to_live_callers() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.runtime = Some(manual_runtime());
        app.auto_fetch_artwork = false;
        let submit = |reply| {
            HandoffRequest::new(
                HandoffCommand::Open(LaunchIntent::OpenHttpUrl(
                    "https://example.invalid/retry.bin".into(),
                )),
                reply,
            )
        };

        let (reply, receiver) = tokio::sync::oneshot::channel();
        drop(receiver);
        assert!(!app.handle_live_handoff(submit(reply)));
        assert!(app.service.list_downloads().is_empty());
        assert!(!app.has_active_transfers());

        let (reply, mut receiver) = tokio::sync::oneshot::channel();
        assert!(app.handle_live_handoff(submit(reply)));
        let response = receiver.try_recv().expect("live reply");
        assert!(response.ok);
        assert_eq!(response.id, Some(1));
        assert_eq!(response.message, "queued http download");
        assert!(app.has_active_transfers());

        app.shutting_down = true;
        let (reply, mut receiver) = tokio::sync::oneshot::channel();
        assert!(!app.handle_live_handoff(submit(reply)));
        assert!(!receiver.try_recv().expect("shutdown reply").ok);
        assert_eq!(app.service.list_downloads().len(), 1);
    }

    #[test]
    fn handoff_focus_and_rejected_browser_requests_leave_the_queue_alone() {
        let mut app = artwork_app();
        app.auto_fetch_artwork = false;
        app.search_query = "one".into();
        app.last_error = Some("Earlier queue error".into());
        let (reply, mut receiver) = tokio::sync::oneshot::channel();
        assert!(app.handle_live_handoff(HandoffRequest::new(HandoffCommand::Focus, reply,)));
        let response = receiver.try_recv().expect("focus reply");
        assert!(response.ok);
        assert_eq!(response.id, None);
        assert_eq!(app.search_query, "one");
        let response = app.handle_handoff(HandoffCommand::Browser(NativeRequest {
            version: PROTOCOL_VERSION + 1,
            action: "add".into(),
            url: "https://example.invalid/new".into(),
            filename: None,
        }));
        assert!(!response.ok);
        assert_eq!(response.id, None);
        let (reply, mut receiver) = tokio::sync::oneshot::channel();
        let request = HandoffRequest::new(
            HandoffCommand::Browser(NativeRequest {
                version: PROTOCOL_VERSION,
                action: "untrusted-action".into(),
                url: "https://example.invalid/new".into(),
                filename: None,
            }),
            reply,
        );
        assert!(!app.handle_live_handoff(request));
        assert!(!receiver.try_recv().expect("browser rejection").ok);
        assert_eq!(app.last_error.as_deref(), Some("Earlier queue error"));
        assert_eq!(app.snapshot().counts.all, 2);
        assert_eq!(app.snapshot().selected_id, Some(1));
        assert_eq!(app.search_query, "one");
        assert!(!app.has_active_transfers());
    }

    #[test]
    fn startup_feedback_survives_only_the_initial_state_request() {
        let mut app = artwork_app();
        app.handle_launch_intents(vec![LaunchIntent::OpenTorrentFile(PathBuf::from(
            "/missing/startup.torrent",
        ))]);
        let error = app.last_error.clone().expect("startup rejection");
        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        assert_eq!(app.last_error.as_deref(), Some(error.as_str()));
        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        assert!(app.last_error.is_none());
    }

    #[test]
    fn empty_launch_and_user_commands_keep_normal_error_acknowledgement() {
        let mut app = artwork_app();
        app.last_error = Some("earlier error".into());
        app.handle_launch_intents(Vec::new());
        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        assert!(app.last_error.is_none());

        app.handle_launch_intents(vec![LaunchIntent::OpenTorrentFile(PathBuf::from(
            "/missing/startup.torrent",
        ))]);
        app.handle_ipc_json(r#"{"cmd":"set_search","query":"user input"}"#);
        assert_eq!(app.search_query, "user input");
        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        assert!(app.last_error.is_none());
    }

    #[test]
    fn handoff_previews_local_files_and_preserves_an_unconfirmed_selection() {
        let path =
            std::env::temp_dir().join(format!("biotorrent-handoff-{}.torrent", std::process::id()));
        let other = path.with_extension("other.torrent");
        std::fs::write(
            &path,
            make_synthetic_multifile_torrent("sample", &[("data.bin", 64)]),
        )
        .expect("fixture");
        std::fs::write(
            &other,
            make_synthetic_multifile_torrent("another", &[("other.bin", 128)]),
        )
        .expect("second fixture");
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let open = |path| HandoffCommand::Open(LaunchIntent::OpenTorrentFile(path));
        let response = app.handle_handoff(open(path.clone()));
        assert!(response.ok);
        assert_eq!(response.id, None);
        let original = app.snapshot().pending_torrent.expect("first preview");
        assert_eq!(original.name, "sample");
        std::fs::remove_file(&path).expect("remove fixture");

        // Browse results and native drops can arrive after the handoff opened a preview.
        app.open_torrent_preview(&other);
        assert_eq!(app.pending_torrent.as_ref(), Some(&original));
        let rejected = app.handle_handoff(open(other.clone()));
        assert!(!rejected.ok);
        assert!(rejected.message.contains("preview"));
        assert_eq!(app.pending_torrent.as_ref(), Some(&original));
        app.apply_command(DesktopCommand::CancelPendingTorrent);
        app.open_torrent_preview(&other);
        assert_eq!(app.snapshot().pending_torrent.unwrap().name, "another");
        app.apply_command(DesktopCommand::CancelPendingTorrent);
        app.handle_launch_intents(vec![LaunchIntent::OpenTorrentFile(path)]);
        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|s| s.contains("read"))
        );
        std::fs::write(&other, b"invalid").expect("invalid fixture");
        let invalid = app.handle_handoff(open(other.clone()));
        assert!(!invalid.ok);
        assert!(invalid.message.contains("torrent"));
        std::fs::remove_file(other).expect("remove second fixture");
        assert!(app.pending_torrent.is_none());
        assert!(app.service.list_downloads().is_empty());
        assert!(!app.has_active_transfers());
    }

    #[test]
    fn torrent_preview_and_per_file_selection_work_end_to_end() {
        let dir = std::env::temp_dir().join(format!("biotorrent-webview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("preview.torrent");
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
        app.os_paths.data_dir = dir.join("profile");
        app.runtime = Some(manual_runtime());
        app.open_torrent_preview(&path);
        assert!(app.pending_torrent.is_some());

        app.confirm_pending_torrent(&[0]);
        let id = app.service.list_downloads()[0].id();
        app.pause_one(id);
        app.finish_torrent_worker(id);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(2048));
        assert_eq!(app.snapshot().downloads[0].full_bytes, Some(6144));

        app.toggle_torrent_file(id, 1, true);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(6144));

        app.set_all_torrent_files(id, false);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(0));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn torrent_file_edits_wait_for_a_starting_worker_to_register_its_handle() {
        use crate::adapters::persistence::SqliteStore;

        let dir = std::env::temp_dir().join(format!("biotorrent-start-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fixture directory");
        let path = dir.join("season.torrent");
        std::fs::write(
            &path,
            make_synthetic_multifile_torrent("Season", &[("one", 8), ("two", 8)]),
        )
        .expect("fixture");
        let store = SqliteStore::open(&dir.join("downloads.db")).expect("database");
        let mut app = DesktopApp::new(AppService::new(store));
        app.auto_fetch_artwork = false;
        app.os_paths.data_dir = dir.join("profile");
        let runtime = manual_runtime();
        let adapter = runtime
            .block_on(TorrentAdapter::new(dir.clone(), true))
            .expect("offline session");
        app.runtime = Some(runtime);
        app.open_torrent_preview(&path);
        app.confirm_pending_torrent(&[0]);
        let id = app.service.list_downloads()[0].id();
        assert!(app.torrent_workers.contains_key(&id));

        // The worker has captured [0] but has not run yet.
        app.toggle_torrent_file(id, 1, true);
        assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(8));
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("verification"))
        );
        assert!(app.torrent_adapter.set(adapter).is_ok());
        app.set_all_torrent_files(id, false);
        assert_eq!(app.service.list_downloads()[0].bytes_total(), Some(8));
        assert_eq!(
            app.service.load_torrent_selection(id).expect("selection"),
            Some(vec![0])
        );

        app.pause_one(id);
        app.finish_torrent_worker(id);
        app.toggle_torrent_file(id, 1, true);
        assert_eq!(
            app.service.load_torrent_selection(id).expect("selection"),
            Some(vec![0, 1])
        );
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_file_edits_during_verification_preserve_the_desktop_and_saved_selection() {
        use crate::adapters::persistence::SqliteStore;

        let dir = std::env::temp_dir().join(format!("biotorrent-check-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fixture directory");
        let path = dir.join("season.torrent");
        std::fs::write(
            &path,
            make_synthetic_multifile_torrent("Season", &[("one", 8), ("two", 8)]),
        )
        .expect("fixture");
        let store = SqliteStore::open(&dir.join("downloads.db")).expect("database");
        let mut service = AppService::new(store);
        let id = service.add_torrent_file_download(&path).expect("add");
        service.save_torrent_selection(id, &[0]);
        service.update_download_total(id, Some(8));
        service.start_download(id).expect("start");
        let mut app = DesktopApp::new(service);
        let runtime = manual_runtime();
        let adapter = runtime.block_on(async {
            let adapter = TorrentAdapter::new(dir.clone(), true)
                .await
                .expect("offline session");
            adapter
                .add_torrent_file(id, &path, Some(vec![0]))
                .await
                .expect("torrent");
            adapter
        });
        assert!(app.torrent_adapter.set(adapter.clone()).is_ok());
        assert!(adapter.stats_snapshot(id).expect("managed").is_checking);
        let check_selection = |app: &DesktopApp<SqliteStore>| {
            let snap = app.snapshot();
            assert_eq!(snap.downloads[0].selected_bytes, Some(8));
            assert_eq!(app.service.list_downloads()[0].bytes_total(), Some(8));
            assert_eq!(
                app.service.load_torrent_selection(id).expect("selection"),
                Some(vec![0])
            );
            assert!(
                snap.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("verification"))
            );
        };
        app.toggle_torrent_file(id, 1, true);
        check_selection(&app);
        runtime.block_on(adapter.pause(id)).expect("pause check");
        app.pause_one(id);
        assert_eq!(
            app.service.list_downloads()[0].status(),
            DownloadStatus::Paused
        );
        assert!(adapter.stats_snapshot(id).expect("managed").is_checking);
        app.set_all_torrent_files(id, false);
        check_selection(&app);
        app.last_error = None;
        app.toggle_torrent_file(id, 1, true);
        check_selection(&app);

        app.runtime = Some(runtime);
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        let runtime = app.runtime.take().expect("runtime");
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while adapter.stats_snapshot(id).expect("managed").is_checking {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("desktop worker resumed verification");
        });
        assert!(!dir.join("two").exists());
        app.pause_one(id);
        let worker = app.torrent_workers.remove(&id).expect("resumed worker");
        runtime
            .block_on(worker.task)
            .expect("worker joined")
            .expect("paused");
        runtime.block_on(adapter.remove(id, false)).expect("remove");
        drop(app);
        drop(runtime);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn network_policy_and_speed_history_enforce_invariants() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.apply_network_policy(
            true,
            String::from("wg0"),
            Some(String::from("http://127.0.0.1:8080")),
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
    fn lifecycle_vpn_loss_cancels_live_http_and_requires_explicit_resume_after_recovery() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let vpn_up = || {
            vec![NetworkInterfaceInfo {
                name: "wg-test".into(),
                is_up: true,
                is_vpn_like: true,
            }]
        };
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let dir = std::env::temp_dir().join(format!("biotorrent-vpn-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fresh fixture");
        app.save_dir = dir.to_string_lossy().into_owned();
        app.auto_fetch_artwork = false;
        app.interface_probe = vpn_up;
        app.apply_network_policy(true, "wg-test".into(), None, true);
        let runtime = app.runtime.as_ref().expect("runtime").handle().clone();
        let listener = runtime
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let url = format!("http://{}/vpn.bin", listener.local_addr().expect("address"));
        let receive_request = || {
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    let (mut socket, _) = listener.accept().await.expect("accept");
                    let mut request = [0; 4096];
                    let mut len = 0;
                    while !request[..len].windows(4).any(|end| end == b"\r\n\r\n") {
                        let n = socket.read(&mut request[len..]).await.expect("headers");
                        assert_ne!(n, 0, "truncated or oversized request");
                        len += n;
                    }
                    assert!(request[..len].starts_with(b"GET /vpn.bin HTTP/1.1\r\n"));
                    socket
                })
                .await
                .expect("HTTP worker should reach loopback")
            })
        };
        app.submit_download(&url, "http");
        let first = receive_request();
        assert_eq!(app.snapshot().counts.active, 1);
        // Keep the peer open to ensure the kill-switch is what interrupts the request.
        app.interface_probe = Vec::new;
        app.last_kill_switch_check = Instant::now() - Duration::from_secs(4);
        assert!(app.tick_background());
        tick_until(&mut app, |app| !app.has_active_transfers());
        drop(first);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("wg-test"))
        );
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert!(!app.has_active_transfers());
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("wg-test"))
        );

        app.interface_probe = vpn_up;
        app.tick_background();
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(app.service.network_policy().kill_switch_enabled);
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        let mut second = receive_request();
        runtime
            .block_on(
                second.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                ),
            )
            .expect("send body");
        drop(second);
        tick_until(&mut app, |app| !app.has_active_transfers());
        assert_eq!(app.snapshot().counts.completed, 1);
        assert_eq!(
            std::fs::read(dir.join("vpn.bin")).expect("saved file"),
            b"ok"
        );
        app.shutdown();
        std::fs::remove_dir_all(dir).expect("cleanup");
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

    #[test]
    fn compute_smooth_torrent_bytes_advances_between_piece_boundaries() {
        // Mid-piece download: verified is still 2 MiB, fetched is 2.4 MiB -> display 2.4 MiB.
        assert_eq!(
            compute_smooth_torrent_bytes(0, 2_400_000, 2_097_152, 10_000_000, false, false),
            2_400_000
        );
        // Clamps strictly below bytes_total until finished.
        assert_eq!(
            compute_smooth_torrent_bytes(0, 10_500_000, 9_000_000, 10_000_000, false, false),
            9_999_999
        );
        // Checking always reports exact verified bytes.
        assert_eq!(
            compute_smooth_torrent_bytes(0, 5_000_000, 4_000_000, 10_000_000, true, false),
            4_000_000
        );
        // Finished reports exact total.
        assert_eq!(
            compute_smooth_torrent_bytes(0, 9_900_000, 10_000_000, 10_000_000, false, true),
            10_000_000
        );
    }

    #[test]
    fn set_download_and_upload_limits_update_snapshot() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.handle_ipc_json(r#"{"cmd":"set_rate_limit","bytes_per_sec":1048576}"#);
        app.handle_ipc_json(r#"{"cmd":"set_upload_limit","bytes_per_sec":262144}"#);
        let snap = app.snapshot();
        assert_eq!(snap.rate_limit_bps, Some(1_048_576));
        assert_eq!(snap.upload_limit_bps, Some(262_144));

        app.handle_ipc_json(r#"{"cmd":"set_upload_limit","bytes_per_sec":null}"#);
        assert_eq!(app.snapshot().upload_limit_bps, None);
    }

    #[test]
    fn save_tmdb_token_marks_configured_without_leaking_secret_in_snapshot() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        assert!(!app.snapshot().tmdb_configured);

        app.handle_ipc_json(r#"{"cmd":"save_tmdb_token","token":"synthetic-secret-value-123"}"#);
        assert!(app.snapshot().tmdb_configured);
        assert!(!app.snapshot_json().contains("synthetic-secret-value-123"));

        app.handle_ipc_json(r#"{"cmd":"save_tmdb_token","token":""}"#);
        assert!(!app.snapshot().tmdb_configured);
    }

    #[test]
    fn unskipping_file_on_completed_torrent_reopens_and_recalculates_progress() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_torrent_file_download(Path::new("season.torrent"))
            .expect("add torrent");
        app.service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: PathBuf::from("/tmp/Lost"),
            bytes_total: 1000,
            downloaded_delta: 0,
        });
        app.torrent_files.insert(
            id,
            vec![
                TorrentFileEntry {
                    index: 0,
                    relative_path: String::from("ep1.mkv"),
                    length_bytes: 1000,
                    selected: true,
                },
                TorrentFileEntry {
                    index: 1,
                    relative_path: String::from("ep2.mkv"),
                    length_bytes: 1000,
                    selected: false,
                },
            ],
        );
        app.torrent_file_progress.insert(id, vec![1000, 0]);

        app.toggle_torrent_file(id, 1, true);

        let dl = app
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .expect("download exists");
        assert_ne!(dl.status(), DownloadStatus::Completed);
        assert_eq!(dl.bytes_done(), 1000);
        assert_eq!(dl.bytes_total(), Some(2000));
        let card = app.build_card_dto(dl);
        assert!((card.progress_percent - 50.0).abs() < 0.1);
    }

    #[test]
    fn save_connection_config_updates_snapshot_with_safe_defaults() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let def = app.snapshot().connection_config;
        assert_eq!(def.http_connections, 4);
        assert!(!def.enable_upnp);
        assert!(!def.allow_upload_and_seeding);

        app.handle_ipc_json(
            r#"{"cmd":"save_connection_config","http_connections":6,"listen_port":55000,"enable_upnp":true,"enable_utp":true,"peer_limit":200,"allow_upload_and_seeding":true}"#,
        );
        let updated = app.snapshot().connection_config;
        assert_eq!(updated.http_connections, 6);
        assert_eq!(updated.listen_port, 55000);
        assert!(updated.enable_upnp);
        assert!(updated.allow_upload_and_seeding);
        assert_eq!(updated.peer_limit, 200);
    }

    #[test]
    fn webview_data_dir_resolves_inside_writable_app_data_dir() {
        let paths = AppPaths::resolve();
        let dir = webview_data_dir(&paths);
        assert_eq!(dir.file_name().and_then(|s| s.to_str()), Some("webview"));
        assert_eq!(dir.parent(), Some(paths.data_dir.as_path()));
    }

    fn artwork_app() -> DesktopApp<InMemoryStore> {
        let mut service = AppService::new(InMemoryStore::new());
        for name in ["one", "two"] {
            service
                .add_download(name, DownloadKind::Http)
                .expect("download");
        }
        DesktopApp::new(service)
    }

    fn artwork_search(
        app: &mut DesktopApp<InMemoryStore>,
        id: u64,
        query: &str,
        title: &str,
    ) -> ArtworkSearchResult {
        let picker = app.artwork_picker.insert(ArtworkPicker::new(
            DownloadId::new(id),
            query.into(),
            "movie".into(),
        ));
        ArtworkSearchResult {
            request: Arc::clone(&picker.request),
            candidates: vec![ArtworkCandidate {
                title: title.into(),
                year: None,
                source: "fixture".into(),
                image_url: "https://example.invalid/cover.png".into(),
            }],
        }
    }

    fn app_with_proxy() -> DesktopApp<InMemoryStore> {
        let mut service = AppService::new(InMemoryStore::new());
        service
            .set_network_policy(NetworkPolicy {
                proxy_url: Some(String::from("http://127.0.0.1:8080")),
                ..NetworkPolicy::default()
            })
            .expect("valid proxy");
        DesktopApp::new(service)
    }

    #[test]
    fn save_network_policy_preserves_proxy_when_omitted_or_null() {
        let mut app = app_with_proxy();
        for (command, interface) in [
            (
                r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"wg0","disable_dht_on_proxy":true}"#,
                "wg0",
            ),
            (
                r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"wg1","proxy_url":null,"disable_dht_on_proxy":true}"#,
                "wg1",
            ),
        ] {
            app.handle_ipc_json(command);
            assert_eq!(app.last_error, None);
            let policy = app.service.network_policy();
            assert_eq!(policy.required_interface.as_deref(), Some(interface));
            assert_eq!(policy.proxy_url.as_deref(), Some("http://127.0.0.1:8080"));
        }
    }

    #[test]
    fn artwork_search_stays_closed_after_late_results() {
        let mut app = artwork_app();
        let late = artwork_search(&mut app, 1, "one", "late");
        app.handle_ipc_json(r#"{"cmd":"close_artwork_picker"}"#);
        assert!(!app.apply_artwork_candidates(late));
        assert!(app.snapshot().artwork_picker.is_none());
    }

    #[test]
    fn artwork_search_rejects_an_earlier_identical_request_while_loading() {
        let mut app = artwork_app();
        let first = artwork_search(&mut app, 1, "one", "old");
        let second = artwork_search(&mut app, 1, "one", "new");
        assert!(!app.apply_artwork_candidates(first));
        assert!(app.snapshot().artwork_picker.unwrap().loading);
        assert!(app.apply_artwork_candidates(second));
        let picker = app.snapshot().artwork_picker.unwrap();
        assert!(!picker.loading);
        assert_eq!(picker.candidates[0].title, "new");
    }

    #[test]
    fn artwork_search_preserves_newer_results_for_another_download() {
        let mut app = artwork_app();
        let first = artwork_search(&mut app, 1, "one", "old");
        let second = artwork_search(&mut app, 2, "two", "new");
        assert!(app.apply_artwork_candidates(second));
        assert!(!app.apply_artwork_candidates(first));
        let picker = app.snapshot().artwork_picker.unwrap();
        assert_eq!(picker.download_id, 2);
        assert_eq!(picker.query, "two");
        assert_eq!(picker.candidates[0].title, "new");
    }

    #[test]
    fn artwork_search_expires_on_selection_change_even_if_the_user_switches_back() {
        let mut app = artwork_app();
        let late = artwork_search(&mut app, 1, "one", "late");
        app.handle_ipc_json(r#"{"cmd":"select","id":2}"#);
        assert_eq!(app.snapshot().selected_id, Some(2));
        assert!(app.snapshot().artwork_picker.is_none());

        app.handle_ipc_json(r#"{"cmd":"select","id":1}"#);
        assert!(!app.apply_local_artwork(&late.request, Path::new("")));
        assert!(!app.apply_artwork_candidates(late));
        assert!(app.snapshot().artwork_picker.is_none());
    }

    #[test]
    fn artwork_search_keeps_input_when_selection_does_not_change() {
        let mut app = artwork_app();
        let current = artwork_search(&mut app, 1, "edited title", "match");
        app.handle_ipc_json(r#"{"cmd":"select","id":1}"#);
        app.handle_ipc_json(r#"{"cmd":"select","id":99}"#);
        assert!(app.last_error.is_some());
        app.submit_download("invalid URL", "http");
        assert_eq!(app.snapshot().selected_id, Some(1));
        assert!(app.apply_artwork_candidates(current));
        assert_eq!(app.snapshot().artwork_picker.unwrap().query, "edited title");
    }

    fn artwork_app_with_full_queue() -> DesktopApp<InMemoryStore> {
        let mut app = artwork_app();
        app.auto_fetch_artwork = false;
        // Occupy the only slot without a worker so newly added downloads stay offline.
        assert!(app.service.set_max_concurrent(1));
        let active = DownloadId::new(1);
        app.service.start_download(active).expect("start");
        app
    }

    #[test]
    fn artwork_search_closes_when_an_added_download_becomes_selected() {
        let mut app = artwork_app_with_full_queue();
        let late = artwork_search(&mut app, 1, "one", "late");
        app.submit_download("https://example.invalid/three", "http");
        assert_eq!(app.snapshot().selected_id, Some(3));
        assert!(app.snapshot().artwork_picker.is_none());
        assert!(!app.apply_artwork_candidates(late));
    }

    #[test]
    fn artwork_search_survives_rejected_torrent_selection_until_confirmation() {
        let dir =
            std::env::temp_dir().join(format!("biotorrent-artwork-sel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("three.torrent");
        std::fs::write(
            &path,
            make_synthetic_multifile_torrent("three", &[("sample", 1)]),
        )
        .expect("write torrent");
        let mut app = artwork_app_with_full_queue();
        app.os_paths.data_dir = dir.join("profile");
        let late = artwork_search(&mut app, 1, "edited title", "late");
        app.pending_torrent = Some(PendingTorrentDto {
            path: path.to_string_lossy().into_owned(),
            name: "three".into(),
            info_hash: "11".repeat(20),
            total_bytes: 1,
            files: vec![TorrentFileDto {
                index: 0,
                relative_path: "sample".into(),
                length_bytes: 1,
                done_bytes: 0,
                selected: true,
                progress_percent: 0.0,
                state: "selected".into(),
            }],
        });
        app.confirm_pending_torrent(&[]);
        assert_eq!(app.snapshot().selected_id, Some(1));
        assert_eq!(app.snapshot().artwork_picker.unwrap().query, "edited title");

        app.confirm_pending_torrent(&[0]);
        assert_eq!(app.snapshot().selected_id, Some(3));
        assert!(app.snapshot().artwork_picker.is_none());
        assert!(!app.apply_artwork_candidates(late));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn artwork_search_closes_only_when_its_download_is_removed() {
        let mut app = artwork_app();
        let result = artwork_search(&mut app, 1, "one", "late");
        app.remove_download(DownloadId::new(2), false);
        assert!(app.snapshot().artwork_picker.unwrap().loading);
        app.remove_download(DownloadId::new(1), false);
        assert!(app.snapshot().artwork_picker.is_none());
        assert!(!app.apply_artwork_candidates(result));
        app.handle_ipc_json(r#"{"cmd":"search_artwork","id":1,"query":"one","category":"movie"}"#);
        assert!(app.last_error.is_some());
        assert!(app.snapshot().artwork_picker.is_none());
    }

    #[test]
    fn artwork_search_aborts_superseded_worker_even_if_new_search_is_unavailable() {
        use std::sync::mpsc::{RecvTimeoutError, sync_channel};

        let mut app = artwork_app();
        let late = artwork_search(&mut app, 1, "one", "late");
        let (tx, rx) = sync_channel::<()>(1);
        let task = app.runtime.as_ref().unwrap().spawn(async move {
            let _guard = tx;
            std::future::pending().await
        });
        app.artwork_picker.as_mut().unwrap().search = Some(task);

        // No event loop is installed in a headless controller.
        app.handle_ipc_json(
            r#"{"cmd":"search_artwork","id":2,"query":"  two  ","category":"game"}"#,
        );
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Err(RecvTimeoutError::Disconnected)
        );
        assert!(!app.apply_artwork_candidates(late));
        let picker = app.snapshot().artwork_picker.unwrap();
        assert_eq!(picker.download_id, 2);
        assert_eq!(picker.query, "two");
        assert_eq!(picker.category, "game");
        assert!(!picker.loading);
        assert!(app.last_error.is_some());
    }

    #[test]
    fn artwork_search_ignores_local_selection_from_a_closed_picker() {
        let mut app = artwork_app();
        let old = artwork_search(&mut app, 1, "one", "old");
        app.handle_ipc_json(r#"{"cmd":"close_artwork_picker"}"#);
        let new = artwork_search(&mut app, 1, "one", "new");
        assert!(!app.apply_local_artwork(&old.request, Path::new("")));
        assert!(app.last_error.is_none());
        assert!(app.apply_artwork_candidates(new));
    }

    #[test]
    fn artwork_search_accepts_empty_results_only_once() {
        let mut app = artwork_app();
        let duplicate = artwork_search(&mut app, 1, "one", "late");
        let empty = ArtworkSearchResult {
            request: Arc::clone(&duplicate.request),
            candidates: Vec::new(),
        };
        assert!(app.apply_artwork_candidates(empty));
        assert!(!app.apply_artwork_candidates(duplicate));
        let picker = app.snapshot().artwork_picker.unwrap();
        assert!(!picker.loading);
        assert!(picker.candidates.is_empty());
    }

    #[test]
    fn save_network_policy_replaces_and_explicitly_clears_proxy() {
        let mut app = app_with_proxy();
        app.handle_ipc_json(
            r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"  http://127.0.0.1:9090  ","disable_dht_on_proxy":true}"#,
        );
        assert_eq!(app.last_error, None);
        assert_eq!(
            app.service.network_policy().proxy_url.as_deref(),
            Some("http://127.0.0.1:9090")
        );
        app.handle_ipc_json(
            r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"","disable_dht_on_proxy":true}"#,
        );
        assert_eq!(app.last_error, None);
        assert_eq!(app.service.network_policy().proxy_url, None);
    }

    #[test]
    fn save_network_policy_rejects_invalid_proxy_replacements_atomically() {
        let mut app = app_with_proxy();
        let original = app.service.network_policy().clone();
        for proxy in [
            "ftp://127.0.0.1:21",
            "http://user:pass@127.0.0.1:8080",
            "socks5://***:***@127.0.0.1:1080",
        ] {
            app.handle_ipc_json(&format!(
                r#"{{"cmd":"save_network_policy","kill_switch_enabled":true,"required_interface":"wg0","proxy_url":"{proxy}","disable_dht_on_proxy":true}}"#
            ));
            assert!(
                app.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("proxy"))
            );
            assert_eq!(app.service.network_policy(), &original);
        }
    }

    #[test]
    fn save_network_policy_preserves_live_tmdb_token_on_artwork_resolver() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.handle_ipc_json(r#"{"cmd":"save_tmdb_token","token":"synthetic-tmdb-token"}"#);
        assert!(
            app.artwork_resolver
                .as_ref()
                .expect("resolver")
                .has_tmdb_token()
        );

        app.handle_ipc_json(
            r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"","disable_dht_on_proxy":true}"#,
        );
        assert!(
            app.artwork_resolver
                .as_ref()
                .expect("resolver after policy save")
                .has_tmdb_token(),
            "saving network policy must not drop the configured TMDB token from the live resolver"
        );
        assert!(
            app.artwork_shared
                .lock()
                .expect("lock")
                .resolver
                .as_ref()
                .expect("shared resolver")
                .has_tmdb_token(),
            "shared artwork lookup resolver must also retain the configured TMDB token"
        );

        app.handle_ipc_json(
            r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"http://127.0.0.1:8080","disable_dht_on_proxy":true}"#,
        );
        assert!(
            app.artwork_resolver
                .as_ref()
                .expect("resolver after proxy save")
                .has_tmdb_token(),
            "saving network policy with a proxy must still retain the configured TMDB token"
        );
    }

    fn pending_http_output(tag: &str) -> (DesktopApp<InMemoryStore>, DownloadId, PathBuf) {
        let dir = std::env::temp_dir().join(format!("biotorrent-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp");
        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_http_download("http://127.0.0.1/test.bin", None)
            .expect("add");
        service.start_download_in_dir(id, &dir).expect("start");
        let part = service.list_downloads()[0]
            .http_output()
            .expect("part")
            .to_path_buf();
        let mut app = DesktopApp::new(service);
        // Keep any unexpected restart from touching the network during the race.
        app.runtime = Some(manual_runtime());
        app.active_cancels.insert(id, watch::channel(false).0);
        (app, id, part)
    }

    #[test]
    fn http_output_delete_supersedes_pending_restart_and_can_be_cancelled_by_keep() {
        let (mut app, id, part) = pending_http_output("delete-keep");
        std::fs::write(&part, b"partial").expect("part");
        app.pause_one(id);
        app.start_task(id);
        app.remove_download(id, true);
        app.resume_all_paused();
        app.start_task(id);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(app.active_cancels.is_empty());
        assert!(!app.pending_manual_starts.contains(&id));
        app.remove_download(id, false);
        assert!(app.service.list_downloads().is_empty());
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 7,
                downloaded_delta: 7,
                resume_meta: HttpResumeMeta::default(),
            })
            .expect("worker paused after keep");
        app.tick_background();
        assert!(!app.has_active_transfers());
        assert!(app.last_error.is_none(), "{:?}", app.last_error);
        assert!(!app.resume_meta.contains_key(&id));
        assert_eq!(app.service.quota().total_bytes(), 7);
        assert_eq!(std::fs::read(&part).expect("kept"), b"partial");
        std::fs::remove_dir_all(part.parent().expect("dir")).expect("cleanup");
    }

    #[test]
    fn http_output_removed_worker_progress_still_triggers_quota_enforcement() {
        let (mut app, id, part) = pending_http_output("keep-quota");
        app.update_quota_policy(Some(5), true);
        app.remove_download(id, false);
        let other = app
            .service
            .add_download("other", DownloadKind::Http)
            .expect("add");
        app.service.start_download(other).expect("start");
        app.event_tx
            .try_send(TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 7,
                bytes_total: Some(10),
                speed_bytes_per_sec: 1,
                downloaded_delta: 7,
                is_checking: false,
            }))
            .expect("in-flight progress");
        assert!(app.tick_background());
        assert_eq!(app.service.quota().total_bytes(), 7);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(app.has_active_transfers());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }

    #[test]
    fn http_output_failed_flush_reports_once_and_keeps_the_paused_checkpoint() {
        for quota_limit in [None, Some(4)] {
            let (mut app, id, part) = pending_http_output("pause-flush-failure");
            app.update_quota_policy(quota_limit, true);
            let progress = |bytes_done, downloaded_delta| {
                TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done,
                    bytes_total: Some(80),
                    speed_bytes_per_sec: 100,
                    downloaded_delta,
                    is_checking: false,
                })
            };
            assert!(app.service.apply_transfer_event(&progress(7, 0)));
            app.pause_one(id);
            let checkpoint = app.service.list_downloads()[0].clone();
            assert_eq!(checkpoint.status(), DownloadStatus::Paused);
            assert_eq!(checkpoint.bytes_done(), 7);

            app.event_tx
                .try_send(progress(11, 4))
                .expect("in-flight progress");
            let failure = TransferEvent::Failed {
                id,
                error: String::from("failed to flush HTTP partial"),
                downloaded_delta: 0,
            };
            app.event_tx
                .try_send(failure.clone())
                .expect("failed flush");
            assert!(app.tick_background());
            assert!(!app.has_active_transfers());
            assert_eq!(app.service.quota().total_bytes(), 4);
            assert_eq!(app.service.list_downloads()[0], checkpoint);
            let message = app.snapshot().last_error.expect("worker error");
            assert_eq!(message.matches("failed to flush HTTP partial").count(), 1);
            assert_eq!(
                message.contains("Monthly quota reached"),
                quota_limit.is_some()
            );

            app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
            app.event_tx.try_send(failure).expect("duplicate failure");
            assert!(!app.drain_transfer_events());
            assert_eq!(app.service.list_downloads()[0], checkpoint);
            assert!(app.last_error.is_none());
            std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
        }
    }

    #[test]
    fn http_output_resume_waits_for_flush_and_consumes_cached_validators() {
        let (mut app, id, part) = pending_http_output("restart-flush");
        app.pause_one(id);
        app.resume_all_paused();
        app.start_task(id);
        assert!(app.active_cancels.is_empty());
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 7,
                downloaded_delta: 7,
                resume_meta: HttpResumeMeta {
                    etag: Some(String::from("v1")),
                    ..HttpResumeMeta::default()
                },
            })
            .expect("acknowledge");
        assert!(app.tick_background());
        assert!(app.active_cancels.contains_key(&id));
        assert_eq!(app.service.list_downloads()[0].bytes_done(), 7);
        assert!(!app.resume_meta.contains_key(&id));
        assert!(app.last_error.is_none());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }

    #[test]
    fn http_output_restore_only_caches_validators_for_owned_partials() {
        use crate::adapters::persistence::SqliteStore;
        let dir = std::env::temp_dir().join(format!("biotorrent-restore-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("directory");
        let db = dir.join("resume.db");
        let mut service = AppService::new(SqliteStore::open(&db).expect("open"));
        let meta = HttpResumeMeta {
            etag: Some(String::from("v1")),
            ..HttpResumeMeta::default()
        };
        let owned = service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("owned");
        let legacy = service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("legacy");
        service.start_download_in_dir(owned, &dir).expect("start");
        for id in [owned, legacy] {
            service.pause_download(id).expect("pause");
            service.save_resume_meta(id, &meta);
        }
        drop(service);
        let service = AppService::new(SqliteStore::open(&db).expect("restore"));
        let (_, restored, _, error) = restore_persisted_metadata(&service);
        assert!(error.is_none());
        assert_eq!(restored, HashMap::from([(owned, meta)]));
        drop(service);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_deferred_cleanup_failure_keeps_the_row_retryable() {
        let (mut app, id, part) = pending_http_output("delete-retry");
        std::fs::create_dir(&part).expect("directory blocks file deletion");
        app.remove_download(id, true);
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 0,
                downloaded_delta: 0,
                resume_meta: HttpResumeMeta {
                    etag: Some(String::from("latest")),
                    ..HttpResumeMeta::default()
                },
            })
            .expect("pause");
        app.tick_background();
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(app.last_error.is_some());
        assert!(!app.has_active_transfers());
        assert_eq!(
            app.resume_meta
                .get(&id)
                .and_then(|meta| meta.etag.as_deref()),
            Some("latest")
        );
        std::fs::remove_dir(&part).expect("clear obstruction");
        app.remove_download(id, true);
        assert!(app.service.list_downloads().is_empty());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }

    #[test]
    fn http_output_failed_worker_releases_stopped_partial_for_deletion() {
        let (mut app, id, part) = pending_http_output("delete-failed");
        std::fs::write(&part, b"partial").expect("part");
        app.stop_one(id);
        app.remove_download(id, true);
        assert!(part.exists());
        app.event_tx
            .try_send(TransferEvent::Failed {
                id,
                error: String::from("worker failed"),
                downloaded_delta: 0,
            })
            .expect("terminal failure");
        app.tick_background();
        assert!(!app.has_active_transfers());
        assert!(app.service.list_downloads().is_empty());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }

    #[test]
    fn http_output_shutdown_drains_pending_delete() {
        let (mut app, id, part) = pending_http_output("delete-shutdown");
        std::fs::write(&part, b"partial").expect("part");
        app.remove_download(id, true);
        let events = app.event_tx.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            events
                .try_send(TransferEvent::Paused {
                    id,
                    bytes_done: 7,
                    downloaded_delta: 7,
                    resume_meta: HttpResumeMeta::default(),
                })
                .expect("terminal event");
        });
        app.shutdown();
        worker.join().expect("worker");
        assert!(!app.has_active_transfers());
        assert!(app.service.list_downloads().is_empty());
        assert!(app.last_error.is_none());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }

    #[test]
    fn http_output_setup_failure_never_waits_for_an_unspawned_worker() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_http_download("http://127.0.0.1/blocked", None)
            .expect("add");
        app.apply_network_policy(
            false,
            String::new(),
            Some(String::from("socks5://127.0.0.1:1080")),
            true,
        );
        for _ in 0..2 {
            app.start_task(id);
            assert_eq!(app.snapshot().counts.paused, 1);
            assert!(
                app.last_error
                    .as_deref()
                    .is_some_and(|err| err.contains("proxy"))
            );
            assert!(!app.has_active_transfers());
        }
    }

    #[test]
    fn http_output_delete_waits_for_the_last_segment_checkpoint() {
        let (mut app, id, part) = pending_http_output("segment-close");
        std::fs::write(&part, b"partial").expect("part");
        app.remove_download(id, true);
        assert!(app.has_active_transfers());
        assert!(part.exists());
        let sidecar = part.with_extension("part.segs");
        std::fs::write(&sidecar, b"checkpoint").expect("last write");
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 7,
                downloaded_delta: 7,
                resume_meta: HttpResumeMeta::default(),
            })
            .expect("pause");
        app.tick_background();
        assert!(!app.has_active_transfers());
        assert!(app.service.list_downloads().is_empty());
        assert!(!part.exists() && !sidecar.exists());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }

    #[test]
    fn http_output_preserves_replacement_before_completion_is_processed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("biotorrent-replaced-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("directory");
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.save_dir = dir.to_str().expect("path").to_owned();
        let listener = app
            .runtime
            .as_ref()
            .expect("runtime")
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let addr = listener.local_addr().expect("address");
        let id = app
            .service
            .add_http_download(&format!("http://{addr}/test.bin"), None)
            .expect("add");
        app.start_task(id);
        app.runtime.as_ref().expect("runtime").block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = [0; 1024];
                assert!(socket.read(&mut request).await.expect("read request") > 0);
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nold",
                    )
                    .await
                    .expect("respond");
                // The worker drops its receiver after queuing the terminal event.
                app.active_cancels[&id].closed().await;
            })
            .await
            .expect("worker finished");
        });

        let path = dir.join("test.bin");
        assert_eq!(std::fs::read(&path).expect("promoted file"), b"old");
        std::fs::rename(&path, dir.join("moved.bin")).expect("move output");
        std::fs::write(&path, b"new").expect("replacement");
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open replacement")
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(946_684_800))
            .expect("distinct timestamp even on coarse filesystems");

        app.tick_background();
        assert_eq!(app.snapshot().counts.completed, 1);
        app.remove_download(id, true);
        let replacement = std::fs::read(&path);
        std::fs::remove_dir_all(dir).expect("cleanup");
        assert_eq!(replacement.expect("replacement must survive"), b"new");
        assert_eq!(app.snapshot().counts.completed, 1);
        assert!(app.last_error.is_some());
    }

    #[test]
    fn http_output_delete_handles_promotion_just_before_cancellation() {
        for action in ["remove", "pause", "stop"] {
            let (mut app, id, part) = pending_http_output(action);
            let dir = part.parent().expect("dir");
            let final_path = dir.join("test (1).bin");
            std::fs::write(&final_path, b"data").expect("final");
            app.event_tx
                .try_send(TransferEvent::Completed {
                    id,
                    http_file_identity: crate::application::LocalFileCleaner::file_identity(
                        &final_path,
                        4,
                    )
                    .expect("fixture identity"),
                    final_path: final_path.clone(),
                    bytes_total: 4,
                    downloaded_delta: 4,
                })
                .expect("completion");
            match action {
                "pause" => {
                    app.pause_one(id);
                    app.start_task(id);
                }
                "stop" => app.stop_one(id),
                _ => app.remove_download(id, true),
            }
            app.tick_background();
            assert!(app.last_error.is_none(), "{:?}", app.last_error);
            assert!(!app.has_active_transfers());
            if action != "remove" {
                assert_eq!(
                    app.service.list_downloads()[0].http_output(),
                    Some(final_path.as_path())
                );
                app.remove_download(id, true);
            }
            assert!(app.service.list_downloads().is_empty());
            assert!(!final_path.exists(), "{action}");
            std::fs::remove_dir(dir).expect("empty directory");
        }
    }

    #[test]
    fn desktop_app_remove_delete_files_cleans_http_part_and_sidecar() {
        let dir = std::env::temp_dir().join(format!(
            "biotorrent-gui-delete-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");

        let mut service = AppService::new(InMemoryStore::new());
        for _ in 0..2 {
            let id = service
                .add_http_download("https://example.com/shared.bin", None)
                .expect("add");
            service.start_download_in_dir(id, &dir).expect("start");
            service.pause_download(id).expect("pause");
        }
        let del_part = service.list_downloads()[0]
            .http_output()
            .expect("first")
            .to_path_buf();
        let keep_part = service.list_downloads()[1]
            .http_output()
            .expect("second")
            .to_path_buf();
        assert_ne!(del_part, keep_part);
        let del_segs = del_part.with_extension("part.segs");
        let tmp = del_part.with_extension("part.segs.tmp");
        let unrelated = dir.join("shared.bin.part");
        for path in [&del_part, &del_segs, &tmp, &keep_part, &unrelated] {
            std::fs::write(path, b"data").expect("write fixture");
        }
        let mut app = DesktopApp::new(service);
        app.save_dir = dir.join("changed").to_string_lossy().into_owned();
        app.remove_download(DownloadId::new(1), true);
        assert!(app.last_error.is_none());
        assert!(!del_part.exists());
        assert!(!del_segs.exists());
        assert!(!tmp.exists());
        assert!(unrelated.exists());

        app.remove_download(DownloadId::new(2), false);
        assert!(app.last_error.is_none());
        assert!(keep_part.exists());
        assert!(app.service.list_downloads().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn offline_torrent_session(
        label: &str,
        complete: bool,
        uploads: bool,
    ) -> (DesktopApp<InMemoryStore>, DownloadId, PathBuf) {
        let dir = std::env::temp_dir().join(format!("biotorrent-{label}-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fresh fixture");
        let source = dir.join("fixture.torrent");
        let data = if complete {
            std::fs::write(dir.join("hello.txt"), b"hello world").expect("existing payload");
            let mut bytes =
                b"d4:infod6:lengthi11e4:name9:hello.txt12:piece lengthi16384e6:pieces20:".to_vec();
            bytes.extend_from_slice(&[
                0x2a, 0xae, 0x6c, 0x35, 0xc9, 0x4f, 0xcf, 0xb4, 0x15, 0xdb, 0xe9, 0x5f, 0x40, 0x8b,
                0x9c, 0xe9, 0x1e, 0xe8, 0x46, 0xed,
            ]);
            bytes.extend_from_slice(b"ee");
            bytes
        } else {
            make_synthetic_multifile_torrent(
                "ShowSeason1",
                &[("episode1.mkv", 8), ("episode2.mkv", 8)],
            )
        };
        std::fs::write(&source, &data).expect("fixture");
        let mut service = AppService::new(InMemoryStore::new());
        let conn = ConnectionConfig {
            allow_upload_and_seeding: uploads,
            ..ConnectionConfig::default()
        };
        service.set_connection_config(conn).expect("config");
        let name = inspect_torrent_bytes(&data).expect("metadata").name;
        let id = service
            .add_torrent_file_download_with_name(&source, Some(&name))
            .expect("add");
        let mut app = DesktopApp::new(service);
        app.save_dir = dir.to_string_lossy().into_owned();
        let adapter = app
            .runtime
            .as_ref()
            .expect("runtime")
            .block_on(TorrentAdapter::with_policies(
                dir.clone(),
                true,
                app.service.network_policy(),
                &conn,
            ))
            .expect("offline adapter");
        assert!(app.torrent_adapter.set(adapter).is_ok());
        (app, id, dir)
    }

    fn offline_torrent(
        label: &str,
        complete: bool,
        uploads: bool,
    ) -> (DesktopApp<InMemoryStore>, DownloadId, PathBuf) {
        let (mut app, id, dir) = offline_torrent_session(label, complete, uploads);
        app.start_task(id);
        tick_until(&mut app, |app| {
            app.torrent_adapter.get().is_some_and(|a| a.is_managed(id))
        });
        (app, id, dir)
    }

    fn tick_until(
        app: &mut DesktopApp<InMemoryStore>,
        done: impl Fn(&DesktopApp<InMemoryStore>) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            app.tick_background();
            if done(app) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out, last error = {:?}",
                app.last_error
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn resume_all_starts_high_priority_first_and_advances_overflow_on_completion() {
        // Source-less records let us drive each terminal event without network I/O.
        let mut service = AppService::new(InMemoryStore::new());
        assert!(service.set_max_concurrent(1));
        let low = service
            .add_download("low", DownloadKind::Http)
            .expect("add");
        let high = service
            .add_download("high", DownloadKind::Http)
            .expect("add");
        service.set_priority(low, Priority::Low).expect("priority");
        service
            .set_priority(high, Priority::High)
            .expect("priority");
        let mut app = DesktopApp::new(service);
        app.pause_all_active();
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert_eq!(
            app.service.list_downloads()[0].status(),
            DownloadStatus::Queued
        );
        assert!(app.service.list_downloads()[1].is_active());
        assert!(app.last_error.is_none());
        app.event_tx
            .try_send(TransferEvent::Completed {
                id: high,
                final_path: PathBuf::from("high"),
                http_file_identity: None,
                bytes_total: 12,
                downloaded_delta: 12,
            })
            .expect("completion");
        assert!(app.tick_background());
        assert!(app.service.list_downloads()[0].is_active());
        assert_eq!(app.snapshot().counts.completed, 1);
    }

    fn pausing_torrent(worker_result: Result<(), String>) -> DesktopApp<InMemoryStore> {
        let mut service = AppService::new(InMemoryStore::new());
        assert!(service.set_max_concurrent(1));
        service
            .add_download("low", DownloadKind::Http)
            .expect("add");
        let high = service
            .add_download("high", DownloadKind::Torrent)
            .expect("add");
        service
            .set_priority(high, Priority::High)
            .expect("priority");
        service.start_download(high).expect("start");
        let mut app = DesktopApp::new(service);
        let (tx, mut rx) = watch::channel(false);
        let task = app.runtime.as_ref().expect("runtime").spawn(async move {
            rx.changed().await.map_err(|err| err.to_string())?;
            worker_result
        });
        app.active_cancels.insert(high, tx);
        app.torrent_workers.insert(
            high,
            TorrentWorker {
                task,
                action: TorrentAction::Transfer,
            },
        );
        app.pause_all_active();
        app
    }

    #[test]
    fn resume_all_respects_priority_while_a_torrent_worker_is_pausing() {
        let mut app = pausing_torrent(Ok(()));
        let high = app.service.list_downloads()[1].id();
        app.resume_all_paused();
        app.start_task(high);
        assert_eq!(app.snapshot().counts.queued, 2);
        assert!(app.pending_manual_starts.is_empty());
        tick_until(&mut app, |app| !app.torrent_workers.contains_key(&high));
        let downloads = app.service.list_downloads();
        assert_eq!(downloads[0].status(), DownloadStatus::Queued);
        assert!(downloads[1].is_active());
    }

    #[test]
    fn resume_all_failed_torrent_removal_cancels_the_queued_restart() {
        let mut app = pausing_torrent(Err("pause failed".to_owned()));
        let high = app.service.list_downloads()[1].id();
        app.resume_all_paused();
        app.remove_download(high, false);
        app.resume_all_paused();
        tick_until(&mut app, |app| !app.torrent_workers.contains_key(&high));
        let downloads = app.service.list_downloads();
        assert!(downloads[0].is_active());
        assert_eq!(downloads[1].status(), DownloadStatus::Paused);
        assert_eq!(app.last_error.as_deref(), Some("pause failed"));
    }

    fn pausing_http() -> (DesktopApp<InMemoryStore>, DownloadId) {
        let mut service = AppService::new(InMemoryStore::new());
        assert!(service.set_max_concurrent(1));
        let id = service
            .add_download("first", DownloadKind::Http)
            .expect("add");
        service
            .start_download_in_dir(id, &std::env::temp_dir())
            .expect("start");
        let mut app = DesktopApp::new(service);
        let (tx, rx) = watch::channel(false);
        app.active_cancels.insert(id, tx);
        app.pause_all_active();
        assert!(*rx.borrow());
        (app, id)
    }

    #[test]
    fn manual_restart_does_not_repeat_an_http_download_that_completed_during_pause() {
        let (mut app, id) = pausing_http();
        app.start_task(id);
        assert!(app.pending_manual_starts.contains(&id));
        app.event_tx
            .try_send(TransferEvent::Completed {
                id,
                final_path: PathBuf::from("first"),
                http_file_identity: None,
                bytes_total: 21,
                downloaded_delta: 7,
            })
            .expect("completion before cancellation took effect");

        assert!(app.tick_background());
        let dl = &app.service.list_downloads()[0];
        assert_eq!(dl.status(), DownloadStatus::Completed);
        assert_eq!(dl.bytes_done(), 21);
        assert_eq!(app.service.quota().http_down_bytes, 7);
        assert!(!app.cancelling_http.contains(&id));
        assert!(!app.pending_manual_starts.contains(&id));
        assert!(app.last_error.is_none());
    }

    #[test]
    fn resume_all_keeps_the_http_restart_when_the_draining_worker_fails() {
        assert_draining_http_restart(true);
    }

    #[test]
    fn manual_start_keeps_the_http_restart_when_the_draining_worker_fails() {
        assert_draining_http_restart(false);
    }

    fn assert_draining_http_restart(resume_all: bool) {
        for blocked in [false, true] {
            let (mut app, id) = pausing_http();
            app.update_quota_policy(blocked.then_some(7), true);
            if resume_all {
                app.resume_all_paused();
                assert_eq!(app.snapshot().counts.queued, 1);
            } else {
                app.start_task(id);
                assert!(app.pending_manual_starts.contains(&id));
            }
            app.event_tx
                .try_send(TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done: 7,
                    bytes_total: Some(80),
                    speed_bytes_per_sec: 100,
                    downloaded_delta: 7,
                    is_checking: false,
                }))
                .expect("progress before failed flush");
            app.event_tx
                .try_send(TransferEvent::Failed {
                    id,
                    error: String::from("stream interrupted"),
                    downloaded_delta: 0,
                })
                .expect("failure before cancellation took effect");

            assert!(app.tick_background());
            assert!(!app.cancelling_http.contains(&id));
            assert!(!app.pending_manual_starts.contains(&id));
            assert_eq!(app.service.quota().http_down_bytes, 7);
            let message = app.snapshot().last_error.expect("draining worker failure");
            assert_eq!(message.matches("stream interrupted").count(), 1);
            assert_eq!(message.contains("Monthly quota reached"), blocked);
            let dl = &app.service.list_downloads()[0];
            assert_eq!(dl.bytes_done(), 0);
            if blocked {
                assert_eq!(dl.status(), DownloadStatus::Paused);
            } else {
                assert!(dl.is_active());
            }
        }
    }

    #[test]
    fn draining_http_failure_reports_once_and_preserves_the_paused_or_queued_checkpoint() {
        for requeue in [false, true] {
            let (mut app, id) = pausing_http();
            if requeue {
                let busy = app
                    .service
                    .add_download("busy", DownloadKind::Http)
                    .expect("add");
                app.service
                    .start_download(busy)
                    .expect("fill the only slot");
                app.resume_all_paused();
                assert_eq!(app.snapshot().counts.queued, 1);
            }
            let checkpoint = app.service.list_downloads()[0].clone();
            let failure = TransferEvent::Failed {
                id,
                error: String::from("failed to flush HTTP partial"),
                downloaded_delta: 0,
            };
            app.event_tx
                .try_send(failure.clone())
                .expect("failed flush");
            assert!(app.tick_background());
            assert_eq!(app.service.list_downloads()[0], checkpoint);
            assert_eq!(
                app.snapshot().last_error.as_deref(),
                Some("failed to flush HTTP partial")
            );

            app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
            app.event_tx.try_send(failure).expect("duplicate failure");
            assert!(!app.drain_transfer_events());
            assert_eq!(app.service.list_downloads()[0], checkpoint);
            assert!(app.last_error.is_none());
        }
    }

    #[test]
    fn resume_all_waits_for_http_flush_and_preserves_progress_metadata_and_usage() {
        let (mut app, id) = pausing_http();
        app.resume_all_paused();
        app.resume_all_paused();
        assert_eq!(app.snapshot().counts.queued, 1);
        assert!(matches!(
            app.event_loop_control_flow(),
            ControlFlow::WaitUntil(_)
        ));
        let meta = HttpResumeMeta {
            etag: Some(String::from("\"v1\"")),
            expected_total: Some(80),
            ..HttpResumeMeta::default()
        };
        app.event_tx
            .try_send(TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 14,
                bytes_total: Some(80),
                speed_bytes_per_sec: 100,
                downloaded_delta: 4,
                is_checking: false,
            }))
            .expect("progress queued before cancellation");
        assert!(app.tick_background());
        assert_eq!(app.snapshot().counts.queued, 1);
        assert_eq!(app.service.list_downloads()[0].speed_bytes_per_sec(), 0);
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 21,
                resume_meta: meta.clone(),
                downloaded_delta: 7,
            })
            .expect("pause acknowledgement");
        assert!(app.tick_background());
        let dl = &app.service.list_downloads()[0];
        assert!(dl.is_active());
        assert_eq!(dl.bytes_done(), 21);
        assert_eq!(app.resume_meta.get(&id), Some(&meta));
        assert_eq!(app.service.quota().total_bytes(), 11);
    }

    #[test]
    fn manual_restart_waits_for_http_flush_and_rechecks_quota() {
        for blocked in [false, true] {
            let (mut app, id) = pausing_http();
            app.update_quota_policy(blocked.then_some(7), true);
            app.start_task(id);
            assert_eq!(app.snapshot().counts.paused, 1);
            app.event_tx
                .try_send(TransferEvent::Paused {
                    id,
                    bytes_done: 7,
                    resume_meta: HttpResumeMeta::default(),
                    downloaded_delta: 7,
                })
                .expect("acknowledgement");
            assert!(app.tick_background());
            assert_eq!(app.service.list_downloads()[0].is_active(), !blocked);
            assert_eq!(app.service.quota().total_bytes(), 7);
        }
    }

    #[test]
    fn resume_all_rechecks_queue_after_a_stopped_or_removed_worker_acknowledges_pause() {
        for remove in [false, true] {
            let (mut app, id) = pausing_http();
            let next = app
                .service
                .add_download("next", DownloadKind::Http)
                .expect("add");
            app.resume_all_paused();
            assert_eq!(app.snapshot().counts.active, 0);
            if remove {
                app.remove_download(id, false);
            } else {
                app.stop_one(id);
            }
            app.event_tx
                .try_send(TransferEvent::Paused {
                    id,
                    bytes_done: 21,
                    resume_meta: HttpResumeMeta::default(),
                    downloaded_delta: 7,
                })
                .expect("stale acknowledgement");
            assert!(app.tick_background());
            let downloads = app.service.list_downloads();
            assert!(downloads.iter().any(|d| d.id() == next && d.is_active()));
            assert_eq!(
                downloads
                    .iter()
                    .find(|d| d.id() == id)
                    .map(Download::status),
                (!remove).then_some(DownloadStatus::Stopped)
            );
            assert!(!app.resume_meta.contains_key(&id));
        }
    }

    #[test]
    fn resume_all_starts_http_while_a_seeder_delays_torrent_settings() {
        let (mut app, _, dir) = offline_torrent("resume-stale", true, true);
        tick_until(&mut app, |app| app.snapshot().counts.seeding == 1);
        assert!(app.service.set_max_concurrent(1));
        let torrent = app
            .service
            .add_download("waiting", DownloadKind::Torrent)
            .expect("add");
        let http = app
            .service
            .add_download("ready", DownloadKind::Http)
            .expect("add");
        app.service.pause_download(torrent).expect("pause");
        app.service.pause_download(http).expect("pause");
        app.apply_connection_config(app.service.connection_config());
        assert!(app.torrent_adapter_stale);
        app.resume_all_paused();
        assert!(
            app.service
                .list_downloads()
                .iter()
                .any(|d| d.id() == http && d.is_active())
        );
        assert_eq!(app.snapshot().counts.queued, 1);
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_rate_floor_cancelled_during_init_exits_without_failing_a_resume() {
        let (mut app, id, dir) = offline_torrent_session("rate-init", false, false);
        app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
        assert_eq!(app.snapshot().counts.paused, 1);
        // An already-seen cancellation lets initialization win the first select,
        // just as if the edit landed between polling cancellation and startup.
        let (_tx, cancel) = watch::channel(true);
        let handle = app.runtime.as_ref().expect("runtime").handle().clone();
        app.spawn_torrent_worker(
            id,
            String::from("fixture.torrent"),
            String::from("fixture"),
            dir.clone(),
            cancel,
            app.event_tx.clone(),
            &handle,
        );
        app.pending_manual_starts.insert(id);
        app.last_error = None;
        app.finish_torrent_worker(id);
        assert!(app.pending_manual_starts.contains(&id));
        assert!(app.last_error.is_none());
        assert!(!app.torrent_adapter.get().expect("adapter").is_managed(id));
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_rate_floor_pauses_live_and_accepts_exact_download_boundary_with_uploads_off() {
        let (mut app, id, dir) = offline_torrent("rate-download", false, false);
        app.set_global_upload_limit(RateLimit::bytes_per_sec(1));
        assert!(app.active_cancels.contains_key(&id));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_383));
        assert!(!app.active_cancels.contains_key(&id));
        tick_until(&mut app, |app| !app.has_active_transfers());
        assert_eq!(app.snapshot().counts.paused, 1);
        app.handle_ipc_json(r#"{"cmd":"set_rate_limit","bytes_per_sec":16384}"#);
        app.start_task(id);
        assert!(app.active_cancels.contains_key(&id));
        assert!(app.last_error.is_none());
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_rate_floor_blocks_live_uploads_only_below_the_boundary() {
        let (mut app, id, dir) = offline_torrent("rate-upload", false, true);
        app.set_global_upload_limit(RateLimit::bytes_per_sec(16_384));
        assert!(app.active_cancels.contains_key(&id));
        assert_eq!(app.snapshot().upload_limit_bps, Some(16_384));
        app.set_global_upload_limit(RateLimit::bytes_per_sec(16_383));
        tick_until(&mut app, |app| !app.has_active_transfers());
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("upload"))
        );
        app.handle_ipc_json(r#"{"cmd":"set_upload_limit","bytes_per_sec":16384}"#);
        app.start_task(id);
        assert!(app.active_cancels.contains_key(&id));
        assert!(app.last_error.is_none());
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_rate_floor_blocks_enabled_uploads_and_stops_seeding_without_changing_completion() {
        let (mut app, _, dir) = offline_torrent("rate-seed", true, true);
        tick_until(&mut app, |app| app.snapshot().counts.seeding == 1);
        app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
        assert_eq!(app.snapshot().counts.seeding, 1);
        app.set_global_upload_limit(RateLimit::bytes_per_sec(16_383));
        assert_eq!(app.snapshot().counts.seeding, 0);
        tick_until(&mut app, |app| !app.has_active_transfers());
        assert_eq!(app.snapshot().counts.completed, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("upload") && e.contains("16 KiB/s"))
        );
        app.set_global_rate_limit(RateLimit::unlimited());
        let id = app
            .service
            .add_torrent_file_download(&dir.join("new.torrent"))
            .expect("torrent");
        app.start_task(id);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(!app.has_active_transfers());
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_policy_change_retires_session_after_pause_even_during_http() {
        let (mut app, id, dir) = offline_torrent("mixed", false, false);
        let http = app
            .service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("http");
        app.service.start_download(http).expect("start");
        let (tx, rx) = watch::channel(false);
        app.active_cancels.insert(http, tx);
        let old = Arc::clone(&app.torrent_adapter);
        app.apply_network_policy(
            false,
            String::new(),
            Some(String::from("socks5h://127.0.0.1:1080")),
            true,
        );
        assert!(app.torrent_adapter_stale);
        assert!(Arc::ptr_eq(&old, &app.torrent_adapter));
        app.pause_one(id);
        tick_until(&mut app, |app| !app.torrent_adapter_stale);
        assert!(!Arc::ptr_eq(&old, &app.torrent_adapter));
        assert!(!*rx.borrow());
        app.event_tx
            .try_send(TransferEvent::Paused {
                id: http,
                bytes_done: 0,
                downloaded_delta: 0,
                resume_meta: HttpResumeMeta::default(),
            })
            .expect("fake HTTP worker shutdown");
        app.shutdown();
        drop(old);
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_removal_during_policy_change_uses_original_managed_files() {
        let (mut app, id, dir) = offline_torrent("remove", false, false);
        let sibling = dir.join("ShowSeason1");
        std::fs::create_dir(&sibling).expect("directory with same name");
        std::fs::write(sibling.join("keep"), b"unrelated").expect("unrelated file");
        assert!(dir.join("episode1.mkv").exists());
        app.apply_connection_config(ConnectionConfig {
            listen_port: 0,
            ..ConnectionConfig::default()
        });
        app.remove_download(id, true);
        tick_until(&mut app, |app| app.service.list_downloads().is_empty());
        assert!(sibling.join("keep").exists());
        assert!(!dir.join("episode1.mkv").exists());
        assert!(!dir.join("episode2.mkv").exists());
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn torrent_completion_remains_cancellable_at_quota_without_recharging_disk_bytes() {
        let (mut app, id, dir) = offline_torrent("seed-quota", true, true);
        tick_until(&mut app, |app| app.snapshot().counts.completed == 1);
        assert!(app.has_active_transfers());
        assert_eq!(app.service.quota().total_bytes(), 0);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.counts.seeding, 1);
        assert!(
            snapshot
                .downloads
                .iter()
                .find(|card| card.id == id.as_u64())
                .is_some_and(|card| card.is_seeding)
        );
        app.service.record_upload_bytes(DownloadKind::Torrent, 100);
        app.update_quota_policy(Some(100), true);
        tick_until(&mut app, |app| !app.has_active_transfers());
        assert!(!app.active_cancels.contains_key(&id));
        let snapshot = app.snapshot();
        assert_eq!(snapshot.counts.completed, 1);
        assert_eq!(snapshot.counts.seeding, 0);
        assert_eq!(snapshot.month_downloaded_bytes, 100);
        assert!(snapshot.downloads.iter().all(|card| !card.is_seeding));
        app.shutdown();
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn completed_torrent_without_live_worker_is_not_exposed_as_seeding() {
        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("add torrent");
        assert!(service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: PathBuf::from("fixture"),
            bytes_total: 1,
            downloaded_delta: 1,
        }));

        let mut app = DesktopApp::new(service);
        app.handle_ipc_json(r#"{"cmd":"set_section","section":"completed"}"#);
        let completed = app.snapshot();
        assert_eq!(completed.counts.completed, 1);
        assert_eq!(completed.counts.seeding, 0);
        assert_eq!(completed.downloads.len(), 1);
        assert!(!completed.downloads[0].is_seeding);

        app.handle_ipc_json(r#"{"cmd":"set_section","section":"seeding"}"#);
        let seeding = app.snapshot();
        assert_eq!(seeding.counts.seeding, 0);
        assert!(seeding.downloads.is_empty());
        app.shutdown();
    }

    #[test]
    fn failed_http_quota_at_limit_pauses_other_transfers_and_blocks_restarts() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.runtime = None;
        let id = app
            .service
            .add_http_download("http://127.0.0.1/one", None)
            .expect("add");
        let other = app
            .service
            .add_http_download("http://127.0.0.1/two", None)
            .expect("add");
        app.service.start_download(id).expect("start");
        app.service.start_download(other).expect("start");
        app.update_quota_policy(Some(40), true);
        app.event_tx
            .try_send(TransferEvent::Failed {
                id,
                error: String::from("stream interrupted"),
                downloaded_delta: 40,
            })
            .expect("queue failure");

        assert!(app.drain_transfer_events());
        assert_eq!(app.service.quota().http_down_bytes, 40);
        assert_eq!(
            app.service.list_downloads()[0].status(),
            DownloadStatus::Failed
        );
        assert_eq!(app.snapshot().counts.paused, 1);
        app.start_task(other);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|err| err.contains("quota"))
        );
    }

    #[test]
    fn torrent_quota_blocks_manual_start_and_resume_all_at_exact_limit() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.runtime = None;
        let id = app
            .service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("queued");
        let paused = app
            .service
            .add_torrent_file_download(Path::new("fixture.torrent"))
            .expect("torrent");
        app.service.pause_download(paused).expect("pause");
        app.update_quota_policy(Some(100), true);
        app.service.record_upload_bytes(DownloadKind::Torrent, 100);
        app.start_task(id);
        app.resume_all_paused();
        assert_eq!(app.snapshot().counts.queued, 1);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|err| err.contains("quota"))
        );
    }

    #[test]
    fn torrent_payload_accounting_keeps_both_directions_and_resets_without_recharging() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        assert!(app.account_torrent_payload((100, 50)));
        assert!(!app.account_torrent_payload((100, 50)));
        assert!(app.account_torrent_payload((140, 65)));
        assert_eq!(app.service.quota().torrent_down_bytes, 140);
        assert_eq!(app.service.quota().torrent_up_bytes, 65);

        app.handle_ipc_json(r#"{"cmd":"reset_quota"}"#);
        assert_eq!(app.service.quota().total_bytes(), 0);
        assert!(!app.account_torrent_payload((140, 65)));
        assert!(app.account_torrent_payload((160, 75)));
        assert_eq!(app.service.quota().total_bytes(), 30);
        app.shutdown();
    }

    #[test]
    fn torrent_shutdown_does_not_start_queued_transfers_when_draining_events() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.runtime = None;
        let id = app
            .service
            .add_http_download("http://127.0.0.1/one", None)
            .expect("add");
        app.service
            .add_http_download("http://127.0.0.1/two", None)
            .expect("queue");
        app.event_tx
            .try_send(TransferEvent::Completed {
                id,
                http_file_identity: None,
                final_path: "one".into(),
                bytes_total: 1,
                downloaded_delta: 1,
            })
            .expect("pending event");
        app.shutdown();
        assert_eq!(app.snapshot().counts.queued, 1);
        assert_eq!(app.snapshot().counts.completed, 1);
    }

    #[test]
    fn desktop_app_restores_persisted_ui_preferences_on_startup() {
        let mut service = AppService::new(InMemoryStore::new());
        service.set_ui_preferences(UiPreferences {
            theme: String::from("light"),
            save_dir: Some(String::from("/tmp/biotorrent-custom")),
            auto_fetch_artwork: false,
            download_limit_bps: Some(1_048_576),
            upload_limit_bps: Some(262_144),
        });
        let app = DesktopApp::new(service);
        assert_eq!(app.theme, ThemeMode::Light);
        assert_eq!(app.save_dir, "/tmp/biotorrent-custom");
        assert!(!app.auto_fetch_artwork);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1_048_576));
        assert_eq!(app.torrent_controls.borrow().up, Some(262_144));
    }

    #[test]
    fn enforce_schedule_at_pauses_limits_and_restores_user_limits() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(2_000_000));
        app.set_global_upload_limit(RateLimit::bytes_per_sec(800_000));

        // 09:00-12:00 limited to 500 KB/s down, 200 KB/s up.
        app.service.add_schedule(ScheduleRule {
            id: 0,
            name: String::from("Work"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(9, 0).expect("time"),
            end: LocalTime::new(12, 0).expect("time"),
            action: ScheduleAction::Limited {
                download_bps: Some(500_000),
                upload_bps: Some(200_000),
            },
        });
        // 19:00-22:00 paused.
        app.service.add_schedule(ScheduleRule {
            id: 0,
            name: String::from("Peak"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(19, 0).expect("time"),
            end: LocalTime::new(22, 0).expect("time"),
            action: ScheduleAction::Pause,
        });

        app.enforce_schedule_at(Weekday::Mon, LocalTime::new(10, 0).expect("time"));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
        // Persisted user preferences must remain untouched.
        assert_eq!(
            app.service.ui_preferences().download_limit_bps,
            Some(2_000_000)
        );
        assert_eq!(app.service.ui_preferences().upload_limit_bps, Some(800_000));

        // Outside the Limited window, user limits are restored.
        app.enforce_schedule_at(Weekday::Mon, LocalTime::new(13, 0).expect("time"));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(2_000_000));
        assert_eq!(app.torrent_controls.borrow().up, Some(800_000));

        // During Pause window, active transfers are paused.
        let dl_id = app
            .service
            .add_http_download("https://example.com/sched.bin", None)
            .expect("add");
        app.service.start_download(dl_id).expect("start");
        let (tx, rx) = watch::channel(false);
        app.active_cancels.insert(dl_id, tx);
        app.enforce_schedule_at(Weekday::Mon, LocalTime::new(20, 0).expect("time"));
        assert!(app.active_cancels.is_empty());
        assert!(*rx.borrow());
    }

    #[test]
    fn pause_all_pauses_active_and_queued_without_touching_finished_and_clears_telemetry() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let active_id = app
            .service
            .add_http_download("https://example.com/active.bin", None)
            .expect("add active");
        let queued_id = app
            .service
            .add_http_download("https://example.com/queued.bin", None)
            .expect("add queued");
        let completed_id = app
            .service
            .add_http_download("https://example.com/done.bin", None)
            .expect("add completed");

        app.service.start_download(active_id).expect("start active");
        app.service
            .start_download(completed_id)
            .expect("start completed");
        assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
            id: completed_id,
            http_file_identity: None,
            final_path: std::path::PathBuf::from("downloads/done.bin"),
            bytes_total: 1024,
            downloaded_delta: 0,
        }));

        app.torrent_telemetry.insert(active_id, (8, 4_096));
        app.torrent_telemetry.insert(queued_id, (2, 512));

        app.pause_all_active();

        let snap = app.snapshot();
        assert_eq!(snap.total_upload_bps, 0);
        assert_eq!(snap.total_peers, 0);

        let active_card = snap
            .downloads
            .iter()
            .find(|d| d.card.id == active_id.as_u64())
            .expect("active card");
        assert_eq!(active_card.card.status, "Paused");
        assert_eq!(active_card.card.speed_bps, 0);
        assert_eq!(active_card.card.upload_bps, 0);
        assert!(!active_card.is_seeding);

        let queued_card = snap
            .downloads
            .iter()
            .find(|d| d.card.id == queued_id.as_u64())
            .expect("queued card");
        assert_eq!(queued_card.card.status, "Paused");
        assert_eq!(queued_card.card.speed_bps, 0);
        assert_eq!(queued_card.card.upload_bps, 0);
        assert!(!queued_card.is_seeding);

        let completed_card = snap
            .downloads
            .iter()
            .find(|d| d.card.id == completed_id.as_u64())
            .expect("completed card");
        assert_eq!(completed_card.card.status, "Completed");
        assert_eq!(completed_card.card.speed_bps, 0);
        assert_eq!(completed_card.card.upload_bps, 0);
        assert!(!completed_card.is_seeding);
    }

    #[test]
    fn completed_non_seeding_download_reports_zero_speeds_in_snapshot() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_http_download("https://example.com/finished.iso", None)
            .expect("add");
        app.service.start_download(id).expect("start");
        assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: std::path::PathBuf::from("downloads/finished.iso"),
            bytes_total: 2048,
            downloaded_delta: 0,
        }));
        // Simulate stale telemetry left behind on a non-seeding completed download.
        app.torrent_telemetry.insert(id, (12, 65_536));

        let snap = app.snapshot();
        assert_eq!(snap.total_upload_bps, 0);
        assert_eq!(snap.total_peers, 0);
        let card = snap
            .downloads
            .iter()
            .find(|d| d.card.id == id.as_u64())
            .expect("card");
        assert_eq!(card.card.status, "Completed");
        assert_eq!(card.card.speed_bps, 0);
        assert_eq!(card.card.upload_bps, 0);
        assert_eq!(card.card.peers, 0);
        assert!(!card.is_seeding);
    }

    #[test]
    fn queue_advances_before_deferred_http_delete_without_removing_same_name_partial() {
        let (mut app, old, part) = pending_http_output("delete-queue");
        let dir = part.parent().expect("dir");
        app.save_dir = dir.to_string_lossy().into_owned();
        assert!(app.service.set_max_concurrent(1));
        std::fs::write(&part, b"partial").expect("old partial");

        // Source-free tasks acquire their own output paths without starting network workers.
        let first = app
            .service
            .add_download("first.bin", DownloadKind::Http)
            .expect("queue first");
        let high = app
            .service
            .add_download("test.bin", DownloadKind::Http)
            .expect("queue same name");
        app.service
            .set_priority(high, Priority::High)
            .expect("priority");
        let status = |app: &DesktopApp<InMemoryStore>, id| {
            app.service
                .list_downloads()
                .iter()
                .find(|dl| dl.id() == id)
                .map(Download::status)
        };

        app.remove_download(old, true);
        assert_eq!(status(&app, high), Some(DownloadStatus::Downloading));
        assert_eq!(status(&app, first), Some(DownloadStatus::Queued));
        assert_eq!(status(&app, old), Some(DownloadStatus::Paused));
        assert!(app.pending_http_deletes.contains(&old));
        assert!(part.exists());
        let new_part = app
            .service
            .list_downloads()
            .iter()
            .find(|dl| dl.id() == high)
            .and_then(Download::http_output)
            .expect("new partial")
            .to_path_buf();
        assert_eq!(new_part.parent(), Some(dir));
        assert_ne!(new_part, part);
        std::fs::write(&new_part, b"new").expect("new partial");

        let sidecar = part.with_extension("part.segs");
        std::fs::write(&sidecar, b"checkpoint").expect("last write");
        app.event_tx
            .try_send(TransferEvent::Paused {
                id: old,
                bytes_done: 7,
                downloaded_delta: 7,
                resume_meta: HttpResumeMeta::default(),
            })
            .expect("late cancellation acknowledgement");
        assert!(app.drain_transfer_events());
        assert_eq!(status(&app, old), None);
        assert!(!app.pending_http_deletes.contains(&old));
        assert!(!app.cancelling_http.contains(&old));
        assert!(!app.resume_meta.contains_key(&old));
        assert!(!part.exists() && !sidecar.exists());
        assert_eq!(std::fs::read(&new_part).expect("preserved"), b"new");
        assert_eq!(status(&app, high), Some(DownloadStatus::Downloading));
        assert_eq!(status(&app, first), Some(DownloadStatus::Queued));
        std::fs::remove_file(new_part).expect("cleanup");
        std::fs::remove_dir(dir).expect("empty directory");
    }

    fn occupied_http_queue() -> (
        DesktopApp<InMemoryStore>,
        DownloadId,
        DownloadId,
        watch::Receiver<bool>,
    ) {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        assert!(app.service.set_max_concurrent(1));
        let active = app
            .service
            .add_download("active", DownloadKind::Http)
            .expect("add");
        app.service.start_download(active).expect("start");
        let (tx, rx) = watch::channel(false);
        app.active_cancels.insert(active, tx);

        // Source-free entries exercise scheduling without spawning network workers.
        app.service
            .add_download("first", DownloadKind::Http)
            .expect("queue");
        let high = app
            .service
            .add_download("urgent", DownloadKind::Http)
            .expect("queue");
        app.service
            .set_priority(high, Priority::High)
            .expect("priority");
        (app, active, high, rx)
    }

    fn assert_queue_advanced(
        app: &mut DesktopApp<InMemoryStore>,
        old: DownloadId,
        high: DownloadId,
    ) {
        let counts = compute_counts(app.service.list_downloads());
        assert_eq!((counts.active, counts.queued), (1, 1));
        assert!(
            app.service
                .list_downloads()
                .iter()
                .any(|d| d.id() == high && d.is_active())
        );
        app.event_tx
            .try_send(TransferEvent::Paused {
                id: old,
                bytes_done: 0,
                downloaded_delta: 0,
                resume_meta: HttpResumeMeta::default(),
            })
            .expect("late cancellation acknowledgement");
        assert!(app.cancelling_http.contains(&old));
        assert!(app.drain_transfer_events());
        assert!(!app.cancelling_http.contains(&old));
        assert!(!app.resume_meta.contains_key(&old));
        assert_eq!(compute_counts(app.service.list_downloads()), counts);
    }

    #[test]
    fn queue_advances_immediately_after_stop() {
        let (mut app, active, high, rx) = occupied_http_queue();
        app.apply_command(DesktopCommand::Stop {
            id: active.as_u64(),
        });
        assert!(*rx.borrow());
        assert_eq!(
            app.service.list_downloads()[0].status(),
            DownloadStatus::Stopped
        );
        assert_queue_advanced(&mut app, active, high);
    }

    #[test]
    fn queue_advances_immediately_after_removal() {
        let (mut app, active, high, rx) = occupied_http_queue();
        app.apply_command(DesktopCommand::Remove {
            id: active.as_u64(),
            delete_files: false,
        });
        assert!(*rx.borrow());
        assert!(
            !app.service
                .list_downloads()
                .iter()
                .any(|d| d.id() == active)
        );
        assert_queue_advanced(&mut app, active, high);
    }

    #[test]
    fn queue_stays_idle_when_stopping_or_removing_an_inactive_task() {
        let (mut app, active, _, _) = occupied_http_queue();
        app.pause_one(active);
        app.stop_one(active);
        assert_eq!(app.snapshot().counts.queued, 2);
        app.remove_download(active, false);
        assert_eq!(app.snapshot().counts.queued, 2);
    }

    #[test]
    fn queue_respects_quota_after_stop() {
        let (mut app, active, _, _) = occupied_http_queue();
        app.update_quota_policy(Some(100), true);
        app.service.record_upload_bytes(DownloadKind::Torrent, 100);
        app.stop_one(active);
        assert_eq!(app.snapshot().counts.queued, 2);
    }

    #[test]
    fn queue_stays_idle_after_removal_during_shutdown() {
        let (mut app, active, _, _) = occupied_http_queue();
        app.shutting_down = true;
        app.remove_download(active, false);
        assert_eq!(app.snapshot().counts.queued, 2);
    }

    #[test]
    fn stop_one_rejects_checking_without_cancelling_worker() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let id = app
            .service
            .add_http_download("https://example.com/check.iso", None)
            .expect("add");
        app.service.start_download(id).expect("start");
        assert!(
            app.service
                .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done: 256,
                    bytes_total: Some(1024),
                    speed_bytes_per_sec: 0,
                    downloaded_delta: 0,
                    is_checking: true,
                }))
        );
        let (tx, rx) = watch::channel(false);
        app.active_cancels.insert(id, tx);

        app.stop_one(id);

        assert!(
            app.active_cancels.contains_key(&id),
            "stop_one must not cancel active worker while checking"
        );
        assert!(!*rx.borrow());
        assert!(app.last_error.is_some());
        let dl = app
            .service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .expect("download");
        assert_eq!(dl.status(), DownloadStatus::Checking);
    }

    pub(super) fn mixed_rate_fixture() -> (
        DesktopApp<InMemoryStore>,
        DownloadId,
        DownloadId,
        DownloadId,
    ) {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        // Keep the workers pending so only the desktop's allocation decisions run.
        app.runtime = Some(
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime"),
        );
        let torrent = app
            .service
            .add_torrent_file_download(Path::new("mixed.torrent"))
            .expect("torrent");
        let first = app
            .service
            .add_http_download("http://127.0.0.1/first", None)
            .expect("first");
        let second = app
            .service
            .add_http_download("http://127.0.0.1/second", None)
            .expect("second");
        (app, torrent, first, second)
    }

    #[test]
    fn lifecycle_mixed_quota_pauses_http_and_torrent_at_the_last_payload_byte() {
        for totals in [(40, 20), (39, 21)] {
            let (mut app, torrent, http, _) = mixed_rate_fixture();
            app.apply_connection_config(ConnectionConfig {
                allow_upload_and_seeding: true,
                ..ConnectionConfig::default()
            });
            assert!(app.service.set_max_concurrent(2));
            app.update_quota_policy(Some(100), true);
            app.start_task(torrent);
            app.start_task(http);
            let torrent_cancel = app.active_cancels[&torrent].subscribe();
            let http_cancel = app.active_cancels[&http].subscribe();
            assert!(app.account_torrent_payload((39, 20)));
            app.event_tx
                .try_send(TransferEvent::Progress(TransferProgress {
                    id: http,
                    bytes_done: 40,
                    bytes_total: Some(1024),
                    speed_bytes_per_sec: 40,
                    downloaded_delta: 40,
                    is_checking: false,
                }))
                .expect("HTTP progress");
            assert!(app.tick_background());
            let state = app.snapshot();
            assert_eq!(state.month_downloaded_bytes, 99);
            assert_eq!((state.counts.active, state.counts.queued), (2, 1));
            assert!(!*torrent_cancel.borrow() && !*http_cancel.borrow());

            // Either direction can cross the quota even if HTTP has gone quiet.
            assert!(app.account_torrent_payload(totals));
            app.telemetry_tx
                .try_send((torrent, 1, 1, vec![]))
                .expect("torrent telemetry");
            assert!(app.tick_background());
            assert!(*torrent_cancel.borrow() && *http_cancel.borrow());
            assert_eq!(app.snapshot().counts.paused, 3);
            let quota = app.service.quota();
            assert_eq!(quota.http_down_bytes, 40);
            assert_eq!((quota.torrent_down_bytes, quota.torrent_up_bytes), totals);
            app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
            assert_eq!(app.snapshot().counts.paused, 3);
            assert!(
                app.last_error
                    .as_deref()
                    .is_some_and(|e| e.contains("quota"))
            );
            app.handle_ipc_json(r#"{"cmd":"reset_quota"}"#);
            assert!(!app.account_torrent_payload(totals));
            assert_eq!(app.snapshot().month_downloaded_bytes, 0);
        }
    }

    #[test]
    fn global_download_limit_reserves_a_torrent_block_and_rebalances_http_independently() {
        let (mut app, torrent, first, second) = mixed_rate_fixture();
        app.set_global_rate_limit(RateLimit::bytes_per_sec(24 * 1024));
        app.start_task(first);
        app.start_task(second);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(12 * 1024));
        app.start_task(torrent);
        assert_eq!(app.active_cancels.len(), 3);
        assert_eq!(app.torrent_controls.borrow().down, Some(16 * 1024));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(4 * 1024));
        assert_eq!(app.snapshot().rate_limit_bps, Some(24 * 1024));

        app.set_global_rate_limit(RateLimit::bytes_per_sec(20 * 1024 + 1));
        assert_eq!(app.torrent_controls.borrow().down, Some(16 * 1024));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(2 * 1024));
        app.pause_one(second);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(4 * 1024 + 1));
        app.set_global_rate_limit(RateLimit::unlimited());
        assert_eq!(*app.rate_limit_tx.borrow(), None);
        assert_eq!(app.torrent_controls.borrow().down, None);
        app.set_global_rate_limit(RateLimit::bytes_per_sec(24 * 1024));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(8 * 1024));
        app.pause_one(torrent);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(24 * 1024));
    }

    #[test]
    fn global_download_limit_pauses_a_torrent_if_http_would_receive_zero() {
        let (mut app, torrent, first, _) = mixed_rate_fixture();
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
        app.start_task(torrent);
        assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
        assert!(app.active_cancels.contains_key(&torrent));
        app.start_task(first);
        assert!(app.active_cancels.contains_key(&first));
        assert!(!app.active_cancels.contains_key(&torrent));
        assert_eq!(app.snapshot().counts.paused, 1);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(16_384));
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("16 KiB/s") && e.contains("HTTP"))
        );
    }

    #[test]
    fn global_download_limit_needs_one_byte_per_http_task_beside_the_torrent_session() {
        let (mut app, torrent, first, second) = mixed_rate_fixture();
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_386));
        app.start_task(first);
        app.start_task(second);
        app.start_task(torrent);
        assert_eq!(app.active_cancels.len(), 3);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1));
        assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_385));
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(!app.active_cancels.contains_key(&torrent));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(8192));
        assert_eq!(
            app.service.ui_preferences().download_limit_bps,
            Some(16_385)
        );
    }

    #[test]
    fn global_download_limit_pauses_all_torrents_sharing_one_session() {
        let (mut app, torrent, http, _) = mixed_rate_fixture();
        let other = app
            .service
            .add_torrent_file_download(Path::new("other.torrent"))
            .expect("other torrent");
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_385));
        for id in [http, torrent, other] {
            app.start_task(id);
        }
        assert_eq!(app.active_cancels.len(), 3);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(1));
        assert_eq!(app.torrent_controls.borrow().down, Some(16_384));

        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
        assert_eq!(app.snapshot().counts.paused, 2);
        assert_eq!(app.active_cancels.len(), 1);
        assert!(app.active_cancels.contains_key(&http));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(16_384));
    }

    #[test]
    fn global_download_limit_blocks_mixed_torrent_starts_until_http_pauses() {
        let (mut app, torrent, first, _) = mixed_rate_fixture();
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
        app.start_task(first);
        app.start_task(torrent);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(app.torrent_workers.is_empty());
        assert_eq!(*app.rate_limit_tx.borrow(), Some(16_384));
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("16 KiB/s") && e.contains("HTTP"))
        );
        app.pause_one(first);
        app.start_task(torrent);
        assert!(app.active_cancels.contains_key(&torrent));
        assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
    }

    #[test]
    fn global_download_limit_failed_http_setup_keeps_a_running_torrent() {
        let (mut app, torrent, first, _) = mixed_rate_fixture();
        // A torrent-only proxy prevents HTTP client setup before it can claim a share.
        app.apply_network_policy(
            false,
            String::new(),
            Some(String::from("socks5://127.0.0.1:1080")),
            true,
        );
        app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
        app.start_task(torrent);
        app.start_task(first);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("proxy"))
        );
        assert_eq!(app.active_cancels.len(), 1);
        assert!(app.active_cancels.contains_key(&torrent));
        assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
    }

    #[test]
    fn global_download_limit_counts_one_torrent_session_and_reclaims_ended_shares() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let http = app
            .service
            .add_http_download("http://127.0.0.1/one", None)
            .expect("HTTP");
        let other = app
            .service
            .add_http_download("http://127.0.0.1/two", None)
            .expect("HTTP");
        let first = app
            .service
            .add_torrent_file_download(Path::new("a.torrent"))
            .expect("torrent");
        let last = app
            .service
            .add_torrent_file_download(Path::new("b.torrent"))
            .expect("torrent");
        assert!(app.service.set_max_concurrent(4));
        for id in [http, other, first, last] {
            app.service.start_download(id).expect("start");
            app.active_cancels.insert(id, watch::channel(false).0);
        }
        app.set_global_rate_limit(RateLimit::bytes_per_sec(90_001));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(30_000));
        assert_eq!(app.torrent_controls.borrow().down, Some(30_000));
        app.pause_one(other);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(45_000));

        // Keep the completed torrent's cancel handle to simulate live seeding.
        assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
            id: first,
            final_path: "a".into(),
            http_file_identity: None,
            bytes_total: 1,
            downloaded_delta: 0,
        }));
        app.event_tx
            .try_send(TransferEvent::Failed {
                id: last,
                error: "fixture failure".into(),
                downloaded_delta: 0,
            })
            .expect("event");
        app.tick_background();
        assert_eq!(*app.rate_limit_tx.borrow(), Some(90_001));
        assert_eq!(app.snapshot().rate_limit_bps, Some(90_001));
    }

    #[test]
    fn global_download_limit_paces_two_concurrent_http_workers_together() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        let listener = app
            .runtime
            .as_ref()
            .expect("runtime")
            .block_on(TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let dir = std::env::temp_dir().join(format!("biotorrent-rate-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fresh fixture");
        app.save_dir = dir.to_string_lossy().into_owned();
        app.auto_fetch_artwork = false;
        app.handle_ipc_json(r#"{"cmd":"set_max_concurrent","max":2}"#);
        app.handle_ipc_json(r#"{"cmd":"set_rate_limit","bytes_per_sec":262144}"#);

        let runtime = app.runtime.as_ref().expect("runtime");
        let addr = listener.local_addr().expect("address");
        let server = runtime.spawn(async move {
            let payload = vec![0xAB; 128 * 1024];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = [0; 4096];
                assert!(socket.read(&mut request).await.expect("request") > 0);
                socket.write_all(header.as_bytes()).await.expect("header");
                socket.write_all(&payload).await.expect("payload");
            }
        });

        let start = Instant::now();
        app.submit_download(&format!("http://{addr}/one.bin"), "http");
        app.submit_download(&format!("http://{addr}/two.bin"), "http");
        assert_eq!(app.snapshot().counts.active, 2);
        assert_eq!(app.snapshot().rate_limit_bps, Some(256 * 1024));
        assert_eq!(*app.rate_limit_tx.borrow(), Some(128 * 1024));
        tick_until(&mut app, |app| !app.has_active_transfers());
        let elapsed = start.elapsed();
        assert_eq!(app.snapshot().counts.completed, 2);
        assert_eq!(*app.rate_limit_tx.borrow(), Some(256 * 1024));
        app.runtime
            .as_ref()
            .expect("runtime")
            .block_on(server)
            .expect("server");
        assert_eq!(app.service.quota().http_down_bytes, 256 * 1024);
        app.shutdown();
        std::fs::remove_dir_all(dir).expect("cleanup");
        // 256 KiB combined at 256 KiB/s should take about a second.
        assert!(elapsed >= Duration::from_millis(800), "elapsed {elapsed:?}");
    }

    #[test]
    fn durable_torrent_copy_survives_external_delete_and_cleans_up_on_removal() {
        use crate::adapters::persistence::SqliteStore;

        let dir = std::env::temp_dir().join(format!(
            "biotorrent-durable-torrent-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let data_dir = dir.join("profile");
        let db_path = data_dir.join("biotorrent.db");
        let external = dir.join("show.torrent");
        std::fs::create_dir_all(&data_dir).expect("mkdir");
        std::fs::write(
            &external,
            make_synthetic_multifile_torrent("MyShow", &[("ep1.mkv", 1024), ("ep2.mkv", 2048)]),
        )
        .expect("write torrent");

        let (id, managed_path) = {
            let service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
            let mut app = DesktopApp::new(service);
            app.auto_fetch_artwork = false;
            app.runtime = None;
            app.os_paths.data_dir = data_dir.clone();
            app.open_torrent_preview(&external);
            app.confirm_pending_torrent(&[1]);
            let dl = &app.service.list_downloads()[0];
            let managed = PathBuf::from(dl.source_url().expect("managed source"));
            assert!(drops::is_managed_import_path(&data_dir, &managed));
            assert_ne!(managed, external);
            assert!(managed.exists());
            (dl.id(), managed)
        };

        // Remove the user's original external .torrent file before restarting.
        std::fs::remove_file(&external).expect("delete external torrent");
        assert!(!external.exists());

        let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
        let mut app = DesktopApp::new(reopened);
        app.auto_fetch_artwork = false;
        app.runtime = None;
        app.os_paths.data_dir = data_dir.clone();
        let files = app.torrent_files.get(&id).expect("restored file list");
        assert_eq!(files.len(), 2);
        assert!(!files[0].selected);
        assert!(files[1].selected);
        assert_eq!(files[1].length_bytes, 2048);

        // Removing the task cleans up the managed copy.
        app.remove_download(id, false);
        assert!(!managed_path.exists());
        assert!(app.service.list_downloads().is_empty());
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn magnet_resolved_metadata_persists_and_restores_file_list_offline() {
        use crate::adapters::persistence::SqliteStore;

        let dir = std::env::temp_dir().join(format!(
            "biotorrent-magnet-meta-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let data_dir = dir.join("profile");
        let db_path = data_dir.join("biotorrent.db");
        std::fs::create_dir_all(&data_dir).expect("mkdir");
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

        let id = {
            let service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
            let mut app = DesktopApp::new(service);
            app.auto_fetch_artwork = false;
            app.runtime = None;
            app.os_paths.data_dir = data_dir.clone();
            let id = app.service.add_magnet_download(magnet).expect("add magnet");
            let entries = vec![
                TorrentFileEntry {
                    index: 0,
                    relative_path: String::from("part1.bin"),
                    length_bytes: 512,
                    selected: true,
                },
                TorrentFileEntry {
                    index: 1,
                    relative_path: String::from("part2.bin"),
                    length_bytes: 1536,
                    selected: true,
                },
            ];
            app.resolved_meta_tx
                .try_send((id, String::from("Resolved Archive"), entries))
                .expect("send resolved meta");
            assert!(app.drain_transfer_events());
            let dl = &app.service.list_downloads()[0];
            assert_eq!(dl.name(), "Resolved Archive");
            assert_eq!(dl.bytes_total(), Some(2048));
            assert_eq!(app.snapshot().downloads[0].files.len(), 2);

            app.toggle_torrent_file(id, 0, false);
            assert!(!app.torrent_files.get(&id).expect("files")[0].selected);
            id
        };

        let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
        let app = DesktopApp::new(reopened);
        let dl = &app.service.list_downloads()[0];
        assert_eq!(dl.name(), "Resolved Archive");
        let files = app.torrent_files.get(&id).expect("restored magnet files");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].relative_path, "part1.bin");
        assert!(!files[0].selected);
        assert_eq!(files[1].relative_path, "part2.bin");
        assert!(files[1].selected);
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn confirm_pending_torrent_preserves_preview_on_unreadable_source_and_empty_selection() {
        let dir = std::env::temp_dir().join(format!(
            "biotorrent-torrent-edge-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let data_dir = dir.join("profile");
        let external = dir.join("missing.torrent");
        std::fs::create_dir_all(&data_dir).expect("mkdir");
        std::fs::write(
            &external,
            make_synthetic_multifile_torrent("Edge", &[("a.bin", 64)]),
        )
        .expect("write");

        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.runtime = None;
        app.os_paths.data_dir = data_dir.clone();
        app.open_torrent_preview(&external);
        app.confirm_pending_torrent(&[]);
        assert!(app.pending_torrent.is_some());
        assert!(app.last_error.is_some());

        std::fs::remove_file(&external).expect("delete before confirm");
        app.confirm_pending_torrent(&[0]);
        assert!(app.pending_torrent.is_some());
        assert!(app.last_error.is_some());
        assert!(app.service.list_downloads().is_empty());
        assert!(!data_dir.join("torrent-imports").exists());
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn resolved_metadata_for_removed_torrent_is_ignored() {
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.runtime = None;
        app.resolved_meta_tx
            .try_send((
                DownloadId::new(999),
                String::from("Ghost"),
                vec![TorrentFileEntry {
                    index: 0,
                    relative_path: String::from("ghost.bin"),
                    length_bytes: 10,
                    selected: true,
                }],
            ))
            .expect("send stale");
        assert!(!app.drain_transfer_events());
        assert!(app.torrent_files.is_empty());
        assert!(app.service.list_downloads().is_empty());
    }

    struct FailingSaveStore(InMemoryStore);

    impl DownloadStore for FailingSaveStore {
        fn next_id(&mut self) -> Result<DownloadId, String> {
            self.0.next_id()
        }

        fn save(&mut self, _download: Download) -> Result<(), String> {
            Err(String::from("disk full"))
        }

        fn list(&self) -> &[Download] {
            self.0.list()
        }

        fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
            self.0.get_mut(id)
        }

        fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
            self.0.remove(id)
        }
    }

    struct FailingTorrentMetaStore {
        inner: InMemoryStore,
        fail_files: bool,
        fail_selection: bool,
    }

    impl DownloadStore for FailingTorrentMetaStore {
        fn next_id(&mut self) -> Result<DownloadId, String> {
            self.inner.next_id()
        }

        fn save(&mut self, download: Download) -> Result<(), String> {
            self.inner.save(download)
        }

        fn list(&self) -> &[Download] {
            self.inner.list()
        }

        fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
            self.inner.get_mut(id)
        }

        fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
            self.inner.remove(id)
        }

        fn save_torrent_files(
            &mut self,
            id: DownloadId,
            files: &[TorrentFileEntry],
        ) -> Result<(), String> {
            self.inner.save_torrent_files(id, files)
        }

        fn load_torrent_files(
            &self,
            id: DownloadId,
        ) -> Result<Option<Vec<TorrentFileEntry>>, String> {
            if self.fail_files {
                Err(String::from("torrent files read failed"))
            } else {
                self.inner.load_torrent_files(id)
            }
        }

        fn save_torrent_selection(
            &mut self,
            id: DownloadId,
            selected: &[usize],
        ) -> Result<(), String> {
            self.inner.save_torrent_selection(id, selected)
        }

        fn load_torrent_selection(&self, id: DownloadId) -> Result<Option<Vec<usize>>, String> {
            if self.fail_selection {
                Err(String::from("torrent selection read failed"))
            } else {
                self.inner.load_torrent_selection(id)
            }
        }
    }

    #[test]
    fn confirm_pending_torrent_reuses_managed_copy_and_preserves_shared_copy() {
        let dir = std::env::temp_dir().join(format!(
            "biotorrent-torrent-reuse-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let data_dir = dir.join("profile");
        let external = dir.join("shared.torrent");
        std::fs::create_dir_all(&data_dir).expect("mkdir");
        std::fs::write(
            &external,
            make_synthetic_multifile_torrent("Shared", &[("a.bin", 64)]),
        )
        .expect("write");

        let managed = drops::copy_external_torrent_to_managed(&data_dir, &external).expect("stage");
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.runtime = None;
        app.os_paths.data_dir = data_dir.clone();
        app.save_dir = dir.to_string_lossy().into_owned();

        // Confirming an already-managed path reuses it without duplicating.
        app.open_torrent_preview(&managed);
        app.confirm_pending_torrent(&[0]);
        assert_eq!(app.service.list_downloads().len(), 1);
        assert_eq!(
            app.service.list_downloads()[0].source_url(),
            managed.to_str()
        );
        let id1 = app.service.list_downloads()[0].id();
        let imports: Vec<_> = std::fs::read_dir(data_dir.join("torrent-imports"))
            .expect("read imports")
            .collect();
        assert_eq!(imports.len(), 1);

        // Removing one task while another still references the same managed file keeps it.
        let id2 = app
            .service
            .add_torrent_file_download_with_name(&managed, Some("Shared Duplicate"))
            .expect("add second");
        app.remove_download(id1, false);
        assert!(managed.is_file());
        app.remove_download(id2, false);
        assert!(!managed.exists());

        // When created_copy == true and store.save fails, the newly created copy is cleaned up.
        let mut failing_app =
            DesktopApp::new(AppService::new(FailingSaveStore(InMemoryStore::new())));
        failing_app.auto_fetch_artwork = false;
        failing_app.runtime = None;
        failing_app.os_paths.data_dir = data_dir.clone();
        failing_app.open_torrent_preview(&external);
        failing_app.confirm_pending_torrent(&[0]);
        assert!(failing_app.pending_torrent.is_some());
        assert!(
            failing_app
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("disk full"))
        );
        let remaining: Vec<_> = std::fs::read_dir(data_dir.join("torrent-imports"))
            .expect("read imports")
            .collect();
        assert!(remaining.is_empty());

        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn drain_resolved_metadata_preserves_selection_and_restore_records_store_errors() {
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let entries = || {
            vec![
                TorrentFileEntry {
                    index: 0,
                    relative_path: String::from("one.bin"),
                    length_bytes: 100,
                    selected: true,
                },
                TorrentFileEntry {
                    index: 1,
                    relative_path: String::from("two.bin"),
                    length_bytes: 200,
                    selected: true,
                },
            ]
        };

        // Case 1: existing selection in app.torrent_files is preserved.
        let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
        app.auto_fetch_artwork = false;
        app.runtime = None;
        let id = app.service.add_magnet_download(magnet).expect("add magnet");
        app.torrent_files.insert(
            id,
            vec![
                TorrentFileEntry {
                    index: 0,
                    relative_path: String::from("one.bin"),
                    length_bytes: 100,
                    selected: false,
                },
                TorrentFileEntry {
                    index: 1,
                    relative_path: String::from("two.bin"),
                    length_bytes: 200,
                    selected: true,
                },
            ],
        );
        app.resolved_meta_tx
            .try_send((id, String::from("FromMemory"), entries()))
            .expect("send meta");
        assert!(app.drain_transfer_events());
        assert!(!app.torrent_files[&id][0].selected);
        assert!(app.torrent_files[&id][1].selected);

        // Case 2: fallback selection from service.load_torrent_selection is preserved.
        app.torrent_files.remove(&id);
        app.service.save_torrent_selection(id, &[0]);
        app.resolved_meta_tx
            .try_send((id, String::from("FromStore"), entries()))
            .expect("send meta");
        assert!(app.drain_transfer_events());
        assert!(app.torrent_files[&id][0].selected);
        assert!(!app.torrent_files[&id][1].selected);

        // Case 3: restore_persisted_metadata records load_torrent_files error.
        let mut files_err_service = AppService::new(FailingTorrentMetaStore {
            inner: InMemoryStore::new(),
            fail_files: true,
            fail_selection: false,
        });
        files_err_service
            .add_magnet_download(magnet)
            .expect("add magnet");
        let (_, _, _, err) = restore_persisted_metadata(&files_err_service);
        assert_eq!(err.as_deref(), Some("torrent files read failed"));

        // Case 4: restore_persisted_metadata records load_torrent_selection error.
        let mut sel_err_service = AppService::new(FailingTorrentMetaStore {
            inner: InMemoryStore::new(),
            fail_files: false,
            fail_selection: true,
        });
        let sid = sel_err_service
            .add_magnet_download(magnet)
            .expect("add magnet");
        sel_err_service.save_torrent_files(sid, &entries());
        let (_, _, _, err) = restore_persisted_metadata(&sel_err_service);
        assert_eq!(err.as_deref(), Some("torrent selection read failed"));
    }
}
