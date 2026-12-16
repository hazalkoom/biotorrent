//! Pure domain model for download tasks.
//!
//! Everything in this module is synchronous, deterministic, and independent of any GUI, database,
//! or network crate. Putting state-transition rules here lets us test them directly in memory.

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
            Self::InvalidTransition { from, to } => {
                write!(f, "cannot transition download from {from} to {to}")
            }
        }
    }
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
    // Always store byte counts as unsigned integers (`u64`), never floats, to avoid rounding drift.
    bytes_done: u64,
    // `Option<u64>` distinguishes "unknown total size" (`None`) from "0 bytes" (`Some(0)`).
    bytes_total: Option<u64>,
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
            bytes_done: 0,
            bytes_total: None,
        })
    }

    /// Returns the task's unique local identifier.
    pub const fn id(&self) -> DownloadId {
        self.id
    }

    /// Returns the sanitized display name of the task.
    pub fn name(&self) -> &str {
        &self.name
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
            DownloadStatus::Queued | DownloadStatus::Paused | DownloadStatus::Stopped => {
                self.status = DownloadStatus::Downloading;
                Ok(())
            }
            from => Err(DomainError::InvalidTransition {
                from,
                to: DownloadStatus::Downloading,
            }),
        }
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
            DownloadStatus::Downloading | DownloadStatus::Queued => {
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
    /// [`DownloadStatus::Paused`].
    ///
    /// # Errors
    ///
    /// Returns [`DomainError::InvalidTransition`] if the task is already stopped, completed,
    /// or failed.
    pub fn stop(&mut self) -> Result<(), DomainError> {
        match self.status {
            DownloadStatus::Queued | DownloadStatus::Downloading | DownloadStatus::Paused => {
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
}
