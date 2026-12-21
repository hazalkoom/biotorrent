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
/// (a lookup concern) alongside pure domain validation/transition errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppError {
    /// A domain invariant or state-transition rule failed.
    Domain(DomainError),
    /// No download with the given [`DownloadId`] exists in the store.
    NotFound(DownloadId),
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Domain(err) => write!(f, "{err}"),
            Self::NotFound(id) => write!(f, "download {id} was not found"),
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
/// implement this trait.
pub trait DownloadStore {
    /// Allocates the next unique [`DownloadId`].
    fn next_id(&mut self) -> DownloadId;

    /// Persists a newly created or updated [`Download`].
    fn save(&mut self, download: Download);

    /// Returns a borrowed slice of all stored downloads.
    fn list(&self) -> &[Download];

    /// Returns a mutable reference to the download with `id`, or `None` if it does not exist.
    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download>;

    /// Removes and returns the download with `id`, or `None` if it does not exist.
    fn remove(&mut self, id: DownloadId) -> Option<Download>;

    /// Flushes in-memory changes for `id` to durable storage (no-op for memory stores).
    fn persist(&mut self, _id: DownloadId) {}

    /// Persists HTTP `ETag` / `Last-Modified` resume validators for `id`.
    fn save_resume_meta(&mut self, _id: DownloadId, _meta: &HttpResumeMeta) {}

    /// Loads persisted HTTP resume validators for `id`, if any.
    fn load_resume_meta(&self, _id: DownloadId) -> Option<HttpResumeMeta> {
        None
    }

    /// Persists the selected file indices for a `.torrent` download.
    fn save_torrent_selection(&mut self, _id: DownloadId, _indices: &[usize]) {}

    /// Loads persisted file indices for a `.torrent` download, if any.
    fn load_torrent_selection(&self, _id: DownloadId) -> Option<Vec<usize>> {
        None
    }

    /// Persists aggregate bandwidth quota counters (no-op for memory stores).
    fn save_quota(&mut self, _tracker: &QuotaTracker) {}

    /// Loads persisted bandwidth quota counters (defaults to zero for memory stores).
    fn load_quota(&self) -> QuotaTracker {
        QuotaTracker::default()
    }

    /// Persists the user's network privacy & VPN kill-switch policy (no-op for memory stores).
    fn save_network_policy(&mut self, _policy: &NetworkPolicy) {}

    /// Loads persisted network privacy & VPN kill-switch policy (defaults to disabled).
    fn load_network_policy(&self) -> NetworkPolicy {
        NetworkPolicy::default()
    }

    /// Persists an optional local TMDB API key or v4 read token (no-op for memory stores).
    fn save_tmdb_token(&mut self, _token: Option<&str>) {}

    /// Loads an optional local TMDB API key or v4 read token (defaults to `None`).
    fn load_tmdb_token(&self) -> Option<String> {
        None
    }

    /// Persists user speed, connectivity, and quota-safety settings (no-op for memory stores).
    fn save_connection_config(&mut self, _config: &ConnectionConfig) {}

    /// Loads persisted speed, connectivity, and quota-safety settings.
    fn load_connection_config(&self) -> ConnectionConfig {
        ConnectionConfig::default()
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
}

impl<S: DownloadStore> AppService<S> {
    /// Creates a new [`AppService`] owning the given `store` and loading persisted state.
    pub fn new(store: S) -> Self {
        let quota = store.load_quota();
        let network_policy = store.load_network_policy();
        let connection_config = store.load_connection_config().normalized();
        let tmdb_token = store.load_tmdb_token();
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
        }
    }

    /// Returns the active [`ConnectionConfig`].
    pub const fn connection_config(&self) -> ConnectionConfig {
        self.connection_config
    }

    /// Normalizes and persists `config` into storage.
    pub fn set_connection_config(&mut self, config: ConnectionConfig) {
        let normalized = config.normalized();
        self.store.save_connection_config(&normalized);
        self.connection_config = normalized;
    }

    /// Returns the locally configured TMDB API key or v4 Read Access Token, if any.
    pub fn tmdb_token(&self) -> Option<&str> {
        self.tmdb_token.as_deref()
    }

