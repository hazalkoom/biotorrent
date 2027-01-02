//! Serialized view-state DTOs and incoming WebView command messages.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::adapters::artwork::ArtworkCandidate;
use crate::adapters::os::AppPaths;
use crate::ui::bridge::{DownloadCardDto, NetworkPolicyDto, PendingTorrentDto, SectionCountsDto};

use super::drops::{self, DropReason};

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
pub(super) enum DesktopCommand {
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
    InstallBrowserHosts,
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
