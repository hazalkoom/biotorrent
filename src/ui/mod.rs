//! Thin presentation layer.
//!
//! Functions and widgets here format or render immutable snapshots borrowed from the application
//! layer. The UI layer must never perform blocking disk, database, or network I/O.

pub mod bridge;
pub mod gui;
pub mod theme;

use std::fmt::Write;

use crate::domain::{Download, DownloadId};

/// Formats a concise human-readable summary of download tasks.
///
/// Borrows `&[Download]` (read-only slice) rather than taking ownership or cloning the list.
/// Displays `"unknown"` when `bytes_total()` is `None` rather than pretending the size is `0`.
pub fn render_summary(downloads: &[Download]) -> String {
    if downloads.is_empty() {
        return String::from("No downloads in queue.");
    }

    let mut out = String::from("Rustorrent downloads:\n");
    for dl in downloads {
        let total = match dl.bytes_total() {
            Some(bytes) => format!("{bytes} B"),
            None => String::from("unknown"),
        };
        // Writing into an in-memory `String` via `fmt::Write` cannot fail in practice,
        // and using `let _ = ...` avoids `unwrap()` in runtime code.
        let _ = writeln!(
            out,
            "  {} [{}] {} — {} ({} B / {})",
            dl.id(),
            dl.kind(),
            dl.status(),
            dl.name(),
            dl.bytes_done(),
            total
        );
    }
    out
}

/// Reveals the raw source URL/magnet for `id` in response to an explicit, audited user request.
///
/// Routine snapshots never carry the raw value (issue #31); the caller delivers the returned value
/// in exactly one snapshot. Returns `None` when the download does not exist or has no source URL.
/// The audit line records the download id but never the secret itself.
pub(crate) fn reveal_source_url(downloads: &[Download], id: DownloadId) -> Option<String> {
    eprintln!(
        "audit: source URL revealed for download {} on explicit user request",
        id.as_u64()
    );
    downloads
        .iter()
        .find(|download| download.id() == id)
        .and_then(|download| download.source_url().map(ToOwned::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{DownloadId, DownloadKind};

    #[test]
    fn render_summary_handles_empty_list() {
        assert_eq!(render_summary(&[]), "No downloads in queue.");
    }

    #[test]
    fn render_summary_formats_unknown_total_without_zero() {
        let dl = Download::new(DownloadId::new(1), "sample.iso", DownloadKind::Http)
            .expect("valid name");
        let rendered = render_summary(&[dl]);

        assert!(rendered.contains("#1 [HTTP] Queued — sample.iso (0 B / unknown)"));
    }
}
