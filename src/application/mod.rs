//! Application use cases and port traits.
//!
//! This layer orchestrates domain entities through abstract traits ("ports") such as
//! [`DownloadStore`]. Because the application layer depends only on traits—not on SQLite,
//! `reqwest`, or `librqbit`—we can swap storage or transfer engines without rewriting use cases.
//!
//! Express.js mental model:
//! - [`DownloadStore`] is like a repository/DAO interface (`UserRepo`).
//! - [`AppService`] is like your Express service layer (`downloadService.ts`), which validates
//!   inputs and calls the repository, while keeping HTTP/UI framework details outside.

use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::domain::network::{
    ConnectionConfig, KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy,
    evaluate_kill_switch, validate_proxy_url,
};
use crate::domain::quota::{QueuePolicy, QuotaPolicy, QuotaStatus, QuotaTracker, TrafficDirection};
use crate::domain::schedule::{
    LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy, Weekday, evaluate_schedules,
};
use crate::domain::{
    DomainError, Download, DownloadId, DownloadKind, HttpResumeMeta, Priority, TorrentFileEntry,
    TransferEvent, summarize_torrent_files,
};

/// Explicit user choice for what happens to downloaded files when removing a task.
///
/// Using a two-variant `enum` instead of a `delete_files: bool` parameter prevents callers
/// from accidentally passing `true` vs `false` backwards at call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveMode {
    /// Remove the task entry from the queue while keeping any files on disk.
    KeepFiles,
    /// Remove the task entry and delete any associated files on disk.
    DeleteFiles,
}

/// User-configurable UI and global rate-limit preferences persisted across restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPreferences {
    /// UI theme identifier (`"dark"` or `"light"`).
    pub theme: String,
    /// Optional custom download directory override (`None` = OS default Downloads folder).
    pub save_dir: Option<String>,
    /// Whether automatic cover-artwork lookup is enabled.
    pub auto_fetch_artwork: bool,
    /// Optional global download speed cap in bytes per second (`None` = unlimited).
    pub download_limit_bps: Option<u64>,
    /// Optional global upload speed cap in bytes per second (`None` = unlimited).
    pub upload_limit_bps: Option<u64>,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            theme: String::from("dark"),
            save_dir: None,
            auto_fetch_artwork: true,
            download_limit_bps: None,
            upload_limit_bps: None,
        }
    }
}

/// Port for deleting a download task's local files when removed with [`RemoveMode::DeleteFiles`].
pub trait FileCleaner {
    /// Removes only recorded artifacts. The task’s output directory overrides the current default.
    ///
    /// `final_path` carries the exact resolved destination path recorded on completion (for
    /// example a collision-renamed file like `sample (1).bin`), when known.
    ///
    /// # Errors
    ///
    /// Returns an error string if an existing file or directory cannot be removed. Missing files
    /// must be treated as already deleted (`Ok(())`).
    fn delete_download_files(
        &self,
        download: &Download,
        save_dir: &Path,
        final_path: Option<&Path>,
    ) -> Result<(), String>;
}

/// Default local-filesystem implementation of [`FileCleaner`].
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalFileCleaner;

fn remove_file_if_exists(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to delete '{}': {err}", path.display())),
    }
}

impl LocalFileCleaner {
    /// Captures an opaque key for comparing a completed HTTP output with its current file.
    /// Returns no key when the path is missing. Never follows a symlink or reads the payload.
    ///
    /// # Errors
    /// Returns an error if the file cannot be inspected, is not regular or has the wrong size.
    pub fn file_identity(path: &Path, bytes: u64) -> Result<Option<String>, String> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("Cannot inspect HTTP output: {err}")),
        };
        Self::metadata_identity(&metadata, bytes).map(Some)
    }

    pub(crate) fn metadata_identity(
        metadata: &std::fs::Metadata,
        bytes: u64,
    ) -> Result<String, String> {
        if !metadata.is_file() || metadata.len() != bytes {
            return Err(String::from("HTTP output has changed. Use Keep Files."));
        }
        let modified = metadata
            .modified()
            .map_err(|err| format!("Cannot read HTTP output modification time: {err}"))?;
        let stamp = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|err| format!("Invalid HTTP output modification time: {err}"))?
            .as_nanos();
        #[cfg(unix)]
        let key = {
            use std::os::unix::fs::MetadataExt;
            format!("unix-{}-{}", metadata.dev(), metadata.ino())
        };
        #[cfg(not(unix))]
        let key = {
            let created = metadata
                .created()
                .map_err(|err| format!("Cannot read HTTP output creation time: {err}"))?;
            let created = created
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|err| format!("Invalid HTTP output creation time: {err}"))?
                .as_nanos();
            format!("created-{created}")
        };
        Ok(format!("{key}-{bytes}-{stamp}"))
    }
}

impl FileCleaner for LocalFileCleaner {
    fn delete_download_files(
        &self,
        download: &Download,
        save_dir: &Path,
        final_path: Option<&Path>,
    ) -> Result<(), String> {
        match download.kind() {
            DownloadKind::Http => {
                if download.status() == crate::domain::DownloadStatus::Completed {
                    if let Some(path) = final_path.filter(|path| {
                        path.is_absolute()
                            && path.parent() == Some(save_dir)
                            && Some(*path) == download.http_output()
                    }) {
                        let Some(identity) = Self::file_identity(path, download.bytes_done())?
                        else {
                            return Ok(());
                        };
                        if download.http_file_identity() == Some(identity.as_str()) {
                            return remove_file_if_exists(path);
                        }
                    }
                    return Err(String::from(
                        "Cannot verify the completed HTTP file. Use Keep Files and remove the file manually.",
                    ));
                }
                let Some(part) = download.http_output() else {
                    if download.status() != crate::domain::DownloadStatus::Queued
                        || download.bytes_done() > 0
                    {
                        return Err(String::from(
                            "Cannot verify the HTTP partial file. Use Keep Files and remove the file manually.",
                        ));
                    }
                    return Ok(());
                };
                if !download.has_valid_http_partial() || part.parent() != Some(save_dir) {
                    return Err(String::from(
                        "Cannot verify the HTTP partial file. Use Keep Files.",
                    ));
                }
                remove_file_if_exists(part)?;
                remove_file_if_exists(&part.with_extension("part.segs"))?;
                remove_file_if_exists(&part.with_extension("part.segs.tmp"))
            }
            // The engine may store multiple files directly in a shared directory.
            // A display name cannot identify which files belong to this task.
            DownloadKind::Torrent => Err(String::from(
                "Cannot verify torrent files without a managed session. Use Remove and keep files, or delete the files manually.",
            )),
        }
    }
}

/// Errors returned by application-layer use cases.
///
/// Separating `AppError` from `DomainError` lets the application layer express "record not found"
/// (a lookup concern) and persistence failures alongside pure domain validation/transition errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppError {
    /// A domain invariant or state-transition rule failed.
    Domain(DomainError),
    /// No download with the given [`DownloadId`] exists in the store.
    NotFound(DownloadId),
    /// Reading from or writing to durable storage failed.
    Storage(String),
    /// Removing associated on-disk files failed or lacked a target save directory.
    Cleanup(String),
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(err) => write!(f, "{err}"),
            Self::NotFound(id) => write!(f, "download {id} was not found"),
            Self::Storage(err) => write!(f, "storage error: {err}"),
            Self::Cleanup(err) => write!(f, "file cleanup error: {err}"),
        }
    }
}

impl std::error::Error for AppError {}

// Implementing `From<DomainError>` lets us use `?` on functions returning `Result<_, DomainError>`
// inside methods returning `Result<_, AppError>`.
impl From<DomainError> for AppError {
    fn from(err: DomainError) -> Self {
        Self::Domain(err)
    }
}

/// Persistence port for storing and retrieving download tasks.
///
/// Adapters (such as an in-memory store for tracer-bullet/tests or SQLite in production)
/// implement this trait. All I/O-backed operations return `Result` so storage failures are
/// surfaced instead of silently letting memory diverge from disk.
pub trait DownloadStore {
    /// Allocates the next unique [`DownloadId`].
    ///
    /// # Errors
    ///
    /// Returns an error string if the store cannot allocate a durable unique ID.
    fn next_id(&mut self) -> Result<DownloadId, String>;

    /// Persists a newly created or updated [`Download`].
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails; implementations must not retain the
    /// unsaved item in memory on error.
    fn save(&mut self, download: Download) -> Result<(), String>;

    /// Returns a borrowed slice of all stored downloads.
    fn list(&self) -> &[Download];

    /// Returns a mutable reference to the download with `id`, or `None` if it does not exist.
    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download>;

    /// Removes and returns the download with `id`, or `Ok(None)` if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error string if durable deletion fails; implementations must retain the item in
    /// memory if the durable delete did not commit.
    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String>;

