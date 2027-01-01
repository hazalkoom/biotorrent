//! Pure domain model for download tasks.
//!
//! Everything in this module is synchronous, deterministic, and independent of any GUI, database,
//! or network crate. Putting state-transition rules here lets us test them directly in memory.

pub mod media_title;
pub mod network;
pub mod quota;
pub mod schedule;
pub mod transfer;

pub use transfer::{HttpResumeMeta, TransferEvent, TransferProgress};

use std::fmt;
use std::path::{Path, PathBuf};

use url::Url;

/// Opaque local identifier for a download task.
///
/// Using a tuple struct ("newtype") around `u64` prevents accidentally passing a raw integer
/// (like a byte count or queue index) where a download ID is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DownloadId(u64);

impl DownloadId {
    /// Creates a [`DownloadId`] from a raw `u64` value.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the underlying `u64` identifier.
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for DownloadId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Transfer protocol kind for a download task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadKind {
    /// Direct HTTP or HTTPS file download.
    Http,
    /// BitTorrent transfer (from `.torrent` file or magnet URI).
    Torrent,
}

impl fmt::Display for DownloadKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http => write!(f, "HTTP"),
            Self::Torrent => write!(f, "Torrent"),
        }
    }
}

/// Lifecycle state of a download task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    /// Waiting in the queue for an active transfer slot.
    Queued,
    /// Verifying existing payload pieces on disk before resuming active transfers.
    Checking,
    /// Actively transferring payload bytes.
    Downloading,
    /// Temporarily halted by user or quota/schedule policy; can be resumed.
    Paused,
    /// All expected payload bytes finished and passed verification.
    Completed,
    /// Stopped by the user while keeping the task entry in the list.
    Stopped,
    /// Terminated due to an unrecovered error.
    Failed,
}

impl fmt::Display for DownloadStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Queued => write!(f, "Queued"),
            Self::Checking => write!(f, "Checking"),
            Self::Downloading => write!(f, "Downloading"),
            Self::Paused => write!(f, "Paused"),
            Self::Completed => write!(f, "Completed"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Failed => write!(f, "Failed"),
        }
    }
}

/// Queue scheduling priority for a download task.
///
/// `#[derive(Default)]` paired with `#[default]` on [`Priority::Normal`] lets structs and tests
/// construct a default priority without hardcoding a magic number or string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    /// Background priority; yields queue slots to normal and high-priority tasks.
    Low,
    /// Standard priority assigned to newly added downloads.
    #[default]
    Normal,
    /// Elevated priority; scheduled ahead of normal and low-priority tasks.
    High,
}

impl fmt::Display for Priority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Low => write!(f, "Low"),
            Self::Normal => write!(f, "Normal"),
            Self::High => write!(f, "High"),
        }
    }
}

/// Errors produced when constructing or mutating domain entities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainError {
    /// A download name was empty or contained only whitespace.
    EmptyName,
    /// A URL string could not be parsed according to the WHATWG URL standard.
    InvalidUrl(String),
    /// A URL used a scheme other than `http` or `https`.
    UnsupportedScheme(String),
    /// A magnet URI was missing the `magnet:?` prefix or `xt=urn:btih:`/`btmh:` topic.
    InvalidMagnet(String),
    /// A `.torrent` file path was empty or did not end with `.torrent`.
    InvalidTorrentPath(String),
    /// A requested state transition is not permitted from the current status.
    InvalidTransition {
        /// Status before the attempted transition.
        from: DownloadStatus,
        /// Target status that was rejected.
        to: DownloadStatus,
    },
}

impl fmt::Display for DomainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyName => write!(f, "download name must not be empty"),
            Self::InvalidUrl(msg) => write!(f, "invalid URL: {msg}"),
            Self::UnsupportedScheme(scheme) => {
                write!(
                    f,
                    "unsupported URL scheme '{scheme}'; only http and https are allowed"
                )
            }
            Self::InvalidMagnet(msg) => write!(f, "invalid magnet URI: {msg}"),
            Self::InvalidTorrentPath(msg) => write!(f, "invalid .torrent path: {msg}"),
            Self::InvalidTransition { from, to } => {
                write!(f, "cannot transition download from {from} to {to}")
            }
        }
    }
}

/// Metadata for a single file inside a BitTorrent payload, owned by our domain layer.
///
/// Keeping this struct in `domain` lets the UI and application inspect/select torrent files
/// without importing `librqbit` types.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFileEntry {
    /// Zero-based file index inside the torrent metadata.
    pub index: usize,
    /// Sanitized relative path inside the torrent's save root.
    pub relative_path: String,
    /// File size in bytes.
    pub length_bytes: u64,
    /// Whether this file is selected for download.
    pub selected: bool,
}

