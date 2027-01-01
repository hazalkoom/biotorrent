//! Row mapping, credential lookup, and enum string conversions for SQLite.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::adapters::secrets::{CredentialStore, FileSecretStore};
use crate::domain::network::redact_source_url;
use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, Priority};

// A lossy replacement character could point file cleanup at a different file.
pub(super) fn http_output_text(output: Option<&Path>) -> Result<Option<&str>, String> {
    output
        .map(|path| {
            path.to_str()
                .ok_or_else(|| String::from("Cannot store a non-UTF-8 HTTP output path"))
        })
        .transpose()
}

pub(super) fn load_downloads(
    conn: &Connection,
    credentials: &dyn CredentialStore,
) -> Result<Vec<Download>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, name, status, priority, source_url, bytes_done, bytes_total,
                    last_error, http_output, http_file_identity
             FROM downloads
             ORDER BY id ASC",
        )
        .map_err(|err| format!("failed to prepare download query: {err}"))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })
        .map_err(|err| format!("failed to load downloads: {err}"))?;

    let mut downloads = Vec::new();

    for row in rows {
        let (
            id_raw,
            kind_s,
            name,
            status_s,
            prio_s,
            source_url,
            done_i,
            total_i,
            last_err,
            output,
            identity,
        ) = row.map_err(|err| format!("failed to decode download row: {err}"))?;
        let id_u64 = id_raw.max(0) as u64;

        // Re-hydrate the raw source URL from the credential store when SQLite holds only its
        // redacted display form (issue #31).
        let source_url = source_url.map(|redacted| {
            credentials
                .get(&source_url_key(id_u64))
                .ok()
                .flatten()
                .unwrap_or(redacted)
        });

        let mut dl = Download::from_persisted(
            DownloadId::new(id_u64),
            name,
            str_to_kind(&kind_s)?,
            str_to_status(&status_s)?,
            str_to_priority(&prio_s)?,
            source_url,
            done_i.max(0) as u64,
            total_i.map(|v| v.max(0) as u64),
            last_err,
        );
        if let Some(path) = output {
            dl.set_http_output(path.into(), identity);
        }
        downloads.push(dl);
    }

    Ok(downloads)
}

pub(super) const TMDB_TOKEN_KEY: &str = "artwork.tmdb_token";

/// Credential-store key under which the raw source URL for a download is kept.
pub(super) fn source_url_key(id: u64) -> String {
    format!("download.{id}.source_url")
}

/// Moves the raw secret in `raw` into the credential store and returns the redacted display form
/// that is safe for SQLite.
///
/// `raw` values that carry no secret (local paths, already-redacted URLs) are returned unchanged
/// and leave the credential store untouched, so the migration scrub never deletes a stored secret.
pub(super) fn store_source_url(
    credentials: &dyn CredentialStore,
    id: u64,
    raw: &str,
) -> Result<String, String> {
    let redacted = redact_source_url(raw);
    if redacted != raw {
        credentials
            .set(&source_url_key(id), raw)
            .map_err(|err| format!("failed to store source URL secret for download {id}: {err}"))?;
    }
    Ok(redacted)
}

/// Both desktop and auxiliary processes use the credential file alongside the SQLite database.
pub(super) fn default_credentials(db_path: &Path) -> Box<dyn CredentialStore> {
    Box::new(FileSecretStore::new(db_path.with_file_name("secrets.json")))
}

pub(super) fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(super) const fn kind_to_str(kind: DownloadKind) -> &'static str {
    match kind {
        DownloadKind::Http => "Http",
        DownloadKind::Torrent => "Torrent",
    }
}

pub(super) fn str_to_kind(raw: &str) -> Result<DownloadKind, String> {
    match raw {
        "Http" => Ok(DownloadKind::Http),
        "Torrent" => Ok(DownloadKind::Torrent),
        other => Err(format!("unknown download kind in db: {other}")),
    }
}

pub(super) const fn status_to_str(status: DownloadStatus) -> &'static str {
    match status {
        DownloadStatus::Queued => "Queued",
        DownloadStatus::Checking => "Checking",
        DownloadStatus::Downloading => "Downloading",
        DownloadStatus::Paused => "Paused",
        DownloadStatus::Completed => "Completed",
        DownloadStatus::Stopped => "Stopped",
        DownloadStatus::Failed => "Failed",
    }
}

pub(super) fn str_to_status(raw: &str) -> Result<DownloadStatus, String> {
    match raw {
        "Queued" => Ok(DownloadStatus::Queued),
        "Checking" => Ok(DownloadStatus::Checking),
        "Downloading" => Ok(DownloadStatus::Downloading),
        "Paused" => Ok(DownloadStatus::Paused),
        "Completed" => Ok(DownloadStatus::Completed),
        "Stopped" => Ok(DownloadStatus::Stopped),
        "Failed" => Ok(DownloadStatus::Failed),
        other => Err(format!("unknown download status in db: {other}")),
    }
}

pub(super) const fn priority_to_str(priority: Priority) -> &'static str {
    match priority {
        Priority::Low => "Low",
        Priority::Normal => "Normal",
        Priority::High => "High",
    }
}

pub(super) fn str_to_priority(raw: &str) -> Result<Priority, String> {
    match raw {
        "Low" => Ok(Priority::Low),
        "Normal" => Ok(Priority::Normal),
        "High" => Ok(Priority::High),
        other => Err(format!("unknown priority in db: {other}")),
    }
}