    /// Takes any cleanup warning from the last committed removal. A warning means the
    /// task is gone even though some associated metadata or credentials may remain.
    fn take_removal_warning(&mut self) -> Option<String> {
        None
    }

    /// Flushes in-memory changes for `id` to durable storage (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if the durable update fails.
    fn persist(&mut self, _id: DownloadId) -> Result<(), String> {
        Ok(())
    }

    /// Persists HTTP `ETag` / `Last-Modified` resume validators for `id`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the durable update fails.
    fn save_resume_meta(&mut self, _id: DownloadId, _meta: &HttpResumeMeta) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted HTTP resume validators for `id`, if any.
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_resume_meta(&self, _id: DownloadId) -> Result<Option<HttpResumeMeta>, String> {
        Ok(None)
    }

    /// Saves a confirmed preview with its selection. Durable stores must retain the exact
    /// bytes independently of the source path. Memory-only stores keep the task for this run.
    ///
    /// # Errors
    /// Returns an error if the managed copy or the task cannot be saved.
    fn save_torrent_import(
        &mut self,
        download: Download,
        _bytes: &[u8],
        _indices: &[usize],
    ) -> Result<(), String> {
        self.save(download)
    }

    /// Returns the durable metainfo destination, or no destination for a memory-only store.
    fn torrent_import_destination(&self, _id: DownloadId) -> Option<PathBuf> {
        None
    }

    /// Commits a metainfo file already prepared by a background worker with its selection.
    /// Durable stores verify ownership and save the task and selection atomically. Memory-only
    /// stores keep the task for this run. The caller validates indices against the preview.
    ///
    /// # Errors
    /// Returns an error if ownership cannot be verified or the transaction fails.
    fn save_prepared_torrent_import(
        &mut self,
        download: Download,
        _indices: &[usize],
        _identity: Option<&str>,
    ) -> Result<(), String> {
        self.save(download)
    }

    /// Checks ownership before reusing managed metadata. Legacy file sources have no stamp.
    ///
    /// # Errors
    /// Returns an error if a managed file is missing, replaced or unverifiable.
    fn validate_torrent_source(&self, _id: DownloadId, _path: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Persists resolved magnet display data and the initial selection as one unit.
    ///
    /// # Errors
    /// Returns an error on serialization or storage failure.
    fn save_magnet_metadata(
        &mut self,
        _download: &Download,
        _files: &[TorrentFileEntry],
    ) -> Result<(), String> {
        Ok(())
    }

    /// Loads the resolved magnet file list in metadata order, before applying selection.
    ///
    /// # Errors
    /// Returns an error if the store cannot read or decode the listing.
    fn load_magnet_files(&self, _id: DownloadId) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        Ok(None)
    }

    /// Persists the selected file indices for a torrent download.
    ///
    /// # Errors
    ///
    /// Returns an error string if serialization or durable persistence fails.
    fn save_torrent_selection(
        &mut self,
        _id: DownloadId,
        _indices: &[usize],
    ) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted file indices for a `.torrent` download, if any.
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store or decoding the JSON fails.
    fn load_torrent_selection(&self, _id: DownloadId) -> Result<Option<Vec<usize>>, String> {
        Ok(None)
    }