/// Summary of total torrent payload size vs. user-selected file subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TorrentSizeSummary {
    /// Total byte size across all files inside the torrent.
    pub full_bytes: u64,
    /// Total byte size across selected files only.
    pub selected_bytes: u64,
    /// Number of currently selected files.
    pub selected_count: usize,
    /// Total number of files in the torrent.
    pub total_count: usize,
}

/// Computes inclusive byte ranges `(start, end)` for parallel HTTP `Range` downloads.
///
/// Guarantees zero gaps, zero overlaps, and exact coverage of `0..total_bytes`.
/// Returns an empty vector when `total_bytes == 0`, or a single range `(0, total_bytes - 1)`
/// when `connections <= 1` or `total_bytes < min_segment_bytes`.
pub fn plan_http_segments(
    total_bytes: u64,
    connections: u8,
    min_segment_bytes: u64,
) -> Vec<(u64, u64)> {
    if total_bytes == 0 {
        return Vec::new();
    }
    let count = u64::from(connections.clamp(1, 8));
    if count <= 1 || total_bytes < min_segment_bytes {
        return vec![(0, total_bytes - 1)];
    }
    let parts = count.min(total_bytes);
    let base = total_bytes / parts;
    let remainder = total_bytes % parts;
    let mut ranges = Vec::with_capacity(parts as usize);
    let mut cursor = 0u64;
    for i in 0..parts {
        let len = base + u64::from(i < remainder);
        let end = cursor + len - 1;
        ranges.push((cursor, end));
        cursor = end + 1;
    }
    ranges
}

/// Computes total torrent size alongside the selected-files byte size and file counts.
pub fn summarize_torrent_files(files: &[TorrentFileEntry]) -> TorrentSizeSummary {
    let mut summary = TorrentSizeSummary {
        total_count: files.len(),
        ..Default::default()
    };
    for entry in files {
        summary.full_bytes = summary.full_bytes.saturating_add(entry.length_bytes);
        if entry.selected {
            summary.selected_bytes = summary.selected_bytes.saturating_add(entry.length_bytes);
            summary.selected_count += 1;
        }
    }
    summary
}

impl std::error::Error for DomainError {}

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

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes a single percent-encoded URL path segment into valid UTF-8.
///
/// Returns `None` on malformed/truncated `%` escapes, NUL bytes (`%00`), or invalid UTF-8 so
/// callers fall back cleanly to `"download.bin"`.
fn percent_decode_segment(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            let hi = hex_val(*bytes.get(i + 1)?)?;
            let lo = hex_val(*bytes.get(i + 2)?)?;
            let decoded = (hi << 4) | lo;
            if decoded == 0 {
                return None;
            }
            out.push(decoded);
            i += 3;
        } else if b == 0 {
            return None;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Sanitizes an untrusted filename from a URL or `Content-Disposition` header.
///
/// Security invariant:
/// - Never allows `/`, `\`, `..`, or control characters to escape the target save directory.
/// - Rejects Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`,
///   `LPT1`..`LPT9`) so the same code is safe on both Linux and Windows.
pub fn sanitize_filename(raw: &str) -> String {
    // Take only the final path segment if any directory separators were included.
    let tail = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = tail
        .chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');

    if trimmed.is_empty() || trimmed == ".." || trimmed == "." {
        return String::from("download.bin");
    }

    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_windows_reserved_name(stem) {
        return format!("_{trimmed}");
    }

    trimmed.to_string()
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn candidate_name(stem: &str, ext: Option<&str>, index: u32) -> String {
    match ext {
        Some(ext) if !ext.is_empty() => format!("{stem} ({index}).{ext}"),
        _ => format!("{stem} ({index})"),
    }
}

fn fallback_candidate_name(stem: &str, ext: Option<&str>, attempt: u64) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    match ext {
        Some(ext) if !ext.is_empty() => format!("{stem}-copy-{nanos}-{attempt}.{ext}"),
        _ => format!("{stem}-copy-{nanos}-{attempt}"),
    }
}

/// Resolves a non-colliding destination path inside `dir` for `filename`.
///
/// Safety invariant: never silently overwrites an existing file. If `dir/filename` already
/// exists, appends ` (1)`, ` (2)`, ... before the extension, then falls back to a verified
/// unique timestamped suffix after `9999` collisions.
pub fn resolve_non_colliding_path(dir: &Path, filename: &str) -> PathBuf {
    let safe = sanitize_filename(filename);
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }

    let path = Path::new(&safe);
    let stem = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("download");
    let ext = path.extension().and_then(std::ffi::OsStr::to_str);

    for n in 1..=9999u32 {
        let next = dir.join(candidate_name(stem, ext, n));
        if !next.exists() {
            return next;
        }
    }

    for attempt in 1..=1000u64 {
        let next = dir.join(fallback_candidate_name(stem, ext, attempt));
        if !next.exists() {
            return next;
        }
    }

    dir.join(fallback_candidate_name(stem, ext, 1001))
}

