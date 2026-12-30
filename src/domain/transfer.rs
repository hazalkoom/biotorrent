//! Adapter-neutral transfer progress, event, and HTTP resume-validator DTOs.
//!
//! Keeping these types in `domain` lets the application layer (`DownloadStore`, `AppService`),
//! persistence adapter, HTTP adapter, and UI shells share a single contract without breaking the
//! dependency boundary (`adapters -> application -> domain`).

use std::path::PathBuf;

use crate::domain::DownloadId;

/// Validators and expected total size persisted across pause/resume cycles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpResumeMeta {
    /// HTTP `ETag` header from the initial response, used for `If-Range` verification.
    pub etag: Option<String>,
    /// HTTP `Last-Modified` header fallback when `ETag` is absent.
    pub last_modified: Option<String>,
    /// Expected total payload size in bytes, if reported by the server.
    pub expected_total: Option<u64>,
}

/// Live transfer progress snapshot emitted from a background worker to the UI/application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    /// Local task identifier.
    pub id: DownloadId,
    /// Total payload bytes written to the `.part` file or verified on disk so far.
    pub bytes_done: u64,
    /// Expected total bytes if known.
    pub bytes_total: Option<u64>,
    /// Instantaneous transfer rate in bytes per second.
    pub speed_bytes_per_sec: u64,
    /// Actual network payload bytes received since the previous event (never pre-existing disk bytes).
    pub downloaded_delta: u64,
    /// True while verifying existing pieces on disk before transferring.
    pub is_checking: bool,
}

/// Events emitted by transfer workers over a bounded `mpsc` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    /// Throttled progress update during an active transfer.
    Progress(TransferProgress),
    /// Transfer finished, passed length verification, and moved to `final_path`.
    Completed {
        /// Local task identifier.
        id: DownloadId,
        /// Final non-colliding destination path.
        final_path: PathBuf,
        /// Opaque identity captured by the HTTP worker at promotion. Absent for torrents
        /// and files whose identity could not be established for later cleanup.
        http_file_identity: Option<String>,
        /// Total bytes written to the final file.
        bytes_total: u64,
        /// Final unreported network payload delta in bytes.
        downloaded_delta: u64,
    },
    /// Transfer was paused via cancellation signal; `.part` file is preserved for resume.
    Paused {
        /// Local task identifier.
        id: DownloadId,
        /// Bytes safely flushed to `.part`.
        bytes_done: u64,
        /// Validators to send on the next resume attempt.
        resume_meta: HttpResumeMeta,
        /// Final unreported network payload delta in bytes.
        downloaded_delta: u64,
    },
    /// Transfer failed due to invalid URL, HTTP error status, I/O error, or truncated body.
    Failed {
        /// Local task identifier.
        id: DownloadId,
        /// Sanitized user-visible error message.
        error: String,
        /// Unreported network payload in bytes, including data received before a failed write.
        downloaded_delta: u64,
    },
}