    /// Persists aggregate bandwidth quota counters (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if the durable upsert fails.
    fn save_quota(&mut self, _tracker: &QuotaTracker) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted bandwidth quota counters (defaults to zero for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_quota(&self) -> Result<QuotaTracker, String> {
        Ok(QuotaTracker::default())
    }

    /// Persists the user's network privacy & VPN kill-switch policy (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_network_policy(&mut self, _policy: &NetworkPolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted network privacy & VPN kill-switch policy (defaults to disabled).
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_network_policy(&self) -> Result<NetworkPolicy, String> {
        Ok(NetworkPolicy::default())
    }

    /// Persists an optional local TMDB API key or v4 read token (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if storing or removing the credential fails.
    fn save_tmdb_token(&mut self, _token: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    /// Loads an optional local TMDB API key or v4 read token (defaults to `None`).
    ///
    /// # Errors
    ///
    /// Returns an error string if reading from the credential store fails.
    fn load_tmdb_token(&self) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Persists user speed, connectivity, and quota-safety settings (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_connection_config(&mut self, _config: &ConnectionConfig) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted speed, connectivity, and quota-safety settings.
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_connection_config(&self) -> Result<ConnectionConfig, String> {
        Ok(ConnectionConfig::default())
    }

    /// Persists the user's monthly [`QuotaPolicy`] (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_quota_policy(&mut self, _policy: &QuotaPolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted monthly [`QuotaPolicy`].
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_quota_policy(&self) -> Result<QuotaPolicy, String> {
        Ok(QuotaPolicy::default())
    }

    /// Persists the user's queue concurrency [`QueuePolicy`] (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_queue_policy(&mut self, _policy: QueuePolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted queue concurrency [`QueuePolicy`].
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_queue_policy(&self) -> Result<QueuePolicy, String> {
        Ok(QueuePolicy::default())
    }

    /// Persists the user's post-completion [`SeedingPolicy`] (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_seeding_policy(&mut self, _policy: SeedingPolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted post-completion [`SeedingPolicy`].
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_seeding_policy(&self) -> Result<SeedingPolicy, String> {
        Ok(SeedingPolicy::default())
    }

    /// Persists UI and global rate-limit [`UiPreferences`] (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_ui_preferences(&mut self, _prefs: &UiPreferences) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted UI and global rate-limit [`UiPreferences`].
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_ui_preferences(&self) -> Result<UiPreferences, String> {
        Ok(UiPreferences::default())
    }

    /// Persists a new [`ScheduleRule`] and returns a unique, nonzero ID.
    /// Memory stores use the ID proposed by [`AppService`].
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn save_schedule(&mut self, rule: &ScheduleRule) -> Result<u64, String> {
        Ok(rule.id)
    }

    /// Updates `enabled` on an existing persisted [`ScheduleRule`] (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable persistence fails.
    fn update_schedule_enabled(&mut self, _id: u64, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    /// Loads all persisted [`ScheduleRule`] entries (defaults to empty for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if querying the backing store fails.
    fn load_schedules(&self) -> Result<Vec<ScheduleRule>, String> {
        Ok(Vec::new())
    }

    /// Deletes a persisted [`ScheduleRule`] by `id` (no-op for memory stores).
    ///
    /// # Errors
    ///
    /// Returns an error string if durable deletion fails.
    fn delete_schedule(&mut self, _id: u64) -> Result<(), String> {
        Ok(())
    }
}

/// Uses a startup default when optional persisted state cannot be loaded, retaining the first
/// storage error so the UI can report it instead of silently hiding the failure.
fn load_or_default<T>(
    result: Result<T, String>,
    default: T,
    first_storage_error: &mut Option<String>,
) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            if first_storage_error.is_none() {
                *first_storage_error = Some(error);
            }
            default
        }
    }
}

/// Coordinates user-facing download operations using a [`DownloadStore`] implementation.
///
/// Generic over `S: DownloadStore` so callers can plug in any concrete store at startup
/// (static dispatch with zero heap boxing overhead).
pub struct AppService<S: DownloadStore> {
    store: S,
    quota: QuotaTracker,
    quota_policy: QuotaPolicy,
    queue_policy: QueuePolicy,
    seeding_policy: SeedingPolicy,
    network_policy: NetworkPolicy,
    connection_config: ConnectionConfig,
    ui_preferences: UiPreferences,
    tmdb_token: Option<String>,
    schedules: Vec<ScheduleRule>,
    next_schedule_id: u64,
    last_storage_error: Option<String>,
}

impl<S: DownloadStore> AppService<S> {
    /// Creates a new [`AppService`] owning the given `store` and loading persisted state.
    ///
    /// Any read error encountered while loading initial state is recorded in
    /// [`Self::last_storage_error`] instead of being discarded silently.
    pub fn new(store: S) -> Self {
        let mut last_storage_error = None;
        let quota = load_or_default(
            store.load_quota(),
            QuotaTracker::default(),
            &mut last_storage_error,
        );
        let network_policy = load_or_default(
            store.load_network_policy(),
            NetworkPolicy::default(),
            &mut last_storage_error,
        );
        let connection_config = load_or_default(
            store.load_connection_config(),
            ConnectionConfig::default(),
            &mut last_storage_error,
        )
        .normalized();
        let quota_policy = load_or_default(
            store.load_quota_policy(),
            QuotaPolicy::default(),
            &mut last_storage_error,
        );
        let queue_policy = load_or_default(
            store.load_queue_policy(),
            QueuePolicy::default(),
            &mut last_storage_error,
        );
        let seeding_policy = load_or_default(
            store.load_seeding_policy(),
            SeedingPolicy::default(),
            &mut last_storage_error,
        );
        let ui_preferences = load_or_default(
            store.load_ui_preferences(),
            UiPreferences::default(),
            &mut last_storage_error,
        );
        let schedules =
            load_or_default(store.load_schedules(), Vec::new(), &mut last_storage_error);
        let next_schedule_id = schedules
            .iter()
            .map(|r| r.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let tmdb_token = load_or_default(store.load_tmdb_token(), None, &mut last_storage_error);
        Self {
            store,
            quota,
            quota_policy,
            queue_policy,
            seeding_policy,
            network_policy,
            connection_config,
            ui_preferences,
            tmdb_token,
            schedules,
            next_schedule_id,
            last_storage_error,
        }
    }

    /// Returns the most recent storage error recorded by non-Result operations, if any.
    pub fn last_storage_error(&self) -> Option<&str> {
        self.last_storage_error.as_deref()
    }

    /// Returns and clears the most recent recorded storage error, if any.
    pub fn take_storage_error(&mut self) -> Option<String> {
        self.last_storage_error.take()
    }

    fn record_result(&mut self, res: Result<(), String>) -> bool {
        if let Err(err) = res {
            self.last_storage_error = Some(err);
            return false;
        }
        true
    }

    /// Returns the active [`ConnectionConfig`].
    pub const fn connection_config(&self) -> ConnectionConfig {
        self.connection_config
    }

    /// Normalizes and persists `config` into storage before updating in-memory state.
    ///
    /// # Errors
    ///
    /// Returns an error string if persisting `config` fails.
    pub fn set_connection_config(&mut self, config: ConnectionConfig) -> Result<(), String> {
        let normalized = config.normalized();
        self.store.save_connection_config(&normalized)?;
        self.connection_config = normalized;
        Ok(())
    }

    /// Returns the locally configured TMDB API key or v4 Read Access Token, if any.
    pub fn tmdb_token(&self) -> Option<&str> {
        self.tmdb_token.as_deref()
    }

    /// Persists or clears the local TMDB API key / Read Access Token before updating memory.
    ///
    /// # Errors
    ///
    /// Returns an error string if updating the credential store fails.
    pub fn set_tmdb_token(&mut self, token: Option<String>) -> Result<(), String> {
        let normalized = token.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        self.store.save_tmdb_token(normalized.as_deref())?;
        self.tmdb_token = normalized;
        Ok(())
    }

    /// Returns the active [`NetworkPolicy`].
    pub const fn network_policy(&self) -> &NetworkPolicy {
        &self.network_policy
    }

    /// Validates, normalizes, and persists `policy` into storage before updating memory.
    ///
    /// # Errors
    ///
    /// Returns an error string when `policy.proxy_url` is malformed, uses an unsupported scheme,
    /// embeds plain-text credentials, or fails to persist.
    pub fn set_network_policy(&mut self, mut policy: NetworkPolicy) -> Result<(), String> {
        policy.required_interface = policy
            .required_interface
            .take()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        policy.proxy_url = match policy.proxy_url.take() {
            Some(raw) if !raw.trim().is_empty() => Some(validate_proxy_url(&raw)?),
            _ => None,
        };
        self.store.save_network_policy(&policy)?;
        self.network_policy = policy;
        Ok(())
    }

    /// Evaluates the active [`NetworkPolicy`] against the supplied OS interface snapshots.
    pub fn evaluate_kill_switch(&self, interfaces: &[NetworkInterfaceInfo]) -> KillSwitchDecision {
        evaluate_kill_switch(&self.network_policy, interfaces)
    }

    fn register_download(
        &mut self,
        build: impl FnOnce(DownloadId) -> Result<Download, DomainError>,
    ) -> Result<DownloadId, AppError> {
        let id = self.store.next_id().map_err(AppError::Storage)?;
        let download = build(id)?;
        self.store.save(download).map_err(AppError::Storage)?;
        Ok(id)
    }

    /// Validates and registers a new download task, returning its assigned [`DownloadId`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Domain`] if validation fails or [`AppError::Storage`] if persistence
    /// fails.
    pub fn add_download(
        &mut self,
        name: impl Into<String>,
        kind: DownloadKind,
    ) -> Result<DownloadId, AppError> {
        self.register_download(|id| Download::new(id, name, kind))
    }

    /// Validates an HTTP/HTTPS URL and registers a new download task.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Domain`] for invalid/unsupported URLs or [`AppError::Storage`] if
    /// persistence fails.
    pub fn add_http_download(
        &mut self,
        url: &str,
        name_override: Option<&str>,
    ) -> Result<DownloadId, AppError> {
        self.register_download(|id| Download::with_url(id, url, name_override))
    }

    /// Validates a magnet URI and registers a new BitTorrent download task.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Domain`] for an invalid magnet URI or [`AppError::Storage`] if
    /// persistence fails.
    pub fn add_magnet_download(&mut self, magnet_uri: &str) -> Result<DownloadId, AppError> {
        self.register_download(|id| Download::with_magnet(id, magnet_uri))
    }

    /// Registers only a confirmed preview, including the initial selection and byte total.
    #[cfg(test)]
    pub(crate) fn import_torrent(
        &mut self,
        path: &Path,
        name: &str,
        bytes: &[u8],
        indices: &[usize],
        total: u64,
    ) -> Result<DownloadId, AppError> {
        let id = self.store.next_id().map_err(AppError::Storage)?;
        let mut download = Download::with_torrent_file_named(id, path, Some(name))?;
        download.update_selected_progress(None, total);
        self.store
            .save_torrent_import(download, bytes, indices)
            .map_err(AppError::Storage)?;
        Ok(id)
    }

    pub(crate) fn reserve_torrent_import(
        &mut self,
        staged_path: &Path,
        name: &str,
        total: u64,
    ) -> Result<Download, AppError> {
        let id = self.store.next_id().map_err(AppError::Storage)?;
        let destination = self.store.torrent_import_destination(id);
        let path = destination.as_deref().unwrap_or(staged_path);
        if path.to_str().is_none() {
            return Err(AppError::Storage(
                "Torrent cache path must be valid UTF-8.".into(),
            ));
        }
        let mut download = Download::with_torrent_file_named(id, path, Some(name))?;
        download.update_selected_progress(None, total);
        Ok(download)
    }

    pub(crate) fn commit_torrent_import(
        &mut self,
        download: Download,
        indices: &[usize],
        identity: Option<&str>,
    ) -> Result<DownloadId, AppError> {
        let id = download.id();
        self.store
            .save_prepared_torrent_import(download, indices, identity)
            .map_err(AppError::Storage)?;
        Ok(id)
    }

    pub(crate) fn validate_torrent_source(
        &self,
        id: DownloadId,
        path: &Path,
    ) -> Result<(), String> {
        self.store.validate_torrent_source(id, path)
    }

    pub(crate) fn resolve_magnet(
        &mut self,
        id: DownloadId,
        name: &str,
        files: &[TorrentFileEntry],
    ) -> Result<(), AppError> {
        let mut download = self
            .store
            .list()
            .iter()
            .find(|dl| {
                dl.id() == id
                    && dl.kind() == DownloadKind::Torrent
                    && dl
                        .source_url()
                        .is_some_and(|url| url.starts_with("magnet:?"))
            })
            .cloned()
            .ok_or(AppError::NotFound(id))?;
        download.record_magnet_metadata(name, summarize_torrent_files(files).selected_bytes);
        self.store
            .save_magnet_metadata(&download, files)
            .map_err(AppError::Storage)?;
        *self.store.get_mut(id).ok_or(AppError::NotFound(id))? = download;
        Ok(())
    }

    pub(crate) fn load_magnet_files(
        &self,
        id: DownloadId,
    ) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        self.store.load_magnet_files(id)
    }

    /// Validates a local `.torrent` path and registers a new BitTorrent download task.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Domain`] for an invalid path or [`AppError::Storage`] if persistence
    /// fails.
    pub fn add_torrent_file_download(&mut self, path: &Path) -> Result<DownloadId, AppError> {
        self.add_torrent_file_download_with_name(path, None)
    }

    /// Validates a local `.torrent` path and registers a BitTorrent download task using
    /// `name_override` (typically extracted from parsed `.torrent` metadata) when provided.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::Domain`] for an invalid path or [`AppError::Storage`] if persistence
    /// fails.
    pub fn add_torrent_file_download_with_name(
        &mut self,
        path: &Path,
        name_override: Option<&str>,
    ) -> Result<DownloadId, AppError> {
        self.register_download(|id| Download::with_torrent_file_named(id, path, name_override))
    }

    /// Applies a [`TransferEvent`] from a background worker to the matching domain record
    /// and updates incremental HTTP payload quota counters from actual network bytes. BitTorrent
    /// payload totals are sampled from monotonic session counters by the desktop controller.
    ///
    /// Stale events targeting tasks in incompatible statuses (for example, late `Progress`
    /// events after `Pause`, `Stop`, `Completed`, or `Failed`) are ignored and return `false`.
    pub fn apply_transfer_event(&mut self, event: &TransferEvent) -> bool {
        self.apply_worker_event(event, false)
    }

