//! Pure domain model for download tasks.
//!
//! Everything in this module is synchronous, deterministic, and independent of any GUI, database,
//! or network crate. Putting state-transition rules here lets us test them directly in memory.

mod download;
mod filename;
mod formatting;
pub mod media_title;
pub mod network;
pub mod quota;
pub mod schedule;
pub mod transfer;

pub use download::Download;
pub(crate) use filename::promote_part_file;
#[cfg(test)]
use filename::{copy_part_file, fallback_candidate_name};
pub use filename::{
    finalize_part_file_no_overwrite, resolve_non_colliding_path, sanitize_filename,
};
pub use formatting::{format_bytes, format_eta};
#[cfg(test)]
use std::path::Path;
pub use transfer::{HttpResumeMeta, TransferEvent, TransferProgress};

use std::fmt;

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

#[cfg(test)]
mod tests;