/// Atomically promotes `part_path` to a non-colliding path inside `save_dir` without ever
/// replacing an existing destination file.
///
/// Uses `std::fs::hard_link` (atomic `EEXIST` on collision) followed by removing `part_path`.
/// If the filesystem does not support hard links, falls back to `OpenOptions::create_new(true)`
/// with a copy-and-remove so concurrent creators still cannot overwrite each other.
///
/// # Errors
///
/// Returns a descriptive error string if no unique destination can be created or if the file
/// system operation fails.
pub fn finalize_part_file_no_overwrite(
    part_path: &Path,
    save_dir: &Path,
    filename: &str,
) -> Result<PathBuf, String> {
    promote_part_file(part_path, save_dir, filename).map(|file| file.path)
}

pub(crate) struct PromotedFile {
    pub path: PathBuf,
    // Promotion can succeed on a filesystem without usable timestamps. The worker
    // must still report completion, but later deletion needs a verified identity.
    pub metadata: Option<std::fs::Metadata>,
}

// Some volumes do not support hard links. Exclusive creation keeps collision handling
// identical to the link path, including when another download wins the same name.
fn copy_part_file(part_path: &Path, candidate: PathBuf) -> Result<Option<PromotedFile>, String> {
    let mut src =
        std::fs::File::open(part_path).map_err(|e| format!("failed to open .part file: {e}"))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        options.share_mode(FILE_SHARE_READ);
    }
    let mut dst = match options.open(&candidate) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(None),
        Err(e) => return Err(format!("failed to finalize file: {e}")),
    };
    std::io::copy(&mut src, &mut dst).map_err(|e| format!("failed to copy .part file: {e}"))?;
    #[cfg(windows)]
    let metadata = {
        // Windows may only publish the last-write time after the writer closes.
        // Pin the same file for inspection while the writer still prevents renames.
        let reader = std::fs::File::open(&candidate).ok();
        drop(dst);
        reader.and_then(|file| file.metadata().ok())
    };
    #[cfg(not(windows))]
    let metadata = dst.metadata().ok();
    drop(src);
    let _ = std::fs::remove_file(part_path);
    Ok(Some(PromotedFile {
        path: candidate,
        metadata,
    }))
}

pub(crate) fn promote_part_file(
    part_path: &Path,
    save_dir: &Path,
    filename: &str,
) -> Result<PromotedFile, String> {
    let safe = sanitize_filename(filename);
    let path = Path::new(&safe);
    let stem = path
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("download");
    let ext = path.extension().and_then(std::ffi::OsStr::to_str);

    let try_link_or_copy = |candidate: PathBuf| -> Result<Option<PromotedFile>, String> {
        match std::fs::hard_link(part_path, &candidate) {
            Ok(()) => {
                // The partial is still our link to the file even if the user moves the
                // new destination before the desktop consumes the completion event.
                let metadata = std::fs::symlink_metadata(part_path).ok();
                let _ = std::fs::remove_file(part_path);
                Ok(Some(PromotedFile {
                    path: candidate,
                    metadata,
                }))
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(_) => copy_part_file(part_path, candidate),
        }
    };

    let first = save_dir.join(&safe);
    if let Some(file) = try_link_or_copy(first)? {
        return Ok(file);
    }
    for n in 1..=9999u32 {
        let candidate = save_dir.join(candidate_name(stem, ext, n));
        if let Some(file) = try_link_or_copy(candidate)? {
            return Ok(file);
        }
    }
    for attempt in 1..=1000u64 {
        let candidate = save_dir.join(fallback_candidate_name(stem, ext, attempt));
        if let Some(file) = try_link_or_copy(candidate)? {
            return Ok(file);
        }
    }
    Err(String::from(
        "could not allocate a unique destination filename",
    ))
}

/// Formats an unsigned byte count for human-readable UI display.
///
/// Byte counters are always stored as exact `u64` internally and converted to `KB`/`MB`/`GB`
/// only at the UI formatting boundary.
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats an estimated time remaining (`ETA`) from exact byte counters and throughput.
///
/// Returns `"—"` when total size is unknown, throughput is zero, or transfer is already complete.
pub fn format_eta(bytes_done: u64, bytes_total: Option<u64>, speed_bps: u64) -> String {
    let Some(total) = bytes_total else {
        return String::from("—");
    };
    if speed_bps == 0 || bytes_done >= total {
        return String::from("—");
    }

    let remaining = total.saturating_sub(bytes_done);
    let secs = remaining / speed_bps;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        let mins = secs / 60;
        let rem_secs = secs % 60;
        format!("{mins}m {rem_secs:02}s")
    } else if secs < 86_400 {
        let hours = secs / 3_600;
        let mins = (secs % 3_600) / 60;
        format!("{hours}h {mins:02}m")
    } else {
        let days = secs / 86_400;
        let hours = (secs % 86_400) / 3_600;
        format!("{days}d {hours:02}h")
    }
}