    /// Only the controller knows whether an event came from the last cancelling worker.
    pub(crate) fn apply_worker_event(&mut self, event: &TransferEvent, draining: bool) -> bool {
        if draining && self.account_draining_http_event(event) {
            return false;
        }
        match event {
            TransferEvent::Progress(prog) => self.apply_progress_event(prog),
            TransferEvent::Completed {
                id,
                final_path,
                http_file_identity,
                bytes_total,
                downloaded_delta,
            } => self.apply_completed_event(
                *id,
                final_path,
                http_file_identity.as_ref(),
                *bytes_total,
                *downloaded_delta,
                draining,
            ),
            TransferEvent::Paused {
                id,
                bytes_done,
                resume_meta,
                downloaded_delta,
            } => {
                self.apply_paused_event(*id, *bytes_done, resume_meta, *downloaded_delta, draining)
            }
            TransferEvent::Failed {
                id,
                error,
                downloaded_delta,
            } => self.apply_failed_event(*id, error, *downloaded_delta),
        }
    }

    fn account_draining_http_event(&mut self, event: &TransferEvent) -> bool {
        use crate::domain::DownloadStatus;
        let (id, delta) = match event {
            TransferEvent::Progress(prog) => (prog.id, prog.downloaded_delta),
            TransferEvent::Completed {
                id,
                downloaded_delta,
                ..
            }
            | TransferEvent::Paused {
                id,
                downloaded_delta,
                ..
            }
            | TransferEvent::Failed {
                id,
                downloaded_delta,
                ..
            } => (*id, *downloaded_delta),
        };
        // Stop and Keep Files take effect immediately. In-flight payload still counts,
        // even when the task no longer exists. A promoted file still needs recording.
        let account_only = match self.store.get_mut(id) {
            None => true,
            Some(dl) if dl.kind() == DownloadKind::Http => match event {
                TransferEvent::Completed { .. } => false,
                TransferEvent::Paused { .. } => dl.status() == DownloadStatus::Stopped,
                TransferEvent::Progress(_) | TransferEvent::Failed { .. } => !dl.is_active(),
            },
            Some(_) => false,
        };
        if !account_only {
            return false;
        }
        self.quota
            .record(DownloadKind::Http, TrafficDirection::Download, delta);
        if !matches!(event, TransferEvent::Progress(_)) {
            self.persist_quota();
        }
        true
    }

    fn apply_progress_event(&mut self, prog: &crate::domain::TransferProgress) -> bool {
        let Some(dl) = self.store.get_mut(prog.id) else {
            return false;
        };
        if !dl.is_active() {
            return false;
        }
        let kind = dl.kind();
        let speed = if prog.is_checking {
            0
        } else {
            prog.speed_bytes_per_sec
        };
        dl.update_progress(prog.bytes_done, prog.bytes_total, speed);
        dl.set_checking(prog.is_checking);
        if prog.downloaded_delta > 0 {
            self.quota
                .record(kind, TrafficDirection::Download, prog.downloaded_delta);
        }
        true
    }

    fn apply_completed_event(
        &mut self,
        id: DownloadId,
        final_path: &Path,
        http_file_identity: Option<&String>,
        bytes_total: u64,
        downloaded_delta: u64,
        draining: bool,
    ) -> bool {
        use crate::domain::DownloadStatus;
        let Some(dl) = self.store.get_mut(id) else {
            return false;
        };
        let promoted_after_cancel = draining
            && dl.kind() == DownloadKind::Http
            && matches!(
                dl.status(),
                DownloadStatus::Paused | DownloadStatus::Stopped
            );
        if !dl.is_active() && dl.status() != DownloadStatus::Queued && !promoted_after_cancel {
            return false;
        }
        let kind = dl.kind();
        dl.mark_completed(bytes_total);
        if kind == DownloadKind::Http {
            dl.set_http_output(final_path.to_path_buf(), http_file_identity.cloned());
        }
        self.checkpoint_transfer(id, kind, downloaded_delta);
        true
    }

    fn apply_paused_event(
        &mut self,
        id: DownloadId,
        bytes_done: u64,
        resume_meta: &HttpResumeMeta,
        downloaded_delta: u64,
        draining: bool,
    ) -> bool {
        let Some(dl) = self.store.get_mut(id) else {
            return false;
        };
        let kind = dl.kind();
        if !(dl.acknowledge_pause(bytes_done)
            || (draining && dl.acknowledge_requeued_pause(bytes_done)))
        {
            return false;
        }
        dl.record_http_total(resume_meta.expected_total);
        self.checkpoint_transfer(id, kind, downloaded_delta);
        true
    }

    fn apply_failed_event(&mut self, id: DownloadId, error: &str, downloaded_delta: u64) -> bool {
        let Some(dl) = self.store.get_mut(id) else {
            return false;
        };
        let queued_torrent = dl.kind() == DownloadKind::Torrent
            && dl.status() == crate::domain::DownloadStatus::Queued;
        if !dl.is_active() && !queued_torrent {
            return false;
        }
        let kind = dl.kind();
        dl.mark_failed(error);
        self.checkpoint_transfer(id, kind, downloaded_delta);
        true
    }

    fn checkpoint_transfer(&mut self, id: DownloadId, kind: DownloadKind, downloaded_delta: u64) {
        self.quota
            .record(kind, TrafficDirection::Download, downloaded_delta);
        let result = self.store.persist(id);
        self.record_result(result);
        // Earlier progress can still be unsaved even when the terminal delta is zero.
        self.persist_quota();
    }

    /// Persists all current download progress snapshots and quota counters to storage.
    pub fn persist_all(&mut self) {
        let ids: Vec<DownloadId> = self.store.list().iter().map(Download::id).collect();
        for id in ids {
            let res = self.store.persist(id);
            self.record_result(res);
        }
        self.persist_quota();
    }

    /// Returns current aggregate payload counters.
    pub const fn quota(&self) -> &QuotaTracker {
        &self.quota
    }

    /// Returns the active [`UiPreferences`].
    pub const fn ui_preferences(&self) -> &UiPreferences {
        &self.ui_preferences
    }

    /// Applies normalized preferences only after saving. On failure, returns `false`
    /// and records the error in [`Self::last_storage_error`].
    pub fn set_ui_preferences(&mut self, prefs: UiPreferences) -> bool {
        let normalized = UiPreferences {
            theme: if prefs.theme.eq_ignore_ascii_case("light") {
                String::from("light")
            } else {
                String::from("dark")
            },
            save_dir: prefs
                .save_dir
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            auto_fetch_artwork: prefs.auto_fetch_artwork,
            download_limit_bps: prefs.download_limit_bps.filter(|&v| v > 0),
            upload_limit_bps: prefs.upload_limit_bps.filter(|&v| v > 0),
        };
        let res = self.store.save_ui_preferences(&normalized);
        if !self.record_result(res) {
            return false;
        }
        self.ui_preferences = normalized;
        true
    }

    /// Returns the active [`QuotaPolicy`].
    pub const fn quota_policy(&self) -> &QuotaPolicy {
        &self.quota_policy
    }

    /// Applies the normalized quota policy only if the store accepts it.
    /// Returns `false` on failure and records [`Self::last_storage_error`].
    pub fn set_quota_policy(&mut self, policy: QuotaPolicy) -> bool {
        let normalized = QuotaPolicy {
            monthly_limit_bytes: policy.monthly_limit_bytes.filter(|&v| v > 0),
            warning_percent: policy.warning_percent.clamp(1, 100),
            auto_pause_on_limit: policy.auto_pause_on_limit,
        };
        let res = self.store.save_quota_policy(&normalized);
        if !self.record_result(res) {
            return false;
        }
        self.quota_policy = normalized;
        true
    }

    /// Evaluates current quota usage against the active [`QuotaPolicy`].
    pub fn quota_status(&self) -> QuotaStatus {
        self.quota.evaluate(&self.quota_policy)
    }

    /// Resets counters only after persisting the reset. Returns `false` on failure
    /// and records [`Self::last_storage_error`].
    pub fn reset_quota(&mut self) -> bool {
        let reset = QuotaTracker::default();
        let res = self.store.save_quota(&reset);
        if !self.record_result(res) {
            return false;
        }
        self.quota = reset;
        true
    }

    /// Accounts for peer traffic since the preceding session sample. The controller
    /// checkpoints these totals with progress and on worker exit.
    pub(crate) fn record_torrent_payload(&mut self, downloaded: u64, uploaded: u64) {
        self.quota.record(
            DownloadKind::Torrent,
            TrafficDirection::Download,
            downloaded,
        );
        self.quota
            .record(DownloadKind::Torrent, TrafficDirection::Upload, uploaded);
    }

    pub(crate) fn persist_quota(&mut self) {
        let res = self.store.save_quota(&self.quota);
        self.record_result(res);
    }