    /// Persists or clears the local TMDB API key / Read Access Token.
    pub fn set_tmdb_token(&mut self, token: Option<String>) {
        let normalized = token.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        self.store.save_tmdb_token(normalized.as_deref());
        self.tmdb_token = normalized;
    }

    /// Returns the active [`NetworkPolicy`].
    pub const fn network_policy(&self) -> &NetworkPolicy {
        &self.network_policy
    }

    /// Validates, normalizes, and persists `policy` into storage.
    ///
    /// # Errors
    ///
    /// Returns an error string when `policy.proxy_url` is malformed, uses an unsupported scheme,
    /// or embeds plain-text credentials.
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
        self.store.save_network_policy(&policy);
        self.network_policy = policy;
        Ok(())
    }

    /// Evaluates the active [`NetworkPolicy`] against the supplied OS interface snapshots.
    pub fn evaluate_kill_switch(&self, interfaces: &[NetworkInterfaceInfo]) -> KillSwitchDecision {
        evaluate_kill_switch(&self.network_policy, interfaces)
    }

    /// Validates and registers a new download task, returning its assigned [`DownloadId`].
    ///
    /// Note the order: we validate via [`Download::new`] *before* saving so invalid tasks
    /// never enter the store.
    ///
    /// # Errors
    ///
    /// Propagates [`DomainError`] if domain validation fails (for example, an empty name).
    pub fn add_download(
        &mut self,
        name: impl Into<String>,
        kind: DownloadKind,
    ) -> Result<DownloadId, DomainError> {
        let id = self.store.next_id();
        // The `?` operator returns early with `Err(e)` if `Download::new` fails.
        let download = Download::new(id, name, kind)?;
        self.store.save(download);
        Ok(id)
    }

    /// Validates an HTTP/HTTPS URL and registers a new download task.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidUrl`] or [`DomainError::UnsupportedScheme`] if the URL is
    /// invalid or not `http`/`https`.
    pub fn add_http_download(
        &mut self,
        url: &str,
        name_override: Option<&str>,
    ) -> Result<DownloadId, DomainError> {
        let id = self.store.next_id();
        let download = Download::with_url(id, url, name_override)?;
        self.store.save(download);
        Ok(id)
    }

    /// Validates a magnet URI and registers a new BitTorrent download task.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidMagnet`] if the magnet URI is invalid.
    pub fn add_magnet_download(&mut self, magnet_uri: &str) -> Result<DownloadId, DomainError> {
        let id = self.store.next_id();
        let download = Download::with_magnet(id, magnet_uri)?;
        self.store.save(download);
        Ok(id)
    }

    /// Validates a local `.torrent` path and registers a new BitTorrent download task.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTorrentPath`] if the path is invalid.
    pub fn add_torrent_file_download(&mut self, path: &Path) -> Result<DownloadId, DomainError> {
        self.add_torrent_file_download_with_name(path, None)
    }

    /// Validates a local `.torrent` path and registers a BitTorrent download task using
    /// `name_override` (typically extracted from parsed `.torrent` metadata) when provided.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTorrentPath`] if the path is invalid.
    pub fn add_torrent_file_download_with_name(
        &mut self,
        path: &Path,
        name_override: Option<&str>,
    ) -> Result<DownloadId, DomainError> {
        let id = self.store.next_id();
        let download = Download::with_torrent_file_named(id, path, name_override)?;
        self.store.save(download);
        Ok(id)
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
                self.store.persist(*id);
                self.store.save_quota(&self.quota);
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
                self.store.persist(*id);
                self.store.save_quota(&self.quota);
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
                self.store.persist(*id);
                true
            }
        }
    }

    /// Persists all current download progress snapshots and quota counters to storage.
    pub fn persist_all(&mut self) {
        let ids: Vec<DownloadId> = self.store.list().iter().map(Download::id).collect();
        for id in ids {
            self.store.persist(id);
        }
        self.store.save_quota(&self.quota);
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
        self.store.save_quota(&self.quota);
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
        self.store.save_torrent_selection(id, indices);
    }

    /// Loads persisted file indices for a `.torrent` download, if any.
    pub fn load_torrent_selection(&self, id: DownloadId) -> Option<Vec<usize>> {
        self.store.load_torrent_selection(id)
    }

    /// Updates and persists the expected total byte count for `id` (for example after changing
    /// selected files inside a multi-file torrent).
    pub fn update_download_total(&mut self, id: DownloadId, bytes_total: Option<u64>) {
        if let Some(total) = bytes_total {
            let _ = self.update_download_selection_progress(id, None, total);
        } else if let Some(dl) = self.store.get_mut(id) {
            dl.update_progress(dl.bytes_done(), None, dl.speed_bytes_per_sec());
            self.store.persist(id);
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
            self.store.persist(id);
            return reopened;
        }
        false
    }

    /// Transitions an existing download into [`crate::domain::DownloadStatus::Downloading`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist, or [`AppError::Domain`] if the
    /// status transition is invalid.
    pub fn start_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        let download = self.store.get_mut(id).ok_or(AppError::NotFound(id))?;
        download.start()?;
        self.store.persist(id);
        Ok(())
    }

    /// Transitions an existing download into [`crate::domain::DownloadStatus::Paused`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist, or [`AppError::Domain`] if the
    /// status transition is invalid.
    pub fn pause_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        let download = self.store.get_mut(id).ok_or(AppError::NotFound(id))?;
        download.pause()?;
        self.store.persist(id);
        Ok(())
    }

    /// Transitions an existing download into [`crate::domain::DownloadStatus::Stopped`].
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist, or [`AppError::Domain`] if the
    /// status transition is invalid.
    pub fn stop_download(&mut self, id: DownloadId) -> Result<(), AppError> {
        let download = self.store.get_mut(id).ok_or(AppError::NotFound(id))?;
        download.stop()?;
        self.store.persist(id);
        Ok(())
    }

    /// Updates the queue [`Priority`] of an existing download.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist.
    pub fn set_priority(&mut self, id: DownloadId, priority: Priority) -> Result<(), AppError> {
        let download = self.store.get_mut(id).ok_or(AppError::NotFound(id))?;
        download.set_priority(priority);
        self.store.persist(id);
        Ok(())
    }

    /// Saves HTTP resume validators (`ETag` / `Last-Modified`) for `id`.
    pub fn save_resume_meta(&mut self, id: DownloadId, meta: &HttpResumeMeta) {
        self.store.save_resume_meta(id, meta);
    }

    /// Loads persisted HTTP resume validators for `id`, if available.
    pub fn load_resume_meta(&self, id: DownloadId) -> Option<HttpResumeMeta> {
        self.store.load_resume_meta(id)
    }

    /// Removes a download task from the store using the caller's explicit [`RemoveMode`].
    ///
    /// In Milestone 0.0.2 there are no on-disk files yet; Milestone 0.0.3+ will delegate
    /// `RemoveMode::DeleteFiles` to the filesystem adapter after removing metadata.
    ///
    /// # Errors
    ///
    /// Returns [`AppError::NotFound`] if `id` does not exist.
    pub fn remove_download(
        &mut self,
        id: DownloadId,
        _mode: RemoveMode,
    ) -> Result<Download, AppError> {
        self.store.remove(id).ok_or(AppError::NotFound(id))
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
        fn next_id(&mut self) -> DownloadId {
            self.counter += 1;
            DownloadId::new(self.counter)
        }

        fn save(&mut self, download: Download) {
            self.items.push(download);
        }

        fn list(&self) -> &[Download] {
            &self.items
        }

        fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
            self.items.iter_mut().find(|d| d.id() == id)
        }

        fn remove(&mut self, id: DownloadId) -> Option<Download> {
            self.items
                .iter()
                .position(|d| d.id() == id)
                .map(|idx| self.items.remove(idx))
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

        assert_eq!(result, Err(DomainError::EmptyName));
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
        assert!(service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 200,
            bytes_total: Some(1000),
            speed_bytes_per_sec: 100,
            downloaded_delta: 200,
            is_checking: false,
        })));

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
