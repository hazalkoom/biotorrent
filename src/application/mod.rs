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
use std::path::Path;

use crate::adapters::http::{HttpResumeMeta, TransferEvent};
use crate::domain::network::{
    ConnectionConfig, KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy,
    evaluate_kill_switch, validate_proxy_url,
};
use crate::domain::quota::{QueuePolicy, QuotaPolicy, QuotaStatus, QuotaTracker, TrafficDirection};
use crate::domain::schedule::{
    LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy, Weekday, evaluate_schedules,
};
use crate::domain::{DomainError, Download, DownloadId, DownloadKind, Priority};

/// Explicit user choice for what happens to downloaded files when removing a task.
///
/// Using a two-variant `enum` instead of a `delete_files: bool` parameter prevents callers
/// from accidentally passing `true` vs `false` backwards at call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveMode {
    /// Remove the task entry from the queue while keeping any files on disk.
    KeepFiles,
    /// Remove the task entry and delete any associated files on disk (wired in 0.0.3+).
    DeleteFiles,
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
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(err) => write!(f, "{err}"),
            Self::NotFound(id) => write!(f, "download {id} was not found"),
            Self::Storage(err) => write!(f, "storage error: {err}"),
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

    /// Persists the selected file indices for a `.torrent` download.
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
        let tmdb_token = load_or_default(store.load_tmdb_token(), None, &mut last_storage_error);
        Self {
            store,
            quota,
            quota_policy: QuotaPolicy::default(),
            queue_policy: QueuePolicy::default(),
            seeding_policy: SeedingPolicy::default(),
            network_policy,
            connection_config,
            tmdb_token,
            schedules: Vec::new(),
            next_schedule_id: 1,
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

    fn record_result(&mut self, res: Result<(), String>) {
        if let Err(err) = res {
            self.last_storage_error = Some(err);
        }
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
    /// and updates incremental payload quota counters from actual fetched network bytes only.
    ///
    /// Stale events targeting tasks in incompatible statuses (for example, late `Progress`
    /// events after `Pause`, `Stop`, `Completed`, or `Failed`) are ignored and return `false`.
    pub fn apply_transfer_event(&mut self, event: &TransferEvent) -> bool {
        match event {
            TransferEvent::Progress(prog) => {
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
            TransferEvent::Completed {
                id,
                bytes_total,
                downloaded_delta,
                ..
            } => {
                let Some(dl) = self.store.get_mut(*id) else {
                    return false;
                };
                if !dl.is_active() && dl.status() != crate::domain::DownloadStatus::Queued {
                    return false;
                }
                let kind = dl.kind();
                dl.mark_completed(*bytes_total);
                if *downloaded_delta > 0 {
                    self.quota
                        .record(kind, TrafficDirection::Download, *downloaded_delta);
                }
                let persist_res = self.store.persist(*id);
                let quota_res = self.store.save_quota(&self.quota);
                self.record_result(persist_res);
                self.record_result(quota_res);
                true
            }
            TransferEvent::Paused {
                id,
                bytes_done,
                downloaded_delta,
                ..
            } => {
                let Some(dl) = self.store.get_mut(*id) else {
                    return false;
                };
                let kind = dl.kind();
                if !dl.acknowledge_pause(*bytes_done) {
                    return false;
                }
                if *downloaded_delta > 0 {
                    self.quota
                        .record(kind, TrafficDirection::Download, *downloaded_delta);
                }
                let persist_res = self.store.persist(*id);
                let quota_res = self.store.save_quota(&self.quota);
                self.record_result(persist_res);
                self.record_result(quota_res);
                true
            }
            TransferEvent::Failed { id, error } => {
                let Some(dl) = self.store.get_mut(*id) else {
                    return false;
                };
                if !dl.is_active() && dl.status() != crate::domain::DownloadStatus::Queued {
                    return false;
                }
                dl.mark_failed(error);
                let persist_res = self.store.persist(*id);
                self.record_result(persist_res);
                true
            }
        }
    }

    /// Persists all current download progress snapshots and quota counters to storage.
    pub fn persist_all(&mut self) {
        let ids: Vec<DownloadId> = self.store.list().iter().map(Download::id).collect();
        for id in ids {
            let res = self.store.persist(id);
            self.record_result(res);
        }
        let quota_res = self.store.save_quota(&self.quota);
        self.record_result(quota_res);
    }

    /// Returns current aggregate payload counters.
    pub const fn quota(&self) -> &QuotaTracker {
        &self.quota
    }

    /// Returns the active [`QuotaPolicy`].
    pub const fn quota_policy(&self) -> &QuotaPolicy {
        &self.quota_policy
    }

    /// Updates the [`QuotaPolicy`].
    pub fn set_quota_policy(&mut self, policy: QuotaPolicy) {
        self.quota_policy = policy;
    }

    /// Evaluates current quota usage against the active [`QuotaPolicy`].
    pub fn quota_status(&self) -> QuotaStatus {
        self.quota.evaluate(&self.quota_policy)
    }

    /// Resets quota counters to zero and persists the reset.
    pub fn reset_quota(&mut self) {
        self.quota.reset();
        let res = self.store.save_quota(&self.quota);
        self.record_result(res);
    }

    /// Returns the active [`QueuePolicy`].
    pub const fn queue_policy(&self) -> QueuePolicy {
        self.queue_policy
    }

    /// Updates maximum simultaneous active downloads (clamped `>= 1`).
    pub fn set_max_concurrent(&mut self, max_concurrent: usize) {
        self.queue_policy = QueuePolicy::new(max_concurrent);
    }

    /// Returns queued [`DownloadId`]s eligible to start under the current [`QueuePolicy`].
    pub fn next_queued_to_start(&self) -> Vec<DownloadId> {
        self.queue_policy.next_to_start(self.store.list())
    }

    /// Returns the active [`SeedingPolicy`].
    pub const fn seeding_policy(&self) -> SeedingPolicy {
        self.seeding_policy
    }

    /// Updates the post-completion [`SeedingPolicy`].
    pub fn set_seeding_policy(&mut self, policy: SeedingPolicy) {
        self.seeding_policy = policy;
    }

    /// Returns all configured [`ScheduleRule`]s.
    pub fn schedules(&self) -> &[ScheduleRule] {
        &self.schedules
    }

    /// Registers a new [`ScheduleRule`] and returns its assigned local ID.
    pub fn add_schedule(&mut self, mut rule: ScheduleRule) -> u64 {
        let id = self.next_schedule_id;
        self.next_schedule_id += 1;
        rule.id = id;
        self.schedules.push(rule);
        id
    }

    /// Toggles `enabled` on the schedule rule matching `id`.
    pub fn toggle_schedule(&mut self, id: u64) {
        if let Some(rule) = self.schedules.iter_mut().find(|r| r.id == id) {
            rule.enabled = !rule.enabled;
        }
    }

    /// Removes the schedule rule matching `id`, returning `true` if one was removed.
    pub fn remove_schedule(&mut self, id: u64) -> bool {
        if let Some(idx) = self.schedules.iter().position(|r| r.id == id) {
            self.schedules.remove(idx);
            true
        } else {
            false
        }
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

    /// Removes a download task from the store using the caller's explicit [`RemoveMode`].
    ///
    /// In Milestone 0.0.2 there are no on-disk files yet; Milestone 0.0.3+ will delegate
    /// `RemoveMode::DeleteFiles` to the filesystem adapter after removing metadata.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist or [`AppError::Storage`] if durable
    /// deletion fails.
    pub fn remove_download(
        &mut self,
        id: DownloadId,
        _mode: RemoveMode,
    ) -> Result<Download, AppError> {
        self.store
            .remove(id)
            .map_err(AppError::Storage)?
            .ok_or(AppError::NotFound(id))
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

        use crate::adapters::http::TransferProgress;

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

        use crate::adapters::http::TransferProgress;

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
        service.set_seeding_policy(SeedingPolicy::StopOnCompletion);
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
        service.toggle_schedule(id);
        assert_eq!(
            service.evaluate_schedule(Weekday::Mon, LocalTime::new(20, 0).expect("t")),
            ScheduleAction::Allow
        );
        assert!(service.remove_schedule(id));
        assert!(service.schedules().is_empty());
    }

    #[test]
    fn late_transfer_events_do_not_overwrite_settled_statuses_or_quota() {
        use std::path::PathBuf;

        use crate::adapters::http::{HttpResumeMeta, TransferProgress};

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
        };
        let late_completed = TransferEvent::Completed {
            id,
            final_path: PathBuf::from("archive.iso"),
            bytes_total: 1000,
            downloaded_delta: 800,
        };
        let late_paused = TransferEvent::Paused {
            id,
            bytes_done: 500,
            resume_meta: HttpResumeMeta::default(),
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
        assert!(service.apply_transfer_event(&late_paused));
        assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
        assert_eq!(service.list_downloads()[0].bytes_done(), 500);
        assert_eq!(service.quota().total_bytes(), 500);

        // After Stop, Failed, and Completed: all late events are dropped.
        for target in ["stopped", "failed", "completed"] {
            service.start_download(id).expect("restart");
            match target {
                "stopped" => service.stop_download(id).expect("stop"),
                "completed" => {
                    assert!(service.apply_transfer_event(&TransferEvent::Completed {
                        id,
                        final_path: PathBuf::from("archive.iso"),
                        bytes_total: 1000,
                        downloaded_delta: 0,
                    }));
                }
                _ => {
                    assert!(service.apply_transfer_event(&TransferEvent::Failed {
                        id,
                        error: String::from("network error"),
                    }));
                }
            }
            let expected = service.list_downloads()[0].status();
            let before_bytes = service.list_downloads()[0].bytes_done();
            let before_quota = service.quota().total_bytes();
            assert!(!service.apply_transfer_event(&late_progress));
            assert!(!service.apply_transfer_event(&late_paused));
            assert!(!service.apply_transfer_event(&late_completed));
            assert!(!service.apply_transfer_event(&late_failed));
            assert_eq!(service.list_downloads()[0].status(), expected);
            assert_eq!(service.list_downloads()[0].bytes_done(), before_bytes);
            assert_eq!(service.quota().total_bytes(), before_quota);
        }
    }
}