    /// Records uploaded payload bytes in the bandwidth quota tracker and persists the update.
    pub fn record_upload_bytes(&mut self, kind: DownloadKind, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.quota.record(kind, TrafficDirection::Upload, bytes);
        self.persist_quota();
    }

    /// Returns the active [`QueuePolicy`].
    pub const fn queue_policy(&self) -> QueuePolicy {
        self.queue_policy
    }

    /// Saves and applies a limit of 1 to 16 active downloads. Returns `false` on
    /// failure and records [`Self::last_storage_error`].
    pub fn set_max_concurrent(&mut self, max_concurrent: usize) -> bool {
        let policy = QueuePolicy::new(max_concurrent.clamp(1, 16));
        let res = self.store.save_queue_policy(policy);
        if !self.record_result(res) {
            return false;
        }
        self.queue_policy = policy;
        true
    }

    /// Returns queued [`DownloadId`]s eligible to start under the current [`QueuePolicy`].
    pub fn next_queued_to_start(&self) -> Vec<DownloadId> {
        self.queue_policy.next_to_start(self.store.list())
    }

    /// Returns the active [`SeedingPolicy`].
    pub const fn seeding_policy(&self) -> SeedingPolicy {
        self.seeding_policy
    }

    /// Saves and applies the post-completion [`SeedingPolicy`]. Returns `false` on
    /// failure and records [`Self::last_storage_error`].
    pub fn set_seeding_policy(&mut self, policy: SeedingPolicy) -> bool {
        let res = self.store.save_seeding_policy(policy);
        if !self.record_result(res) {
            return false;
        }
        self.seeding_policy = policy;
        true
    }

    /// Returns all configured [`ScheduleRule`]s.
    pub fn schedules(&self) -> &[ScheduleRule] {
        &self.schedules
    }

    /// Registers a saved [`ScheduleRule`] and returns its assigned ID. On failure,
    /// returns the unassigned ID `0` and records [`Self::last_storage_error`].
    pub fn add_schedule(&mut self, mut rule: ScheduleRule) -> u64 {
        rule.id = self.next_schedule_id;
        let id = match self.store.save_schedule(&rule) {
            Ok(id) if id != 0 && !self.schedules.iter().any(|saved| saved.id == id) => id,
            Ok(id) => {
                self.last_storage_error = Some(format!("Invalid or duplicate schedule ID {id}"));
                return 0;
            }
            Err(err) => {
                self.last_storage_error = Some(err);
                return 0;
            }
        };
        rule.id = id;
        self.next_schedule_id = self.next_schedule_id.max(id.saturating_add(1));
        self.schedules.push(rule);
        id
    }

    /// Toggles a rule only after saving the change. Returns `false` for a missing
    /// rule or a write failure, recording storage errors in [`Self::last_storage_error`].
    pub fn toggle_schedule(&mut self, id: u64) -> bool {
        let Some(rule) = self.schedules.iter_mut().find(|r| r.id == id) else {
            return false;
        };
        let enabled = !rule.enabled;
        if let Err(err) = self.store.update_schedule_enabled(id, enabled) {
            self.last_storage_error = Some(err);
            return false;
        }
        rule.enabled = enabled;
        true
    }

    /// Removes a rule only after deleting it from storage. Returns `false` for a missing
    /// rule or a write failure, recording storage errors in [`Self::last_storage_error`].
    pub fn remove_schedule(&mut self, id: u64) -> bool {
        let Some(idx) = self.schedules.iter().position(|r| r.id == id) else {
            return false;
        };
        let res = self.store.delete_schedule(id);
        if !self.record_result(res) {
            return false;
        }
        self.schedules.remove(idx);
        true
    }

    /// Evaluates active schedule rules at `(weekday, time)`.
    pub fn evaluate_schedule(&self, weekday: Weekday, time: LocalTime) -> ScheduleAction {
        evaluate_schedules(&self.schedules, weekday, time)
    }

    /// Persists selected file indices for a `.torrent` download.
    pub fn save_torrent_selection(&mut self, id: DownloadId, indices: &[usize]) {
        let res = self.store.save_torrent_selection(id, indices);
        self.record_result(res);
    }

    /// Loads persisted file indices for a `.torrent` download, if any.
    ///
    /// # Errors
    ///
    /// Returns an error string if the store query or JSON decode fails.
    pub fn load_torrent_selection(&self, id: DownloadId) -> Result<Option<Vec<usize>>, String> {
        self.store.load_torrent_selection(id)
    }

    /// Updates and persists the expected total byte count for `id` (for example after changing
    /// selected files inside a multi-file torrent).
    pub fn update_download_total(&mut self, id: DownloadId, bytes_total: Option<u64>) {
        if let Some(total) = bytes_total {
            let _ = self.update_download_selection_progress(id, None, total);
        } else if let Some(dl) = self.store.get_mut(id) {
            dl.update_progress(dl.bytes_done(), None, dl.speed_bytes_per_sec());
            let res = self.store.persist(id);
            self.record_result(res);
        }
    }

    /// Updates byte counters after changing selected files inside a multi-file torrent and
    /// reopens a completed download back to `Paused` when remaining bytes exist.
    ///
    /// Returns `true` when the download transitioned from `Completed` to `Paused`.
    pub fn update_download_selection_progress(
        &mut self,
        id: DownloadId,
        selected_done: Option<u64>,
        selected_total: u64,
    ) -> bool {
        if let Some(dl) = self.store.get_mut(id) {
            let reopened = dl.update_selected_progress(selected_done, selected_total);
            let res = self.store.persist(id);
            self.record_result(res);
            return reopened;
        }
        false
    }

    fn mutate_and_persist(
        &mut self,
        id: DownloadId,
        mutate: impl FnOnce(&mut Download) -> Result<(), AppError>,
    ) -> Result<(), AppError> {
        let prev = {
            let download = self.store.get_mut(id).ok_or(AppError::NotFound(id))?;
            let snapshot = download.clone();
            mutate(download)?;
            snapshot
        };
        if let Err(err) = self.store.persist(id) {
            if let Some(download) = self.store.get_mut(id) {
                *download = prev;
            }
            return Err(AppError::Storage(err));
        }
        Ok(())
    }

    /// Transitions an existing download into [`crate::domain::DownloadStatus::Downloading`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`], [`AppError::Domain`], or [`AppError::Storage`] (rolling
    /// back memory on persistence failure).
    pub fn start_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        self.mutate_and_persist(id, |dl| Ok(dl.start()?))
    }