// `#[cfg(test)]` ensures unit tests are compiled and run only during `cargo test`,
// never included in release binaries.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_download_starts_queued_with_trimmed_name() {
        let dl = Download::new(DownloadId::new(1), "  ubuntu.iso  ", DownloadKind::Http)
            .expect("valid name should succeed");

        assert_eq!(dl.id(), DownloadId::new(1));
        assert_eq!(dl.name(), "ubuntu.iso");
        assert_eq!(dl.kind(), DownloadKind::Http);
        assert_eq!(dl.status(), DownloadStatus::Queued);
        assert_eq!(dl.priority(), Priority::Normal);
        assert_eq!(dl.bytes_done(), 0);
        assert_eq!(dl.bytes_total(), None);
    }

    #[test]
    fn set_priority_updates_task_priority() {
        let mut dl = Download::new(DownloadId::new(1), "debian.iso", DownloadKind::Http)
            .expect("valid name");

        dl.set_priority(Priority::High);
        assert_eq!(dl.priority(), Priority::High);

        dl.set_priority(Priority::Low);
        assert_eq!(dl.priority(), Priority::Low);
    }

    #[test]
    fn stop_transitions_from_active_and_paused_states_and_rejects_stopped() {
        let mut dl =
            Download::new(DownloadId::new(1), "arch.iso", DownloadKind::Http).expect("valid name");
        dl.start().expect("queued -> downloading");
        dl.stop().expect("downloading -> stopped");
        assert_eq!(dl.status(), DownloadStatus::Stopped);

        assert_eq!(
            dl.stop(),
            Err(DomainError::InvalidTransition {
                from: DownloadStatus::Stopped,
                to: DownloadStatus::Stopped,
            })
        );

        let mut paused = Download::new(DownloadId::new(2), "nix.torrent", DownloadKind::Torrent)
            .expect("valid name");
        paused.pause().expect("queued -> paused");
        paused.stop().expect("paused -> stopped");
        assert_eq!(paused.status(), DownloadStatus::Stopped);
    }

    #[test]
    fn empty_or_whitespace_name_is_rejected() {
        assert_eq!(
            Download::new(DownloadId::new(1), "   ", DownloadKind::Torrent),
            Err(DomainError::EmptyName)
        );
    }

    #[test]
    fn requeue_accepts_only_paused_downloads_and_preserves_progress() {
        let mut dl = Download::new(DownloadId::new(1), "first", DownloadKind::Http).expect("add");
        assert!(dl.requeue().is_err());
        dl.start().expect("start");
        dl.set_priority(Priority::High);
        dl.update_progress(2, Some(8), 1);
        assert!(dl.requeue().is_err());
        dl.pause().expect("pause");
        dl.requeue().expect("requeue");
        assert_eq!(dl.status(), DownloadStatus::Queued);
        assert_eq!(dl.bytes_done(), 2);
        assert_eq!(dl.bytes_total(), Some(8));
        assert_eq!(dl.priority(), Priority::High);
        dl.stop().expect("stop");
        assert!(dl.requeue().is_err());
        assert_eq!(dl.status(), DownloadStatus::Stopped);
    }

    #[test]
    fn valid_start_and_pause_transitions_succeed() {
        let mut dl = Download::new(DownloadId::new(1), "archive.tar.gz", DownloadKind::Http)
            .expect("valid name");

        assert!(dl.start().is_ok());
        assert_eq!(dl.status(), DownloadStatus::Downloading);

        assert!(dl.pause().is_ok());
        assert_eq!(dl.status(), DownloadStatus::Paused);
    }

    #[test]
    fn pausing_an_already_paused_download_returns_invalid_transition() {
        let mut dl = Download::new(DownloadId::new(1), "distro.torrent", DownloadKind::Torrent)
            .expect("valid name");
        dl.pause().expect("queued -> paused is valid");

        assert_eq!(
            dl.pause(),
            Err(DomainError::InvalidTransition {
                from: DownloadStatus::Paused,
                to: DownloadStatus::Paused,
            })
        );
    }

    #[test]
    fn with_url_accepts_http_https_and_rejects_unsafe_schemes() {
        let ok = Download::with_url(
            DownloadId::new(1),
            "https://example.com/files/ubuntu-24.04.iso",
            None,
        )
        .expect("https should be accepted");
        assert_eq!(ok.name(), "ubuntu-24.04.iso");
        assert_eq!(
            ok.source_url(),
            Some("https://example.com/files/ubuntu-24.04.iso")
        );

        assert_eq!(
            Download::with_url(DownloadId::new(2), "file:///etc/passwd", None),
            Err(DomainError::UnsupportedScheme(String::from("file")))
        );
        assert!(matches!(
            Download::with_url(DownloadId::new(3), "not a url", None),
            Err(DomainError::InvalidUrl(_))
        ));
    }

    #[test]
    fn sanitize_filename_blocks_traversal_and_windows_reserved_names() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("..\\..\\secret.txt"), "secret.txt");
        assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_filename("..."), "download.bin");
    }

    #[test]
    fn resolve_non_colliding_path_appends_counter_when_file_exists() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!("rustorrent_path_test_{nanos}"));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");

        let first = resolve_non_colliding_path(&temp_dir, "sample.bin");
        assert_eq!(first, temp_dir.join("sample.bin"));
        std::fs::write(&first, b"existing").expect("write existing");

        let second = resolve_non_colliding_path(&temp_dir, "sample.bin");
        assert_eq!(second, temp_dir.join("sample (1).bin"));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn progress_and_format_bytes_behave_accurately() {
        let mut dl = Download::with_url(
            DownloadId::new(1),
            "http://localhost/file.bin",
            Some("file.bin"),
        )
        .expect("valid");
        dl.start().expect("start");
        dl.update_progress(512, Some(1024), 2048);
        assert_eq!(dl.progress_fraction(), Some(0.5));
        assert_eq!(dl.speed_bytes_per_sec(), 2048);

        dl.mark_completed(1024);
        assert_eq!(dl.status(), DownloadStatus::Completed);
        assert_eq!(dl.progress_fraction(), Some(1.0));
        assert_eq!(dl.speed_bytes_per_sec(), 0);

        assert_eq!(format_bytes(500), "500 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
    }

    #[test]
    fn with_magnet_parses_dn_and_rejects_invalid_uris() {
        let dl = Download::with_magnet(
            DownloadId::new(1),
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu%20ISO",
        )
        .expect("valid magnet");
        assert_eq!(dl.kind(), DownloadKind::Torrent);
        assert_eq!(dl.name(), "Ubuntu ISO");

        assert!(matches!(
            Download::with_magnet(DownloadId::new(2), "https://example.com/file.iso"),
            Err(DomainError::InvalidMagnet(_))
        ));
        assert!(matches!(
            Download::with_magnet(DownloadId::new(3), "magnet:?dn=NoHash"),
            Err(DomainError::InvalidMagnet(_))
        ));
    }

    #[test]
    fn with_torrent_file_validates_extension_and_sanitizes_name() {
        let dl =
            Download::with_torrent_file(DownloadId::new(1), Path::new("/tmp/debian-12.torrent"))
                .expect("valid torrent path");
        assert_eq!(dl.kind(), DownloadKind::Torrent);
        assert_eq!(dl.name(), "debian-12");

        assert!(matches!(
            Download::with_torrent_file(DownloadId::new(2), Path::new("/tmp/notes.txt")),
            Err(DomainError::InvalidTorrentPath(_))
        ));
    }

    #[test]
    fn with_torrent_file_named_uses_sanitized_metadata_name() {
        let dl = Download::with_torrent_file_named(
            DownloadId::new(1),
            Path::new("/tmp/998811.torrent"),
            Some("  Ubuntu 24.04 Desktop  "),
        )
        .expect("valid named torrent");
        assert_eq!(dl.name(), "Ubuntu 24.04 Desktop");

        let fallback = Download::with_torrent_file_named(
            DownloadId::new(2),
            Path::new("/tmp/debian-12.torrent"),
            Some("   "),
        )
        .expect("whitespace override falls back to stem");
        assert_eq!(fallback.name(), "debian-12");
    }

    #[test]
    fn format_eta_covers_unknown_idle_completed_and_time_units() {
        assert_eq!(format_eta(100, None, 50), "—");
        assert_eq!(format_eta(100, Some(1000), 0), "—");
        assert_eq!(format_eta(1000, Some(1000), 100), "—");
        assert_eq!(format_eta(0, Some(450), 10), "45s");
        assert_eq!(format_eta(0, Some(125 * 100), 100), "2m 05s");
        assert_eq!(format_eta(0, Some(7_380 * 10), 10), "2h 03m");
        assert_eq!(format_eta(0, Some(180_000), 1), "2d 02h");
    }

    #[test]
    fn checking_transitions_between_downloading_paused_and_stopped() {
        let mut dl = Download::new(DownloadId::new(1), "ubuntu.iso", DownloadKind::Torrent)
            .expect("valid name");
        dl.start().expect("start");
        dl.update_progress(250, Some(1000), 500);
        dl.set_checking(true);
        assert_eq!(dl.status(), DownloadStatus::Checking);
        assert_eq!(dl.speed_bytes_per_sec(), 0);

        dl.set_checking(false);
        assert_eq!(dl.status(), DownloadStatus::Downloading);

        dl.set_checking(true);
        dl.pause().expect("pause from checking");
        assert_eq!(dl.status(), DownloadStatus::Paused);

        dl.start().expect("restart");
        dl.set_checking(true);
        assert_eq!(
            dl.stop(),
            Err(DomainError::InvalidTransition {
                from: DownloadStatus::Checking,
                to: DownloadStatus::Stopped,
            })
        );
        assert_eq!(dl.status(), DownloadStatus::Checking);

        dl.set_checking(false);
        dl.stop().expect("stop after checking finishes");
        assert_eq!(dl.status(), DownloadStatus::Stopped);
    }

    #[test]
    fn progress_checking_and_pause_ack_ignore_inactive_statuses() {
        let mut dl = Download::new(DownloadId::new(1), "ubuntu.iso", DownloadKind::Torrent)
            .expect("valid name");
        // Queued ignores progress, checking, and pause acknowledgements.
        dl.update_progress(10, Some(100), 50);
        dl.set_checking(true);
        assert!(!dl.acknowledge_pause(10));
        assert_eq!(dl.status(), DownloadStatus::Queued);
        assert_eq!(dl.bytes_done(), 0);
        assert_eq!(dl.bytes_total(), None);

        // Paused ignores late progress and checking, but accepts worker pause confirmation.
        dl.start().expect("start");
        dl.update_progress(100, Some(1000), 500);
        dl.pause().expect("pause");
        dl.update_progress(999, Some(2000), 999);
        dl.set_checking(true);
        assert_eq!(dl.status(), DownloadStatus::Paused);
        assert_eq!(dl.bytes_done(), 100);
        assert_eq!(dl.bytes_total(), Some(1000));
        assert_eq!(dl.speed_bytes_per_sec(), 0);
        assert!(dl.acknowledge_pause(120));
        assert_eq!(dl.bytes_done(), 120);

        // Stopped, Completed, and Failed ignore all three.
        dl.stop().expect("stop");
        dl.update_progress(500, Some(2000), 100);
        dl.set_checking(true);
        assert!(!dl.acknowledge_pause(500));
        assert_eq!(dl.status(), DownloadStatus::Stopped);
        assert_eq!(dl.bytes_done(), 120);

        dl.start().expect("restart");
        dl.mark_failed("boom");
        dl.update_progress(5, Some(2000), 100);
        dl.set_checking(true);
        assert!(!dl.acknowledge_pause(5));
        assert_eq!(dl.status(), DownloadStatus::Failed);
        assert_eq!(dl.bytes_done(), 120);

        dl.start().expect("reopen from failed");
        dl.mark_completed(1000);
        dl.update_progress(5, Some(2000), 100);
        dl.set_checking(true);
        assert!(!dl.acknowledge_pause(5));
        assert_eq!(dl.status(), DownloadStatus::Completed);
        assert_eq!(dl.bytes_done(), 1000);
    }

    #[test]
    fn summarize_torrent_files_separates_full_and_selected_totals() {
        let mut entries = vec![
            TorrentFileEntry {
                index: 0,
                relative_path: String::from("ep1.mkv"),
                length_bytes: 1_500_000,
                selected: true,
            },
            TorrentFileEntry {
                index: 1,
                relative_path: String::from("ep2.mkv"),
                length_bytes: 2_500_000,
                selected: false,
            },
            TorrentFileEntry {
                index: 2,
                relative_path: String::from("ep3.mkv"),
                length_bytes: 1_000_000,
                selected: true,
            },
        ];

        let partial = summarize_torrent_files(&entries);
        assert_eq!(partial.full_bytes, 5_000_000);
        assert_eq!(partial.selected_bytes, 2_500_000);
        assert_eq!(partial.selected_count, 2);
        assert_eq!(partial.total_count, 3);

        for entry in &mut entries {
            entry.selected = true;
        }
        let all = summarize_torrent_files(&entries);
        assert_eq!(all.full_bytes, all.selected_bytes);
        assert_eq!(all.selected_count, 3);

        for entry in &mut entries {
            entry.selected = false;
        }
        let none = summarize_torrent_files(&entries);
        assert_eq!(none.full_bytes, 5_000_000);
        assert_eq!(none.selected_bytes, 0);
        assert_eq!(none.selected_count, 0);
    }

    #[test]
    fn update_selected_progress_reopens_completed_download_and_recalculates_fraction() {
        let mut dl = Download::new(DownloadId::new(9), "Show", DownloadKind::Torrent)
            .expect("valid download");
        dl.mark_completed(500);
        assert_eq!(dl.status(), DownloadStatus::Completed);
        assert_eq!(dl.progress_fraction(), Some(1.0));

        let reopened = dl.update_selected_progress(Some(500), 1000);
        assert!(reopened);
        assert_eq!(dl.status(), DownloadStatus::Paused);
        assert_eq!(dl.bytes_done(), 500);
        assert_eq!(dl.bytes_total(), Some(1000));
        assert_eq!(dl.progress_fraction(), Some(0.5));
        assert!(dl.start().is_ok());

        let reopened_after_skip = dl.update_selected_progress(None, 300);
        assert!(!reopened_after_skip);
        assert_eq!(dl.bytes_done(), 300);
        assert_eq!(dl.bytes_total(), Some(300));
    }

    #[test]
    fn plan_http_segments_covers_total_with_no_gaps_or_overlaps() {
        assert!(plan_http_segments(0, 4, 1024).is_empty());
        assert_eq!(plan_http_segments(1, 4, 1024), vec![(0, 0)]);
        assert_eq!(plan_http_segments(500, 4, 1024), vec![(0, 499)]);
        assert_eq!(plan_http_segments(10_000, 1, 1024), vec![(0, 9_999)]);

        for total in [7u64, 100, 1023, 8 * 1024 * 1024, 10_000_019] {
            for conns in [2u8, 4, 6, 8, 16] {
                let segs = plan_http_segments(total, conns, 1);
                assert!(!segs.is_empty());
                assert!(segs.len() <= 8);
                assert_eq!(segs[0].0, 0);
                assert_eq!(segs.last().expect("non-empty").1, total - 1);
                for pair in segs.windows(2) {
                    assert_eq!(pair[0].1 + 1, pair[1].0);
                }
            }
        }
    }

    #[test]
    fn with_url_percent_decodes_and_sanitizes_filenames() {
        let dl_space =
            Download::with_url(DownloadId::new(1), "http://example.com/My%20File.iso", None)
                .expect("valid url");
        assert_eq!(dl_space.name(), "My File.iso");

        let dl_trav = Download::with_url(
            DownloadId::new(2),
            "http://example.com/a%2F..%2Fevil.exe",
            None,
        )
        .expect("valid url");
        assert_eq!(dl_trav.name(), "evil.exe");

        let dl_bad_hex =
            Download::with_url(DownloadId::new(3), "http://example.com/bad%ZZ.bin", None)
                .expect("valid url");
        assert_eq!(dl_bad_hex.name(), "download.bin");

        let dl_bad_utf8 =
            Download::with_url(DownloadId::new(4), "http://example.com/%FF%FE.bin", None)
                .expect("valid url");
        assert_eq!(dl_bad_utf8.name(), "download.bin");

        let dl_empty =
            Download::with_url(DownloadId::new(5), "http://example.com/", None).expect("valid url");
        assert_eq!(dl_empty.name(), "download.bin");

        let dl_override = Download::with_url(
            DownloadId::new(6),
            "http://example.com/My%20File.iso",
            Some("Custom%20Name.bin"),
        )
        .expect("valid url");
        assert_eq!(dl_override.name(), "Custom%20Name.bin");
    }

    #[test]
    fn copy_part_file_records_the_closed_destination_and_preserves_collisions() {
        let dir = std::env::temp_dir().join(format!("biotorrent-copy-{}", std::process::id()));
        std::fs::create_dir(&dir).expect("fresh directory");
        let part = dir.join("file.part");
        let existing = dir.join("file");
        let destination = dir.join("file (1)");
        assert!(copy_part_file(&part, destination.clone()).is_err());
        assert!(!destination.exists());
        std::fs::write(&existing, b"old").expect("existing file");
        std::fs::write(&part, b"new").expect("partial");
        assert!(
            copy_part_file(&part, existing.clone())
                .expect("collision")
                .is_none()
        );
        assert_eq!(std::fs::read(existing).expect("original"), b"old");
        let promoted = copy_part_file(&part, destination.clone())
            .expect("copy")
            .expect("new file");
        assert_eq!(promoted.path, destination);
        assert!(!part.exists());
        let saved = promoted.metadata.expect("captured metadata");
        let closed = std::fs::metadata(&destination).expect("closed file");
        assert_eq!(saved.len(), 3);
        assert_eq!(
            saved.modified().expect("saved time"),
            closed.modified().expect("closed time")
        );
        assert_eq!(std::fs::read(destination).expect("copy"), b"new");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn finalize_part_file_no_overwrite_never_replaces_existing_files() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("biotorrent_finalize_{nanos}"));
        std::fs::create_dir_all(&dir).expect("mkdir");

        let existing = dir.join("sample.bin");
        std::fs::write(&existing, b"EXISTING").expect("write existing");
        let part = dir.join("sample.bin.part");
        std::fs::write(&part, b"NEW_DATA").expect("write part");

        let final_path = finalize_part_file_no_overwrite(&part, &dir, "sample.bin")
            .expect("finalize without overwrite");
        assert_eq!(final_path, dir.join("sample (1).bin"));
        assert_eq!(
            std::fs::read(&existing).expect("read existing"),
            b"EXISTING"
        );
        assert_eq!(std::fs::read(&final_path).expect("read final"), b"NEW_DATA");
        assert!(!part.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_candidate_name_is_distinct_from_static_copy_name() {
        let a = fallback_candidate_name("sample", Some("bin"), 1);
        let b = fallback_candidate_name("sample", Some("bin"), 2);
        assert_ne!(a, "sample-copy.bin");
        assert_ne!(a, b);
        assert!(a.ends_with(".bin"));
    }

    #[test]
    fn cannot_stop_download_while_checking() {
        let mut dl = Download::with_url(DownloadId::new(10), "https://example.com/a.bin", None)
            .expect("valid url");
        dl.start().expect("start");
        dl.set_checking(true);
        assert_eq!(dl.status(), DownloadStatus::Checking);

        let err = dl.stop().expect_err("stop must fail while checking");
        assert_eq!(
            err,
            DomainError::InvalidTransition {
                from: DownloadStatus::Checking,
                to: DownloadStatus::Stopped,
            }
        );
        assert_eq!(dl.status(), DownloadStatus::Checking);

        dl.set_checking(false);
        assert_eq!(dl.status(), DownloadStatus::Downloading);
        dl.stop().expect("stop allowed once checking finishes");
        assert_eq!(dl.status(), DownloadStatus::Stopped);
    }

    #[test]
    fn download_update_name_sanitizes_and_rejects_empty_default_or_unchanged() {
        let mut dl = Download::new(DownloadId::new(42), "Initial", DownloadKind::Torrent)
            .expect("valid download");
        assert!(!dl.update_name("   "));
        assert_eq!(dl.name(), "Initial");
        assert!(!dl.update_name("download"));
        assert_eq!(dl.name(), "Initial");
        assert!(!dl.update_name("///"));
        assert_eq!(dl.name(), "Initial");
        assert!(dl.update_name("  My/Show: S01  "));
        let sanitized = dl.name().to_owned();
        assert_ne!(sanitized, "Initial");
        assert!(!dl.update_name(&sanitized));
    }
}
