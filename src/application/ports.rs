//! Segregated persistence repository ports for the application layer.
//!
//! Splitting the former 32-method `DownloadStore` into four cohesive traits lets
//! each backend and test mock implement only the capabilities it needs while
//! keeping [`DownloadStore`] available via a blanket supertrait.

use crate::domain::network::{ConnectionConfig, NetworkPolicy};
use crate::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker};
use crate::domain::schedule::{ScheduleRule, SeedingPolicy};
use crate::domain::{Download, DownloadId, HttpResumeMeta, TorrentFileEntry};

use super::UiPreferences;

/// Core download task persistence and torrent/HTTP resume metadata.
pub trait DownloadRepository {
    /// Allocates the next unique [`DownloadId`].
    fn next_id(&mut self) -> Result<DownloadId, String>;

    /// Persists a newly created [`Download`]. Must not retain it on error.
    fn save(&mut self, download: Download) -> Result<(), String>;

    /// Returns a borrowed slice of all stored downloads.
    fn list(&self) -> &[Download];

    /// Returns a mutable reference to the download with `id`, if present.
    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download>;

    /// Removes and returns the download with `id`, retaining it on failure.
    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String>;

    /// Flushes in-memory changes for `id` to durable storage (no-op for memory stores).
    fn persist(&mut self, _id: DownloadId) -> Result<(), String> {
        Ok(())
    }

    /// Persists HTTP `ETag` / `Last-Modified` resume validators for `id`.
    fn save_resume_meta(&mut self, _id: DownloadId, _meta: &HttpResumeMeta) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted HTTP resume validators for `id`, if any.
    fn load_resume_meta(&self, _id: DownloadId) -> Result<Option<HttpResumeMeta>, String> {
        Ok(None)
    }

    /// Persists selected file indices for a `.torrent` download.
    fn save_torrent_selection(
        &mut self,
        _id: DownloadId,
        _indices: &[usize],
    ) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted selected file indices for a `.torrent` download, if any.
    fn load_torrent_selection(&self, _id: DownloadId) -> Result<Option<Vec<usize>>, String> {
        Ok(None)
    }

    /// Persists resolved file listing metadata for a torrent (magnet or `.torrent` file).
    fn save_torrent_files(
        &mut self,
        _id: DownloadId,
        _files: &[TorrentFileEntry],
    ) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted file listing metadata for a torrent, if any.
    fn load_torrent_files(&self, _id: DownloadId) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        Ok(None)
    }
}

/// Bandwidth quota counter and monthly policy persistence.
pub trait QuotaRepository {
    /// Persists aggregate bandwidth quota counters (no-op for memory stores).
    fn save_quota(&mut self, _tracker: &QuotaTracker) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted bandwidth quota counters (defaults to zero).
    fn load_quota(&self) -> Result<QuotaTracker, String> {
        Ok(QuotaTracker::default())
    }

    /// Persists the monthly [`QuotaPolicy`] (no-op for memory stores).
    fn save_quota_policy(&mut self, _policy: &QuotaPolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads the persisted monthly [`QuotaPolicy`].
    fn load_quota_policy(&self) -> Result<QuotaPolicy, String> {
        Ok(QuotaPolicy::default())
    }
}

/// Network, connection, queue, seeding, UI preference, and TMDB token persistence.
pub trait SettingsRepository {
    /// Persists the network privacy & VPN kill-switch policy.
    fn save_network_policy(&mut self, _policy: &NetworkPolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads the persisted network privacy & VPN kill-switch policy.
    fn load_network_policy(&self) -> Result<NetworkPolicy, String> {
        Ok(NetworkPolicy::default())
    }

    /// Persists an optional local TMDB API key or v4 read token.
    fn save_tmdb_token(&mut self, _token: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    /// Loads an optional local TMDB API key or v4 read token.
    fn load_tmdb_token(&self) -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Persists speed, connectivity, and quota-safety settings.
    fn save_connection_config(&mut self, _config: &ConnectionConfig) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted speed, connectivity, and quota-safety settings.
    fn load_connection_config(&self) -> Result<ConnectionConfig, String> {
        Ok(ConnectionConfig::default())
    }

    /// Persists the queue concurrency [`QueuePolicy`].
    fn save_queue_policy(&mut self, _policy: QueuePolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads the persisted queue concurrency [`QueuePolicy`].
    fn load_queue_policy(&self) -> Result<QueuePolicy, String> {
        Ok(QueuePolicy::default())
    }

    /// Persists the post-completion [`SeedingPolicy`].
    fn save_seeding_policy(&mut self, _policy: SeedingPolicy) -> Result<(), String> {
        Ok(())
    }

    /// Loads the persisted post-completion [`SeedingPolicy`].
    fn load_seeding_policy(&self) -> Result<SeedingPolicy, String> {
        Ok(SeedingPolicy::default())
    }

    /// Persists UI and global rate-limit [`UiPreferences`].
    fn save_ui_preferences(&mut self, _prefs: &UiPreferences) -> Result<(), String> {
        Ok(())
    }

    /// Loads persisted UI and global rate-limit [`UiPreferences`].
    fn load_ui_preferences(&self) -> Result<UiPreferences, String> {
        Ok(UiPreferences::default())
    }
}

/// Time-based bandwidth schedule persistence.
pub trait ScheduleRepository {
    /// Persists a new [`ScheduleRule`] and returns a unique, nonzero ID.
    fn save_schedule(&mut self, rule: &ScheduleRule) -> Result<u64, String> {
        Ok(rule.id)
    }

    /// Updates `enabled` on an existing persisted [`ScheduleRule`].
    fn update_schedule_enabled(&mut self, _id: u64, _enabled: bool) -> Result<(), String> {
        Ok(())
    }

    /// Loads all persisted [`ScheduleRule`] entries.
    fn load_schedules(&self) -> Result<Vec<ScheduleRule>, String> {
        Ok(Vec::new())
    }

    /// Deletes a persisted [`ScheduleRule`] by `id`.
    fn delete_schedule(&mut self, _id: u64) -> Result<(), String> {
        Ok(())
    }
}

/// Composite supertrait combining all application persistence ports.
///
/// Automatically implemented for any type implementing all four segregated traits.
pub trait DownloadStore:
    DownloadRepository + QuotaRepository + SettingsRepository + ScheduleRepository
{
}

impl<T> DownloadStore for T where
    T: DownloadRepository + QuotaRepository + SettingsRepository + ScheduleRepository
{
}