    /// Persists a paused transfer's return to the queue before a slot becomes available.
    pub(crate) fn requeue_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        self.mutate_and_persist(id, |dl| Ok(dl.requeue()?))
    }

    /// Persists the desktop worker's output identity in the same write as its start.
    /// A resumed HTTP task keeps its original directory even if preferences changed.
    pub(crate) fn start_download_in_dir(
        &mut self,
        id: DownloadId,
        save_dir: &Path,
    ) -> Result<(), AppError> {
        self.mutate_and_persist(id, |dl| {
            if dl.has_invalid_saved_partial() {
                return Err(AppError::Storage(String::from(
                    "Invalid saved HTTP partial path.",
                )));
            }
            if dl.kind() == DownloadKind::Http && dl.http_output().is_none() {
                let dir = std::path::absolute(save_dir).map_err(|err| {
                    AppError::Storage(format!("Cannot resolve download directory: {err}"))
                })?;
                // Two profiles can share a directory and allocate the same numeric ID.
                let stamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|err| {
                        AppError::Storage(format!("Cannot timestamp HTTP output: {err}"))
                    })?
                    .as_nanos();
                let part = dir.join(format!(".biotorrent-{}-{stamp}.part", id.as_u64()));
                dl.start()?;
                dl.begin_http_output(part);
            } else {
                dl.start()?;
            }
            Ok(())
        })
    }

    /// Transitions an existing download into [`crate::domain::DownloadStatus::Paused`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`], [`AppError::Domain`], or [`AppError::Storage`] (rolling
    /// back memory on persistence failure).
    pub fn pause_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        self.mutate_and_persist(id, |dl| Ok(dl.pause()?))
    }

    /// Transitions an existing download into [`crate::domain::DownloadStatus::Stopped`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`], [`AppError::Domain`], or [`AppError::Storage`] (rolling
    /// back memory on persistence failure).
    pub fn stop_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        self.mutate_and_persist(id, |dl| Ok(dl.stop()?))
    }

    /// Updates the queue [`Priority`] of an existing download.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] or [`AppError::Storage`] (rolling back memory on
    /// persistence failure).
    pub fn set_priority(&mut self, id: DownloadId, priority: Priority) -> Result<(), AppError> {
        self.mutate_and_persist(id, |dl| {
            dl.set_priority(priority);
            Ok(())
        })
    }

    /// Saves HTTP resume validators (`ETag` / `Last-Modified`) for `id`.
    pub fn save_resume_meta(&mut self, id: DownloadId, meta: &HttpResumeMeta) {
        let res = self.store.save_resume_meta(id, meta);
        self.record_result(res);
    }

    /// Loads persisted HTTP resume validators for `id`, if available.
    ///
    /// # Errors
    ///
    /// Returns an error string if the store query fails.
    pub fn load_resume_meta(&self, id: DownloadId) -> Result<Option<HttpResumeMeta>, String> {
        self.store.load_resume_meta(id)
    }

    /// Takes any post-commit cleanup warning from the most recent removal.
    pub fn take_removal_warning(&mut self) -> Option<String> {
        self.store.take_removal_warning()
    }

    /// Removes a download task from the store using the caller's explicit [`RemoveMode`].
    ///
    /// [`RemoveMode::DeleteFiles`] requires a save directory and returns [`AppError::Cleanup`]
    /// here rather than silently keeping files on disk; use [`Self::remove_download_in_dir`] or
    /// [`Self::remove_download_with_cleanup`] when deleting files.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist, [`AppError::Cleanup`] when
    /// [`RemoveMode::DeleteFiles`] is requested without a save directory, or [`AppError::Storage`]
    /// if durable deletion fails.
    pub fn remove_download(
        &mut self,
        id: DownloadId,
        mode: RemoveMode,
    ) -> Result<Download, AppError> {
        if mode == RemoveMode::DeleteFiles {
            return Err(AppError::Cleanup(String::from(
                "DeleteFiles requires a save directory; use remove_download_in_dir",
            )));
        }
        let removed = self
            .store
            .remove(id)
            .map_err(AppError::Storage)?
            .ok_or(AppError::NotFound(id))?;
        Ok(removed)
    }

    /// Removes a download task and, for [`RemoveMode::DeleteFiles`], deletes associated files
    /// from the recorded output directory using the default [`LocalFileCleaner`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist, [`AppError::Cleanup`] if file
    /// deletion fails (leaving the task intact in the store), or [`AppError::Storage`] if durable
    /// deletion fails.
    pub fn remove_download_in_dir(
        &mut self,
        id: DownloadId,
        mode: RemoveMode,
        save_dir: &Path,
    ) -> Result<Download, AppError> {
        self.remove_download_with_cleanup(id, mode, save_dir, &LocalFileCleaner)
    }

    /// Removes a download task and, for [`RemoveMode::DeleteFiles`], delegates file deletion to
    /// `cleaner` before removing the task from storage.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist, [`AppError::Cleanup`] if `cleaner`
    /// fails (preserving the task in the store), or [`AppError::Storage`] if durable deletion
    /// fails.
    pub fn remove_download_with_cleanup(
        &mut self,
        id: DownloadId,
        mode: RemoveMode,
        save_dir: &Path,
        cleaner: &dyn FileCleaner,
    ) -> Result<Download, AppError> {
        let download = self
            .store
            .list()
            .iter()
            .find(|d| d.id() == id)
            .cloned()
            .ok_or(AppError::NotFound(id))?;
        if download.kind() == DownloadKind::Http
            && download.status() == crate::domain::DownloadStatus::Completed
            && download.http_output().is_some()
        {
            // If the completion write failed, first retry it against the original partial.
            // A stale owner must fail before any filesystem changes.
            self.store.persist(id).map_err(AppError::Storage)?;
        }
        if mode == RemoveMode::DeleteFiles {
            let output = download.http_output();
            let save_dir = output.and_then(Path::parent).unwrap_or(save_dir);
            let final_path =
                output.filter(|_| download.status() == crate::domain::DownloadStatus::Completed);
            cleaner
                .delete_download_files(&download, save_dir, final_path)
                .map_err(AppError::Cleanup)?;
        }
        let removed = self
            .store
            .remove(id)
            .map_err(AppError::Storage)?
            .ok_or(AppError::NotFound(id))?;
        Ok(removed)
    }

    /// Returns all registered downloads as an immutable slice.
    pub fn list_downloads(&self) -> &[Download] {
        self.store.list()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DownloadStatus;

    /// Minimal fake store used purely to test [`AppService`] in isolation.
    #[derive(Default)]
    struct TestStore {
        counter: u64,
        items: Vec<Download>,
        saved_http_bytes: u64,
    }

    impl DownloadStore for TestStore {
        fn next_id(&mut self) -> Result<DownloadId, String> {
            self.counter += 1;
            Ok(DownloadId::new(self.counter))
        }

        fn save(&mut self, download: Download) -> Result<(), String> {
            self.items.push(download);
            Ok(())
        }

        fn list(&self) -> &[Download] {
            &self.items
        }

        fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
            self.items.iter_mut().find(|d| d.id() == id)
        }

        fn save_quota(&mut self, tracker: &QuotaTracker) -> Result<(), String> {
            self.saved_http_bytes = tracker.http_down_bytes;
            Ok(())
        }

        fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
            Ok(self
                .items
                .iter()
                .position(|d| d.id() == id)
                .map(|idx| self.items.remove(idx)))
        }
    }

    #[test]
    fn add_download_persists_task_and_increments_id() {
        let mut service = AppService::new(TestStore::default());

        let first = service
            .add_download("debian.iso", DownloadKind::Http)
            .expect("first download should succeed");
        let second = service
            .add_download("linux.torrent", DownloadKind::Torrent)
            .expect("second download should succeed");

        assert_eq!(first, DownloadId::new(1));
        assert_eq!(second, DownloadId::new(2));
        assert_eq!(service.list_downloads().len(), 2);
    }

    #[test]
    fn invalid_download_is_not_saved() {
        let mut service = AppService::new(TestStore::default());
        let result = service.add_download("   ", DownloadKind::Http);

        assert_eq!(result, Err(AppError::Domain(DomainError::EmptyName)));
        assert!(service.list_downloads().is_empty());
    }

    #[test]
    fn start_and_pause_download_update_status() {
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_download("ubuntu.iso", DownloadKind::Http)
            .expect("valid download");

        service.start_download(id).expect("queued -> downloading");
        assert_eq!(
            service.list_downloads()[0].status(),
            DownloadStatus::Downloading
        );

        service.pause_download(id).expect("downloading -> paused");
        assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
    }

    #[test]
    fn missing_download_id_returns_not_found() {
        let mut service = AppService::new(TestStore::default());
        let missing = DownloadId::new(99);

        assert_eq!(
            service.start_download(missing),
            Err(AppError::NotFound(missing))
        );
        assert_eq!(
            service.pause_download(missing),
            Err(AppError::NotFound(missing))
        );
        assert_eq!(
            service.stop_download(missing),
            Err(AppError::NotFound(missing))
        );
        assert_eq!(
            service.set_priority(missing, Priority::High),
            Err(AppError::NotFound(missing))
        );
        assert_eq!(
            service.remove_download(missing, RemoveMode::KeepFiles),
            Err(AppError::NotFound(missing))
        );
    }

    #[test]
    fn stop_set_priority_and_remove_download_succeed() {
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_download("fedora.iso", DownloadKind::Http)
            .expect("valid download");

        service
            .set_priority(id, Priority::High)
            .expect("priority update");
        assert_eq!(service.list_downloads()[0].priority(), Priority::High);

        service.start_download(id).expect("start");
        service.stop_download(id).expect("stop");
        assert_eq!(
            service.list_downloads()[0].status(),
            DownloadStatus::Stopped
        );

        let removed = service
            .remove_download(id, RemoveMode::KeepFiles)
            .expect("remove existing task");
        assert_eq!(removed.id(), id);
        assert!(service.list_downloads().is_empty());
    }

    #[test]
    fn add_http_download_and_apply_transfer_events_update_state() {
        use std::path::PathBuf;

        use crate::domain::TransferProgress;

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/archive.tar.gz", None)
            .expect("valid https url");
        service.start_download(id).expect("start");

        service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 512,
            bytes_total: Some(1024),
            speed_bytes_per_sec: 4096,
            downloaded_delta: 512,
            is_checking: false,
        }));
        assert_eq!(service.list_downloads()[0].bytes_done(), 512);
        assert_eq!(service.list_downloads()[0].speed_bytes_per_sec(), 4096);

        service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: PathBuf::from("downloads/archive.tar.gz"),
            bytes_total: 1024,
            downloaded_delta: 512,
        });
        assert_eq!(
            service.list_downloads()[0].status(),
            DownloadStatus::Completed
        );
        assert_eq!(service.list_downloads()[0].bytes_done(), 1024);
        assert_eq!(service.quota().http_down_bytes, 1024);
    }

    #[test]
    fn quota_counts_only_actual_downloaded_bytes_not_preexisting_or_total_size() {
        use std::path::PathBuf;

        use crate::domain::TransferProgress;

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_torrent_file_download(Path::new("/tmp/show.torrent"))
            .expect("valid torrent");
        service.start_download(id).expect("start");

        // Re-verifying 5_000_000 existing bytes on disk must record 0 quota.
        service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 5_000_000,
            bytes_total: Some(10_000_000),
            speed_bytes_per_sec: 12_345,
            downloaded_delta: 0,
            is_checking: true,
        }));
        assert_eq!(
            service.list_downloads()[0].status(),
            DownloadStatus::Checking
        );
        assert_eq!(service.list_downloads()[0].speed_bytes_per_sec(), 0);
        assert_eq!(service.quota().total_bytes(), 0);

        // Actual transfer fetches 100 bytes; completing a 10MB torrent must count only 100 B.
        service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: PathBuf::from("downloads/show"),
            bytes_total: 10_000_000,
            downloaded_delta: 100,
        });
        assert_eq!(service.quota().torrent_down_bytes, 100);
        assert_eq!(service.quota().total_bytes(), 100);
    }

    #[test]
    fn add_magnet_and_torrent_file_register_torrent_tasks() {
        let mut service = AppService::new(TestStore::default());
        let mag_id = service
            .add_magnet_download(
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample",
            )
            .expect("valid magnet");
        let file_id = service
            .add_torrent_file_download(Path::new("/tmp/sample.torrent"))
            .expect("valid torrent path");

        assert_eq!(mag_id, DownloadId::new(1));
        assert_eq!(file_id, DownloadId::new(2));
        assert_eq!(service.list_downloads()[0].kind(), DownloadKind::Torrent);
        assert_eq!(service.list_downloads()[1].name(), "sample");
    }

    #[test]
    fn seeding_policy_and_schedules_manage_rules_cleanly() {
        use crate::domain::schedule::ALL_WEEKDAYS;

        let mut service = AppService::new(TestStore::default());
        assert_eq!(service.seeding_policy(), SeedingPolicy::SeedUntilStopped);
        assert!(service.set_seeding_policy(SeedingPolicy::StopOnCompletion));
        assert_eq!(service.seeding_policy(), SeedingPolicy::StopOnCompletion);

        let id = service.add_schedule(ScheduleRule {
            id: 0,
            name: String::from("Peak Pause"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(19, 0).expect("t"),
            end: LocalTime::new(23, 0).expect("t"),
            action: ScheduleAction::Pause,
        });
        assert_eq!(
            service.evaluate_schedule(Weekday::Mon, LocalTime::new(20, 0).expect("t")),
            ScheduleAction::Pause
        );
        assert!(service.toggle_schedule(id));
        assert_eq!(
            service.evaluate_schedule(Weekday::Mon, LocalTime::new(20, 0).expect("t")),
            ScheduleAction::Allow
        );
        assert!(service.remove_schedule(id));
        assert!(service.schedules().is_empty());
        assert!(!service.toggle_schedule(id));
        assert!(!service.remove_schedule(id));
        assert_eq!(service.last_storage_error(), None);
    }

    #[test]
    fn schedule_id_exhaustion_never_reuses_an_active_id() {
        let mut service = AppService::new(TestStore::default());
        service.next_schedule_id = u64::MAX;
        let rule = ScheduleRule {
            id: 0,
            name: String::from("Pause"),
            enabled: true,
            weekdays_mask: crate::domain::schedule::ALL_WEEKDAYS,
            start: LocalTime::new(9, 0).expect("time"),
            end: LocalTime::new(17, 0).expect("time"),
            action: ScheduleAction::Pause,
        };
        assert_eq!(service.add_schedule(rule.clone()), u64::MAX);
        assert_eq!(service.add_schedule(rule), 0);
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.schedules().len(), 1);
        assert_eq!(service.schedules()[0].id, u64::MAX);
    }

    #[test]
    fn draining_http_failure_saves_in_flight_usage_without_advancing_the_checkpoint() {
        use crate::domain::TransferProgress;

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_download("archive", DownloadKind::Http)
            .expect("add");
        service.start_download(id).expect("start");
        service.pause_download(id).expect("pause");
        service.requeue_download(id).expect("requeue");
        let checkpoint = service.list_downloads()[0].clone();
        let progress = TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 7,
            bytes_total: Some(80),
            speed_bytes_per_sec: 100,
            downloaded_delta: 7,
            is_checking: false,
        });
        assert!(!service.apply_worker_event(&progress, true));
        assert_eq!(service.quota().http_down_bytes, 7);
        assert_eq!(service.store.saved_http_bytes, 0);
        let failure = TransferEvent::Failed {
            id,
            error: String::from("failed flush"),
            downloaded_delta: 0,
        };
        assert!(!service.apply_worker_event(&failure, true));
        assert_eq!(service.store.saved_http_bytes, 7);
        assert_eq!(service.list_downloads()[0], checkpoint);
    }

    #[test]
    fn pause_before_first_progress_records_only_http_totals() {
        for kind in [DownloadKind::Http, DownloadKind::Torrent] {
            let mut service = AppService::new(TestStore::default());
            let id = service.add_download("file.bin", kind).expect("add");
            service.start_download(id).expect("start");
            let paused = TransferEvent::Paused {
                id,
                bytes_done: 256,
                resume_meta: HttpResumeMeta {
                    expected_total: Some(1024),
                    ..HttpResumeMeta::default()
                },
                downloaded_delta: 0,
            };
            assert!(service.apply_transfer_event(&paused));
            let dl = &service.list_downloads()[0];
            assert_eq!(dl.status(), DownloadStatus::Paused);
            assert_eq!(dl.bytes_done(), 256);
            assert_eq!(
                dl.bytes_total(),
                (kind == DownloadKind::Http).then_some(1024)
            );
        }
    }

    #[test]
    fn late_transfer_events_do_not_overwrite_settled_statuses_or_quota() {
        use std::path::PathBuf;

        use crate::domain::{HttpResumeMeta, TransferProgress};

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/archive.iso", None)
            .expect("add");
        service.start_download(id).expect("start");
        assert!(
            service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 200,
                bytes_total: Some(1000),
                speed_bytes_per_sec: 100,
                downloaded_delta: 200,
                is_checking: false,
            }))
        );

        let late_progress = TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 900,
            bytes_total: Some(2000),
            speed_bytes_per_sec: 500,
            downloaded_delta: 700,
            is_checking: true,
        });
        let late_failed = TransferEvent::Failed {
            id,
            error: String::from("stale error"),
            downloaded_delta: 400,
        };
        let late_completed = TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: PathBuf::from("archive.iso"),
            bytes_total: 1000,
            downloaded_delta: 800,
        };
        let late_paused = |expected_total| TransferEvent::Paused {
            id,
            bytes_done: 500,
            resume_meta: HttpResumeMeta {
                expected_total,
                ..HttpResumeMeta::default()
            },
            downloaded_delta: 300,
        };

        // After Pause: late progress/checking/failed/completed are dropped.
        service.pause_download(id).expect("pause");
        assert!(!service.apply_transfer_event(&late_progress));
        assert!(!service.apply_transfer_event(&late_failed));
        assert!(!service.apply_transfer_event(&late_completed));
        assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
        assert_eq!(service.list_downloads()[0].bytes_done(), 200);
        assert_eq!(service.list_downloads()[0].speed_bytes_per_sec(), 0);
        assert_eq!(service.quota().total_bytes(), 200);

        // Worker confirmation of Pause records the final flushed delta without leaving Paused.
        assert!(service.apply_transfer_event(&late_paused(None)));
        assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
        assert_eq!(service.list_downloads()[0].bytes_done(), 500);
        assert_eq!(service.list_downloads()[0].bytes_total(), Some(1000));
        assert_eq!(service.quota().total_bytes(), 500);

        // After Stop, Failed, and Completed: all late events are dropped.
        for target in ["stopped", "failed", "completed"] {
            service.start_download(id).expect("restart");
            match target {
                "stopped" => service.stop_download(id).expect("stop"),
                "completed" => {
                    assert!(service.apply_transfer_event(&TransferEvent::Completed {
                        id,
                        http_file_identity: None,
                        final_path: PathBuf::from("archive.iso"),
                        bytes_total: 1000,
                        downloaded_delta: 0,
                    }));
                }
                _ => {
                    assert!(service.apply_transfer_event(&TransferEvent::Failed {
                        id,
                        error: String::from("network error"),
                        downloaded_delta: 0,
                    }));
                }
            }
            let expected = service.list_downloads()[0].status();
            let before_bytes = service.list_downloads()[0].bytes_done();
            let before_quota = service.quota().total_bytes();
            assert!(!service.apply_transfer_event(&late_progress));
            assert!(!service.apply_transfer_event(&late_paused(Some(2000))));
            assert!(!service.apply_transfer_event(&late_completed));
            assert!(!service.apply_transfer_event(&late_failed));
            assert_eq!(service.list_downloads()[0].status(), expected);
            assert_eq!(service.list_downloads()[0].bytes_done(), before_bytes);
            assert_eq!(service.list_downloads()[0].bytes_total(), Some(1000));
            assert_eq!(service.quota().total_bytes(), before_quota);
        }
    }

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "biotorrent-app-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    struct FailingCleaner;

    impl FileCleaner for FailingCleaner {
        fn delete_download_files(
            &self,
            _download: &Download,
            _save_dir: &Path,
            _final_path: Option<&Path>,
        ) -> Result<(), String> {
            Err(String::from("permission denied"))
        }
    }

    #[test]
    fn remove_download_rejects_delete_files_without_save_dir() {
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        let err = service
            .remove_download(id, RemoveMode::DeleteFiles)
            .expect_err("DeleteFiles without save_dir must fail");
        assert!(matches!(err, AppError::Cleanup(_)));
        assert_eq!(service.list_downloads().len(), 1);
    }

    #[test]
    fn http_output_reused_after_move_invalidates_the_old_owner() {
        let dir = unique_test_dir("reused");
        let path = dir.join("sample.bin");
        let mut service = AppService::new(TestStore::default());
        let mut ids = Vec::new();
        for contents in [b"old", b"new"] {
            let id = service
                .add_http_download("https://example.com/sample.bin", None)
                .expect("add");
            ids.push(id);
            service.start_download_in_dir(id, &dir).expect("start");
            std::fs::write(&path, contents).expect("file");
            if contents == b"old" {
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .expect("open")
                    .set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800),
                    )
                    .expect("fixed timestamp");
            }
            assert!(
                service.apply_transfer_event(&TransferEvent::Completed {
                    id,
                    http_file_identity: crate::application::LocalFileCleaner::file_identity(
                        &path, 3
                    )
                    .expect("fixture identity"),
                    final_path: path.clone(),
                    bytes_total: 3,
                    downloaded_delta: 3,
                })
            );
            if contents == b"old" {
                std::fs::rename(&path, dir.join("moved")).expect("move");
            }
        }
        service
            .remove_download(ids[1], RemoveMode::KeepFiles)
            .expect("keep");
        assert!(matches!(
            service.remove_download_in_dir(ids[0], RemoveMode::DeleteFiles, &dir),
            Err(AppError::Cleanup(_))
        ));
        assert_eq!(std::fs::read(path).expect("new file"), b"new");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn remove_download_in_dir_deletes_only_the_completed_http_output() {
        let dir = unique_test_dir("http-delete");
        let tracked = dir.join("sample (1).bin");
        let plain = dir.join("sample.bin");
        let part = dir.join("sample.bin.part");
        let segs = dir.join("sample.bin.part.segs");
        let segs_tmp = dir.join("sample.bin.part.segs.tmp");
        for path in [&tracked, &plain, &part, &segs, &segs_tmp] {
            std::fs::write(path, b"data").expect("write artifact");
        }

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        service.start_download(id).expect("start");
        assert!(
            service.apply_transfer_event(&TransferEvent::Completed {
                id,
                http_file_identity: crate::application::LocalFileCleaner::file_identity(
                    &tracked, 4
                )
                .expect("fixture identity"),
                final_path: tracked.clone(),
                bytes_total: 4,
                downloaded_delta: 4,
            })
        );

        service
            .remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir)
            .expect("delete files");
        assert!(service.list_downloads().is_empty());
        assert!(!tracked.exists());
        for path in [&plain, &part, &segs, &segs_tmp] {
            assert_eq!(std::fs::read(path).expect("unrelated file"), b"data");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_output_existing_completed_file_requires_a_recorded_identity() {
        let dir = unique_test_dir("http-no-identity");
        let path = dir.join("sample.bin");
        std::fs::write(&path, b"keep").expect("existing file");
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        service.start_download_in_dir(id, &dir).expect("start");
        assert!(service.apply_transfer_event(&TransferEvent::Completed {
            id,
            final_path: path.clone(),
            http_file_identity: None,
            bytes_total: 4,
            downloaded_delta: 4,
        }));

        assert!(matches!(
            service.remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir),
            Err(AppError::Cleanup(_))
        ));
        let task = &service.list_downloads()[0];
        assert_eq!(task.status(), DownloadStatus::Completed);
        assert_eq!(task.http_output(), Some(path.as_path()));
        assert_eq!(task.http_file_identity(), None);
        assert_eq!(std::fs::read(path).expect("preserved file"), b"keep");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_missing_completed_file_is_already_deleted() {
        let dir = unique_test_dir("http-missing-completed");
        let original = dir.join("sample.bin");
        let tracked = dir.join("sample (1).bin");
        std::fs::write(&original, b"keep").expect("original");
        std::fs::write(&tracked, b"done").expect("completed file");
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        service.start_download_in_dir(id, &dir).expect("start");
        assert!(service.apply_transfer_event(&TransferEvent::Completed {
            id,
            final_path: tracked.clone(),
            http_file_identity: LocalFileCleaner::file_identity(&tracked, 4).expect("identity"),
            bytes_total: 4,
            downloaded_delta: 4,
        }));
        std::fs::remove_file(&tracked).expect("already deleted outside the app");

        service
            .remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir)
            .expect("missing completed file should allow task removal");
        assert!(service.list_downloads().is_empty());
        assert_eq!(
            std::fs::read(original).expect("preserved original"),
            b"keep"
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn remove_download_in_dir_keep_files_preserves_http_artifacts() {
        let dir = unique_test_dir("http-keep");
        let plain = dir.join("keep.bin");
        let part = dir.join("keep.bin.part");
        let segs = dir.join("keep.bin.part.segs");
        for path in [&plain, &part, &segs] {
            std::fs::write(path, b"keep").expect("write artifact");
        }

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/keep.bin", None)
            .expect("add");
        service
            .remove_download_in_dir(id, RemoveMode::KeepFiles, &dir)
            .expect("keep files");
        assert!(service.list_downloads().is_empty());
        for path in [&plain, &part, &segs] {
            assert!(path.exists(), "expected {} to remain", path.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_download_in_dir_delete_files_is_idempotent_when_files_missing() {
        let dir = unique_test_dir("http-missing");
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/ghost.bin", None)
            .expect("add");
        service
            .remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir)
            .expect("missing files should still succeed");
        assert!(service.list_downloads().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_download_with_cleanup_preserves_task_when_cleaner_fails() {
        let dir = unique_test_dir("cleaner-fail");
        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_http_download("https://example.com/locked.bin", None)
            .expect("add");
        let err = service
            .remove_download_with_cleanup(id, RemoveMode::DeleteFiles, &dir, &FailingCleaner)
            .expect_err("cleaner error must propagate");
        assert!(matches!(err, AppError::Cleanup(msg) if msg.contains("permission denied")));
        assert_eq!(service.list_downloads().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_torrent_delete_preserves_the_task_and_unverified_directory() {
        let dir = unique_test_dir("torrent-delete");
        let payload_dir = dir.join("ShowPack");
        std::fs::create_dir_all(&payload_dir).expect("create torrent dir");
        std::fs::write(payload_dir.join("ep1.mkv"), b"video").expect("write ep1");

        let mut service = AppService::new(TestStore::default());
        let id = service
            .add_download("ShowPack", DownloadKind::Torrent)
            .expect("add");
        service
            .remove_download_in_dir(id, RemoveMode::KeepFiles, &dir)
            .expect("keep");
        assert!(payload_dir.exists());

        let id2 = service
            .add_download("ShowPack", DownloadKind::Torrent)
            .expect("add again");
        let err = service
            .remove_download_in_dir(id2, RemoveMode::DeleteFiles, &dir)
            .expect_err("a display name is insufficient to identify torrent files");
        assert!(matches!(err, AppError::Cleanup(_)));
        assert_eq!(service.list_downloads()[0].id(), id2);
        assert_eq!(
            std::fs::read(payload_dir.join("ep1.mkv")).expect("sibling"),
            b"video"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_upload_bytes_updates_quota_and_triggers_exceeded_status() {
        let mut service = AppService::new(TestStore::default());
        service.set_quota_policy(QuotaPolicy {
            monthly_limit_bytes: Some(1_000),
            warning_percent: 80,
            auto_pause_on_limit: true,
        });

        service.record_upload_bytes(DownloadKind::Torrent, 0);
        assert_eq!(service.quota().torrent_up_bytes, 0);
        assert_eq!(service.quota_status(), QuotaStatus::Ok);

        service.record_upload_bytes(DownloadKind::Torrent, 600);
        assert_eq!(service.quota().torrent_up_bytes, 600);
        assert_eq!(service.quota().http_up_bytes, 0);

        service.record_upload_bytes(DownloadKind::Http, 400);
        assert_eq!(service.quota().http_up_bytes, 400);
        assert_eq!(
            service.quota_status(),
            QuotaStatus::Exceeded {
                used_bytes: 1_000,
                limit_bytes: 1_000,
            }
        );
    }
}
