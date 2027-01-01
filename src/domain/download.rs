//! Core `Download` entity and state-transition invariants.

use std::path::{Path, PathBuf};

use url::Url;

use super::filename::{percent_decode_segment, sanitize_filename};
use super::{DomainError, DownloadId, DownloadKind, DownloadStatus, Priority};

/// Unified representation of a user-visible download task.
///
/// Fields are private so callers cannot bypass invariants (such as non-empty names,
/// byte-counter consistency, or valid state transitions) by mutating fields directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    id: DownloadId,
    name: String,
    kind: DownloadKind,
    status: DownloadStatus,
    priority: Priority,
    source_url: Option<String>,
    // Always store byte counts as unsigned integers (`u64`), never floats, to avoid rounding drift.
    bytes_done: u64,
    // `Option<u64>` distinguishes "unknown total size" (`None`) from "0 bytes" (`Some(0)`).
    bytes_total: Option<u64>,
    speed_bytes_per_sec: u64,
    last_error: Option<String>,
    // Desktop HTTP owns one partial until promotion replaces it with the exact final path.
    http_output: Option<PathBuf>,
    http_file_identity: Option<String>,
}

impl Download {
    /// Creates a new download in [`DownloadStatus::Queued`] with zero bytes transferred.
    ///
    /// Accepts `impl Into<String>` so callers can pass either `&str` or an owned `String`
    /// ergonomically without extra boilerplate.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::EmptyName`] if `name` is empty or whitespace-only.
    pub fn new(
        id: DownloadId,
        name: impl Into<String>,
        kind: DownloadKind,
    ) -> Result<Self, DomainError> {
        let trimmed = name.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DomainError::EmptyName);
        }

        Ok(Self {
            id,
            name: trimmed,
            kind,
            status: DownloadStatus::Queued,
            priority: Priority::default(),
            source_url: None,
            bytes_done: 0,
            bytes_total: None,
            speed_bytes_per_sec: 0,
            last_error: None,
            http_output: None,
            http_file_identity: None,
        })
    }

    /// Creates an HTTP/HTTPS download task from an untrusted URL string.
    ///
    /// Rejects non-HTTP(S) schemes (such as `file://`, `ftp://`, or `javascript:`) so remote or
    /// browser-submitted URLs cannot access local files or unexpected protocols.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidUrl`] if parsing fails or [`DomainError::UnsupportedScheme`]
    /// if the scheme is not `http` or `https`.
    pub fn with_url(
        id: DownloadId,
        url_raw: &str,
        name_override: Option<&str>,
    ) -> Result<Self, DomainError> {
        let parsed =
            Url::parse(url_raw.trim()).map_err(|err| DomainError::InvalidUrl(err.to_string()))?;
        let scheme = parsed.scheme();
        if scheme != "http" && scheme != "https" {
            return Err(DomainError::UnsupportedScheme(scheme.to_string()));
        }

        let derived_owned: Option<String> =
            match name_override.map(str::trim).filter(|s| !s.is_empty()) {
                Some(custom) => Some(custom.to_owned()),
                None => parsed
                    .path_segments()
                    .and_then(|mut segs| segs.next_back())
                    .filter(|s| !s.is_empty())
                    .and_then(percent_decode_segment),
            };
        let derived = derived_owned.as_deref().unwrap_or("download.bin");

        let safe_name = sanitize_filename(derived);
        Ok(Self {
            id,
            name: safe_name,
            kind: DownloadKind::Http,
            status: DownloadStatus::Queued,
            priority: Priority::default(),
            source_url: Some(parsed.to_string()),
            bytes_done: 0,
            bytes_total: None,
            speed_bytes_per_sec: 0,
            last_error: None,
            http_output: None,
            http_file_identity: None,
        })
    }

    /// Creates a BitTorrent download task from a magnet URI (`magnet:?xt=urn:btih:...`).
    ///
    /// Security: magnet URIs can embed tracker passkeys, so callers must never log the raw URI.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidMagnet`] if the URI lacks `magnet:?` or a valid `xt=`
    /// BitTorrent info-hash prefix.
    pub fn with_magnet(id: DownloadId, magnet_uri: &str) -> Result<Self, DomainError> {
        let trimmed = magnet_uri.trim();
        if !trimmed.starts_with("magnet:?") {
            return Err(DomainError::InvalidMagnet(String::from(
                "must start with 'magnet:?'",
            )));
        }

        let parsed =
            Url::parse(trimmed).map_err(|err| DomainError::InvalidMagnet(err.to_string()))?;

        let mut has_bt_xt = false;
        let mut display_name: Option<String> = None;
        for (key, value) in parsed.query_pairs() {
            if key == "xt" {
                let lower = value.to_ascii_lowercase();
                if lower.starts_with("urn:btih:") || lower.starts_with("urn:btmh:") {
                    has_bt_xt = true;
                }
            } else if key == "dn" && !value.trim().is_empty() {
                display_name = Some(value.into_owned());
            }
        }

        if !has_bt_xt {
            return Err(DomainError::InvalidMagnet(String::from(
                "missing 'xt=urn:btih:' or 'xt=urn:btmh:' info hash",
            )));
        }

        let safe_name = display_name
            .as_deref()
            .map(sanitize_filename)
            .unwrap_or_else(|| String::from("magnet-download"));

        Ok(Self {
            id,
            name: safe_name,
            kind: DownloadKind::Torrent,
            status: DownloadStatus::Queued,
            priority: Priority::default(),
            source_url: Some(trimmed.to_string()),
            bytes_done: 0,
            bytes_total: None,
            speed_bytes_per_sec: 0,
            last_error: None,
            http_output: None,
            http_file_identity: None,
        })
    }

    /// Creates a BitTorrent download task from a local `.torrent` file path.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTorrentPath`] if the path is empty or does not have a
    /// `.torrent` extension.
    pub fn with_torrent_file(id: DownloadId, path: &Path) -> Result<Self, DomainError> {
        Self::with_torrent_file_named(id, path, None)
    }

    /// Creates a BitTorrent download task from a local `.torrent` file path using an optional
    /// metadata display name override.
    ///
    /// When `name_override` is non-empty, it is sanitized and used instead of the `.torrent`
    /// filename stem (for example, when `.torrent` is saved as `12345.torrent` on disk).
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTorrentPath`] if the path is empty or does not have a
    /// `.torrent` extension.
    pub fn with_torrent_file_named(
        id: DownloadId,
        path: &Path,
        name_override: Option<&str>,
    ) -> Result<Self, DomainError> {
        let raw = path.to_string_lossy().trim().to_string();
        if raw.is_empty() {
            return Err(DomainError::InvalidTorrentPath(String::from(
                "path must not be empty",
            )));
        }
        let is_torrent_ext = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
        if !is_torrent_ext {
            return Err(DomainError::InvalidTorrentPath(String::from(
                "file must have a .torrent extension",
            )));
        }

        let fallback_stem = path
            .file_stem()
            .and_then(std::ffi::OsStr::to_str)
            .unwrap_or("torrent-download");
        let raw_name = name_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_stem);
        let safe_name = sanitize_filename(raw_name);

        Ok(Self {
            id,
            name: safe_name,
            kind: DownloadKind::Torrent,
            status: DownloadStatus::Queued,
            priority: Priority::default(),
            source_url: Some(raw),
            bytes_done: 0,
            bytes_total: None,
            speed_bytes_per_sec: 0,
            last_error: None,
            http_output: None,
            http_file_identity: None,
        })
    }

    /// Reconstructs a [`Download`] from persisted storage (e.g., SQLite).
    ///
    /// Keeps `Download`'s fields private while letting persistence adapters restore saved tasks
    /// with `speed_bytes_per_sec` reset to `0`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_persisted(
        id: DownloadId,
        name: String,
        kind: DownloadKind,
        status: DownloadStatus,
        priority: Priority,
        source_url: Option<String>,
        bytes_done: u64,
        bytes_total: Option<u64>,
        last_error: Option<String>,
    ) -> Self {
        Self {
            id,
            name,
            kind,
            status,
            priority,
            source_url,
            bytes_done,
            bytes_total,
            speed_bytes_per_sec: 0,
            last_error,
            http_output: None,
            http_file_identity: None,
        }
    }

    /// The recorded partial or completed HTTP file. Never infer it from a display name.
    pub(crate) fn http_output(&self) -> Option<&Path> {
        self.http_output.as_deref()
    }

    /// A missing path is a legacy or new task. A recorded partial must belong to this task.
    pub(crate) fn has_invalid_saved_partial(&self) -> bool {
        self.kind == DownloadKind::Http
            && self.status != DownloadStatus::Completed
            && self.http_output.is_some()
            && !self.has_valid_http_partial()
    }

    /// Only the desktop's task-specific partial can be opened for resume or sidecar cleanup.
    pub(crate) fn has_valid_http_partial(&self) -> bool {
        self.http_output()
            .filter(|p| p.is_absolute())
            .and_then(Path::file_name)
            .and_then(std::ffi::OsStr::to_str)
            .and_then(|name| name.strip_prefix(&format!(".biotorrent-{}-", self.id.as_u64())))
            .and_then(|tail| tail.strip_suffix(".part"))
            .is_some_and(|stamp| !stamp.is_empty() && stamp.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Opaque metadata for checking that a completed output has not been replaced.
    pub(crate) fn http_file_identity(&self) -> Option<&str> {
        self.http_file_identity.as_deref()
    }

    pub(crate) fn set_http_output(&mut self, path: PathBuf, identity: Option<String>) {
        if self.kind == DownloadKind::Http {
            self.http_output = Some(path);
            self.http_file_identity = identity;
        }
    }

    /// A legacy task without a recorded partial cannot reuse progress from its old file.
    pub(crate) fn begin_http_output(&mut self, part: PathBuf) {
        self.set_http_output(part, None);
        self.bytes_done = 0;
        self.bytes_total = None;
        self.speed_bytes_per_sec = 0;
    }

    /// Returns the task's unique local identifier.
    pub const fn id(&self) -> DownloadId {
        self.id
    }

    /// Returns the sanitized display name of the task.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Updates the display name using sanitized input when non-empty and different.
    ///
    /// Returns `true` if the stored name changed.
    pub fn update_name(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let sanitized = sanitize_filename(trimmed);
        if matches!(sanitized.as_str(), "" | "download" | "download.bin") || self.name == sanitized
        {
            return false;
        }
        self.name = sanitized;
        true
    }

    /// Returns whether this is an HTTP or Torrent task.
    pub const fn kind(&self) -> DownloadKind {
        self.kind
    }

    /// Returns the current lifecycle status.
    pub const fn status(&self) -> DownloadStatus {
        self.status
    }

    /// Returns the task's queue priority.
    pub const fn priority(&self) -> Priority {
        self.priority
    }

    /// Updates the task's queue priority.
    pub fn set_priority(&mut self, priority: Priority) {
        self.priority = priority;
    }

    /// Returns the number of payload bytes downloaded so far.
    pub const fn bytes_done(&self) -> u64 {
        self.bytes_done
    }

    /// Returns the expected total payload size in bytes, or `None` if unknown.
    pub const fn bytes_total(&self) -> Option<u64> {
        self.bytes_total
    }

    /// Returns the source URL if this task was created from an HTTP/HTTPS URL.
    pub fn source_url(&self) -> Option<&str> {
        self.source_url.as_deref()
    }

    /// Returns the latest measured transfer speed in bytes per second.
    pub const fn speed_bytes_per_sec(&self) -> u64 {
        self.speed_bytes_per_sec
    }

    /// Returns the most recent sanitized failure message, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns completion progress in `[0.0, 1.0]` when `bytes_total` is known and positive.
    pub fn progress_fraction(&self) -> Option<f32> {
        let total = self.bytes_total?;
        if total == 0 {
            return Some(1.0);
        }
        Some((self.bytes_done as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }

    /// Returns `true` when the task is actively transferring or verifying pieces on disk.
    pub const fn is_active(&self) -> bool {
        matches!(
            self.status,
            DownloadStatus::Downloading | DownloadStatus::Checking
        )
    }

    /// Records live transfer progress and speed from an adapter event while active.
    ///
    /// Ignored for non-active statuses so late worker events cannot mutate `Queued`, `Paused`,
    /// `Stopped`, `Completed`, or `Failed` tasks.
    pub fn update_progress(
        &mut self,
        bytes_done: u64,
        bytes_total: Option<u64>,
        speed_bytes_per_sec: u64,
    ) {
        if !self.is_active() {
            return;
        }
        self.bytes_done = bytes_done;
        if bytes_total.is_some() {
            self.bytes_total = bytes_total;
        }
        self.speed_bytes_per_sec = speed_bytes_per_sec;
    }

    /// Records a known HTTP response length in bytes without changing progress or status.
    /// Missing lengths preserve the last known total. Torrent sizes come from file selection.
    pub(crate) fn record_http_total(&mut self, expected_total: Option<u64>) {
        if self.kind == DownloadKind::Http && expected_total.is_some() {
            self.bytes_total = expected_total;
        }
    }

    /// Records flushed bytes when a worker transitions to or confirms [`DownloadStatus::Paused`].
    ///
    /// Returns `false` and leaves the task untouched if it is `Queued`, `Stopped`, `Completed`,
    /// or `Failed`.
    pub fn acknowledge_pause(&mut self, bytes_done: u64) -> bool {
        if !self.is_active() && self.status != DownloadStatus::Paused {
            return false;
        }
        self.bytes_done = bytes_done;
        self.speed_bytes_per_sec = 0;
        self.status = DownloadStatus::Paused;
        true
    }

    /// A cancelled worker may finish flushing after the user has already queued a restart.
    pub(crate) fn acknowledge_requeued_pause(&mut self, bytes_done: u64) -> bool {
        if self.status != DownloadStatus::Queued {
            return false;
        }
        self.bytes_done = bytes_done;
        true
    }

    /// Updates byte counters after changing selected files inside a multi-file torrent.
    ///
    /// If the task was previously [`DownloadStatus::Completed`] and the new selection has
    /// remaining bytes to download (`selected_total > bytes_done`), transitions it back to
    /// [`DownloadStatus::Paused`] so it can be resumed immediately. Returns `true` when the
    /// task was reopened from `Completed`.
    pub fn update_selected_progress(
        &mut self,
        selected_done: Option<u64>,
        selected_total: u64,
    ) -> bool {
        self.bytes_done = selected_done.unwrap_or(self.bytes_done).min(selected_total);
        self.bytes_total = Some(selected_total);
        if self.status == DownloadStatus::Completed && selected_total > self.bytes_done {
            self.status = DownloadStatus::Paused;
            self.speed_bytes_per_sec = 0;
            self.last_error = None;
            return true;
        }
        false
    }

    /// Updates whether the task is verifying existing pieces on disk before transferring.
    ///
    /// Setting `checking = true` only applies while the task is active (`Downloading` or
    /// `Checking`), preventing late progress events from overwriting settled statuses.
    pub fn set_checking(&mut self, checking: bool) {
        if checking {
            if self.is_active() {
                self.status = DownloadStatus::Checking;
                self.speed_bytes_per_sec = 0;
            }
        } else if self.status == DownloadStatus::Checking {
            self.status = DownloadStatus::Downloading;
        }
    }

    /// Marks the task as [`DownloadStatus::Completed`] and clears transient speed/error state.
    pub fn mark_completed(&mut self, final_bytes: u64) {
        self.bytes_done = final_bytes;
        self.bytes_total = Some(final_bytes);
        self.speed_bytes_per_sec = 0;
        self.last_error = None;
        self.status = DownloadStatus::Completed;
    }

    /// Marks the task as [`DownloadStatus::Failed`] with a user-visible error summary.
    pub fn mark_failed(&mut self, message: impl Into<String>) {
        self.speed_bytes_per_sec = 0;
        self.last_error = Some(message.into());
        self.status = DownloadStatus::Failed;
    }

    /// Transitions the task into [`DownloadStatus::Downloading`].
    ///
    /// Allowed from [`DownloadStatus::Queued`], [`DownloadStatus::Paused`], or
    /// [`DownloadStatus::Stopped`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTransition`] if the task is already downloading, completed,
    /// or failed.
    pub fn start(&mut self) -> Result<(), DomainError> {
        match self.status {
            DownloadStatus::Queued
            | DownloadStatus::Paused
            | DownloadStatus::Stopped
            | DownloadStatus::Failed => {
                self.last_error = None;
                self.status = DownloadStatus::Downloading;
                Ok(())
            }
            from => Err(DomainError::InvalidTransition {
                from,
                to: DownloadStatus::Downloading,
            }),
        }
    }

    /// Returns a paused download to the queue, keeping its progress and priority.
    pub(crate) fn requeue(&mut self) -> Result<(), DomainError> {
        if self.status != DownloadStatus::Paused {
            return Err(DomainError::InvalidTransition {
                from: self.status,
                to: DownloadStatus::Queued,
            });
        }
        self.status = DownloadStatus::Queued;
        Ok(())
    }

    /// Transitions the task into [`DownloadStatus::Paused`].
    ///
    /// Allowed from [`DownloadStatus::Downloading`] or [`DownloadStatus::Queued`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTransition`] from any other status.
    pub fn pause(&mut self) -> Result<(), DomainError> {
        match self.status {
            DownloadStatus::Downloading | DownloadStatus::Checking | DownloadStatus::Queued => {
                self.speed_bytes_per_sec = 0;
                self.status = DownloadStatus::Paused;
                Ok(())
            }
            from => Err(DomainError::InvalidTransition {
                from,
                to: DownloadStatus::Paused,
            }),
        }
    }

    /// Transitions the task into [`DownloadStatus::Stopped`] while keeping it in the list.
    ///
    /// Unlike `remove`, stopping halts transfer activity without deleting task metadata or files.
    /// Allowed from [`DownloadStatus::Queued`], [`DownloadStatus::Downloading`], or
    /// [`DownloadStatus::Paused`]. Refused while [`DownloadStatus::Checking`] so checksum
    /// verification cannot be stopped mid-pass.
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTransition`] if the task is checking, already stopped,
    /// completed, or failed.
    pub fn stop(&mut self) -> Result<(), DomainError> {
        match self.status {
            DownloadStatus::Queued | DownloadStatus::Downloading | DownloadStatus::Paused => {
                self.speed_bytes_per_sec = 0;
                self.status = DownloadStatus::Stopped;
                Ok(())
            }
            from => Err(DomainError::InvalidTransition {
                from,
                to: DownloadStatus::Stopped,
            }),
        }
    }
}
