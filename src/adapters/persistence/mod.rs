//! SQLite persistence adapter with versioned migrations and crash recovery.
//!
//! Express.js mental model:
//! - Think of [`SqliteStore`] as your `better-sqlite3` repository/DAO.
//! - On startup (`SqliteStore::open`), it enables WAL mode, applies any pending `.sql` migrations
//!   inside a `BEGIN IMMEDIATE` transaction (serializing concurrent processes), recovers any tasks
//!   left in `Checking` or `Downloading` as `Paused`, and loads all tasks into memory.
//! - [`SqliteStore::open_auxiliary`] skips recovery because the desktop may still own active workers.
//! - Download IDs come from the `download_id_sequence` table via an atomic
//!   `UPDATE ... RETURNING`, so multiple processes sharing one database never allocate duplicates.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::adapters::secrets::{CredentialStore, FileSecretStore};
use crate::application::{DownloadStore, UiPreferences};
use crate::domain::HttpResumeMeta;
use crate::domain::network::{
    ConnectionConfig, NetworkPolicy, redact_source_url, validate_proxy_url,
};
use crate::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker};
use crate::domain::schedule::{LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy};
use crate::domain::{
    Download, DownloadId, DownloadKind, DownloadStatus, Priority, TorrentFileEntry,
};

mod torrents;
pub(crate) use torrents::{PreparedTorrentFile, prepare_torrent_file};

const MIGRATION_0001: &str = include_str!("../../../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../../../migrations/0002_quota_usage.sql");
const MIGRATION_0003: &str = include_str!("../../../migrations/0003_schedules.sql");
const MIGRATION_0004: &str = include_str!("../../../migrations/0004_torrent_selection.sql");
const MIGRATION_0005: &str = include_str!("../../../migrations/0005_redact_secrets.sql");
const MIGRATION_0006: &str = include_str!("../../../migrations/0006_download_id_sequence.sql");
const MIGRATION_0007: &str = include_str!("../../../migrations/0007_http_output.sql");
const MIGRATION_0008: &str = include_str!("../../../migrations/0008_torrent_metadata.sql");

/// Ordered migration list; `version` is the row written to `schema_migrations`.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, MIGRATION_0001),
    (2, MIGRATION_0002),
    (3, MIGRATION_0003),
    (4, MIGRATION_0004),
    (5, MIGRATION_0005),
    (6, MIGRATION_0006),
    (7, MIGRATION_0007),
    (8, MIGRATION_0008),
];

enum OpenMode {
    DesktopStartup,
    Auxiliary,
}

/// SQLite-backed [`DownloadStore`] implementation.
pub struct SqliteStore {
    conn: Connection,
    downloads: Vec<Download>,
    // Promotion replaces the partial in memory before persist can compare it with SQLite.
    // Retain one original path per edited HTTP task until a successful write or removal.
    original_http_outputs: HashMap<DownloadId, Option<PathBuf>>,
    credentials: Box<dyn CredentialStore>,
    torrent_dir: PathBuf,
    removal_warning: Option<String>,
}

impl SqliteStore {
    /// Opens (or creates) the SQLite database at `path`, runs migrations, and performs crash
    /// recovery for interrupted transfers.
    ///
    /// # Errors
    ///
    /// Returns an error string if the database cannot be opened, a migration fails, or persisted
    /// rows contain invalid enum encodings.
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_credentials(path, default_credentials(path))
    }

    /// Opens or creates the database for a helper process that may run alongside the desktop.
    /// Runs migrations and loads the queue without pausing active transfers or logging recovery.
    ///
    /// # Errors
    ///
    /// Returns an error if database setup, credential migration or loading the queue fails.
    pub fn open_auxiliary(path: &Path) -> Result<Self, String> {
        Self::open_in_mode(path, default_credentials(path), OpenMode::Auxiliary)
    }

    /// Opens the database and recovers interrupted transfers as in [`Self::open`].
    /// Uses the supplied [`CredentialStore`] in place of the default [`FileSecretStore`].
    ///
    /// # Errors
    ///
    /// Same as [`SqliteStore::open`].
    pub fn open_with_credentials(
        path: &Path,
        credentials: Box<dyn CredentialStore>,
    ) -> Result<Self, String> {
        Self::open_in_mode(path, credentials, OpenMode::DesktopStartup)
    }

    fn open_in_mode(
        path: &Path,
        credentials: Box<dyn CredentialStore>,
        mode: OpenMode,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create db directory: {err}"))?;
        }

        let mut conn =
            Connection::open(path).map_err(|err| format!("failed to open sqlite db: {err}"))?;
        configure_connection(&conn)?;

        apply_migrations(&mut conn)?;
        scrub_plaintext_source_urls(&mut conn, credentials.as_ref())?;
        if matches!(mode, OpenMode::DesktopStartup) {
            recover_interrupted_downloads(&mut conn)?;
        }
        let downloads = load_downloads(&conn, credentials.as_ref())?;

        Ok(Self {
            conn,
            downloads,
            original_http_outputs: HashMap::new(),
            credentials,
            torrent_dir: path.with_file_name("torrents"),
            removal_warning: None,
        })
    }

    /// Reads a persisted key/value setting from the `settings` table.
    ///
    /// # Errors
    ///
    /// Returns an error string if the SQLite query fails.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|err| format!("failed to read setting '{key}': {err}"))
    }

    /// Upserts a key/value setting in the `settings` table.
    ///
    /// # Errors
    ///
    /// Returns an error string if the SQLite write fails or is ignored.
    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.set_settings(&[(key, value)])
    }

    fn set_settings(&mut self, pairs: &[(&str, &str)]) -> Result<(), String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start settings transaction: {err}"))?;
        for (key, value) in pairs {
            let saved = tx
                .execute(
                    "INSERT INTO settings (key, value) VALUES (?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, value],
                )
                .map_err(|err| format!("failed to save setting '{key}': {err}"))?;
            if saved != 1 {
                return Err(format!("failed to save setting '{key}': no row written"));
            }
        }
        tx.commit()
            .map_err(|err| format!("failed to commit settings transaction: {err}"))
    }

    /// Counts recorded events of a given `event_type` in `download_events`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the query fails.
    pub fn event_count(&self, event_type: &str) -> Result<u64, String> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM download_events WHERE event_type = ?1",
                params![event_type],
                |row| row.get(0),
            )
            .map_err(|err| format!("failed to count events: {err}"))?;
        Ok(count.max(0) as u64)
    }

    /// Inserts a [`ScheduleRule`] into the `schedules` table and returns its assigned ID.
    ///
    /// # Errors
    ///
    /// Returns an error string if the SQLite insert fails or inserts no row.
    pub fn save_schedule(&mut self, rule: &ScheduleRule) -> Result<u64, String> {
        let (action_str, dl_bps, ul_bps) = match rule.action {
            ScheduleAction::Allow => ("Allow", None, None),
            ScheduleAction::Pause => ("Pause", None, None),
            ScheduleAction::Limited {
                download_bps,
                upload_bps,
            } => (
                "Limited",
                download_bps.map(|v| v as i64),
                upload_bps.map(|v| v as i64),
            ),
        };
        let inserted = self
            .conn
            .execute(
                "INSERT INTO schedules (
                    name, enabled, weekdays_mask, start_minute, end_minute,
                    action, download_limit_bps, upload_limit_bps
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    rule.name,
                    i64::from(rule.enabled),
                    i64::from(rule.weekdays_mask),
                    i64::from(rule.start.minutes_since_midnight()),
                    i64::from(rule.end.minutes_since_midnight()),
                    action_str,
                    dl_bps,
                    ul_bps,
                ],
            )
            .map_err(|err| format!("failed to insert schedule: {err}"))?;
        // An ignored insert leaves last_insert_rowid pointing to an earlier row.
        if inserted != 1 {
            return Err(String::from("failed to insert schedule: no row inserted"));
        }
        Ok(self.conn.last_insert_rowid().max(0) as u64)
    }

    /// Loads all [`ScheduleRule`] rows ordered by `id ASC`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the query or row decoding fails.
    pub fn load_schedules(&self) -> Result<Vec<ScheduleRule>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, name, enabled, weekdays_mask, start_minute, end_minute,
                        action, download_limit_bps, upload_limit_bps
                 FROM schedules ORDER BY id ASC",
            )
            .map_err(|err| format!("failed to prepare schedule query: {err}"))?;

        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                    row.get::<_, Option<i64>>(8)?,
                ))
            })
            .map_err(|err| format!("failed to query schedules: {err}"))?;

        let mut out = Vec::new();
        for row in rows {
            let (id, name, enabled, mask, start_m, end_m, action_s, dl_bps, ul_bps) =
                row.map_err(|err| format!("failed to decode schedule row: {err}"))?;
            let start = LocalTime::from_minutes(start_m.clamp(0, 1439) as u16)
                .ok_or_else(|| String::from("invalid start_minute in schedules"))?;
            let end = LocalTime::from_minutes(end_m.clamp(0, 1439) as u16)
                .ok_or_else(|| String::from("invalid end_minute in schedules"))?;
            let action = match action_s.as_str() {
                "Allow" => ScheduleAction::Allow,
                "Pause" => ScheduleAction::Pause,
                "Limited" => ScheduleAction::Limited {
                    download_bps: dl_bps.map(|v| v.max(0) as u64),
                    upload_bps: ul_bps.map(|v| v.max(0) as u64),
                },
                other => return Err(format!("unknown schedule action in db: {other}")),
            };
            out.push(ScheduleRule {
                id: id.max(0) as u64,
                name,
                enabled: enabled != 0,
                weekdays_mask: (mask & 0x7f) as u8,
                start,
                end,
                action,
            });
        }
        Ok(out)
    }

    /// Deletes a schedule rule by `id`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the SQLite delete fails or deletes no row.
    pub fn delete_schedule(&mut self, id: u64) -> Result<(), String> {
        let deleted = self
            .conn
            .execute("DELETE FROM schedules WHERE id = ?1", params![id as i64])
            .map_err(|err| format!("failed to delete schedule {id}: {err}"))?;
        if deleted != 1 {
            return Err(format!("failed to delete schedule {id}: no row deleted"));
        }
        Ok(())
    }
}

// SQLite INTEGER is signed. Wrapping an oversized download count would restore it as zero.
fn download_integer(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| String::from("Download value exceeds SQLite INTEGER range."))
}

// A lossy replacement character could point file cleanup at a different file.
fn http_output_text(output: Option<&Path>) -> Result<Option<&str>, String> {
    output
        .map(|path| {
            path.to_str()
                .ok_or_else(|| String::from("Cannot store a non-UTF-8 HTTP output path"))
        })
        .transpose()
}

impl SqliteStore {
    fn insert_download(
        &mut self,
        download: Download,
        import: Option<(&[usize], &str)>,
    ) -> Result<(), String> {
        let now = now_epoch_ms();
        let id_u64 = download.id().as_u64();
        let id_i64 = download_integer(id_u64)?;
        let bytes_done_i64 = download_integer(download.bytes_done())?;
        let bytes_total_i64 = download.bytes_total().map(download_integer).transpose()?;

        // Persist only a redacted source URL and keep the raw secret (if any) in the owner-only
        // credential store so resume/restart keeps working without leaking the secret to SQLite.
        let stored_source = match download.source_url() {
            Some(value) => Some(store_source_url(self.credentials.as_ref(), id_u64, value)?),
            None => None,
        };

        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start save transaction: {err}"))?;
        tx.execute(
            "INSERT INTO downloads (
                id, kind, name, status, priority, source_url,
                bytes_done, bytes_total, last_error, created_at, updated_at,
                http_output, http_file_identity
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                id_i64,
                kind_to_str(download.kind()),
                download.name(),
                status_to_str(download.status()),
                priority_to_str(download.priority()),
                stored_source,
                bytes_done_i64,
                bytes_total_i64,
                download.last_error(),
                now,
                now,
                http_output_text(download.http_output())?,
                download.http_file_identity(),
            ],
        )
        .map_err(|err| format!("failed to insert download {id_u64}: {err}"))?;
        tx.execute(
            "INSERT INTO download_events (download_id, event_type, occurred_at, summary)
             VALUES (?1, 'added', ?2, ?3)",
            params![id_i64, now, format!("Added {}", download.name())],
        )
        .map_err(|err| format!("failed to log add event for download {id_u64}: {err}"))?;
        if let Some((indices, identity)) = import {
            let selected = serde_json::to_string(indices).map_err(|e| e.to_string())?;
            let inserted = tx
                .execute(
                    "INSERT INTO torrent_selections (download_id, selected_indices, metadata_identity)
                     VALUES (?1, ?2, ?3)",
                    params![id_i64, selected, identity],
                )
                .map_err(|e| format!("failed to save torrent import: {e}"))?;
            if inserted != 1 {
                return Err(String::from("Torrent selection was not saved."));
            }
        }
        tx.commit()
            .map_err(|err| format!("failed to commit download {id_u64}: {err}"))?;

        self.downloads.push(download);
        Ok(())
    }
}

impl DownloadStore for SqliteStore {
    fn next_id(&mut self) -> Result<DownloadId, String> {
        // A single `UPDATE ... RETURNING` is atomic: SQLite serializes the write across
        // connections and processes, so two open stores can never hand out the same ID.
        let next: i64 = self
            .conn
            .query_row(
                "UPDATE download_id_sequence SET next_value = next_value + 1
                 WHERE id = 1
                 RETURNING next_value",
                [],
                |row| row.get(0),
            )
            .map_err(|err| format!("failed to allocate download id: {err}"))?;
        Ok(DownloadId::new(next.max(1) as u64))
    }

    fn save(&mut self, download: Download) -> Result<(), String> {
        self.insert_download(download, None)
    }

    fn save_torrent_import(
        &mut self,
        download: Download,
        bytes: &[u8],
        indices: &[usize],
    ) -> Result<(), String> {
        self.insert_torrent(download, bytes, indices)
    }

    fn torrent_import_destination(&self, id: DownloadId) -> Option<PathBuf> {
        Some(self.torrent_dir.join(format!("{}.torrent", id.as_u64())))
    }

    fn save_prepared_torrent_import(
        &mut self,
        download: Download,
        indices: &[usize],
        identity: Option<&str>,
    ) -> Result<(), String> {
        let stamp = identity.ok_or("Missing torrent metadata ownership.")?;
        let path = torrents::owned_path(&self.torrent_dir, download.id(), stamp)?;
        if indices.is_empty()
            || path.as_deref().and_then(Path::to_str) != download.source_url()
            || path.is_none()
        {
            return Err("Managed torrent metadata is missing or changed.".into());
        }
        self.insert_download(download, Some((indices, stamp)))
    }

    fn validate_torrent_source(&self, id: DownloadId, path: &Path) -> Result<(), String> {
        if let Some(stamp) = torrents::metadata_identity(&self.conn, id)?
            && torrents::owned_path(&self.torrent_dir, id, &stamp)?.as_deref() != Some(path)
        {
            return Err(String::from(
                "Managed torrent metadata is missing or changed. Reimport the original .torrent file.",
            ));
        }
        Ok(())
    }

    fn save_magnet_metadata(
        &mut self,
        download: &Download,
        files: &[TorrentFileEntry],
    ) -> Result<(), String> {
        torrents::save_magnet(&mut self.conn, download, files)
    }

    fn load_magnet_files(&self, id: DownloadId) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        torrents::magnet_files(&self.conn, id)
    }

    fn list(&self) -> &[Download] {
        &self.downloads
    }

    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        let dl = self.downloads.iter_mut().find(|d| d.id() == id)?;
        if dl.kind() == DownloadKind::Http && dl.status() != DownloadStatus::Completed {
            self.original_http_outputs
                .entry(id)
                .or_insert_with(|| dl.http_output().map(Path::to_owned));
        }
        Some(dl)
    }

    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
        self.removal_warning = None;
        let Some(idx) = self.downloads.iter().position(|d| d.id() == id) else {
            return Ok(None);
        };
        let dl = &self.downloads[idx];
        let name = dl.name();
        let now = now_epoch_ms();
        let id_u64 = id.as_u64();
        let id_i64 = download_integer(id_u64)?;

        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start remove transaction: {err}"))?;
        let metadata_identity = if dl.kind() == DownloadKind::Torrent {
            torrents::metadata_identity(&tx, id)?
        } else {
            None
        };
        let deleted = tx
            .execute(
                "DELETE FROM downloads WHERE id = ?1
                   AND (kind != 'Http' OR (http_output IS ?2 AND http_file_identity IS ?3))",
                params![
                    id_i64,
                    http_output_text(dl.http_output())?,
                    dl.http_file_identity()
                ],
            )
            .map_err(|err| format!("failed to delete download {id_u64}: {err}"))?;
        if deleted != 1 {
            return Err(format!(
                "failed to delete download {id_u64}: no row deleted"
            ));
        }
        tx.execute(
            "INSERT INTO download_events (download_id, event_type, occurred_at, summary)
             VALUES (?1, 'removed', ?2, ?3)",
            params![id_i64, now, format!("Removed {name}")],
        )
        .map_err(|err| format!("failed to log remove event for download {id_u64}: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit removal of download {id_u64}: {err}"))?;

        let removed = self.downloads.remove(idx);
        self.original_http_outputs.remove(&id);
        // The row is gone. Run both cleanups independently and let the caller
        // discard its task state even when one or both cleanups fail.
        let cache_error = metadata_identity
            .and_then(|identity| torrents::remove_owned(&self.torrent_dir, id, &identity).err());
        let credential_error = self
            .credentials
            .remove(&source_url_key(id_u64))
            .err()
            .map(|err| format!("Cannot remove credentials: {err}"));
        let errors = [cache_error, credential_error]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            self.removal_warning = Some(format!(
                "Download {id_u64} removed. Cleanup incomplete. {}",
                errors.join(". ")
            ));
        }
        Ok(Some(removed))
    }

    fn take_removal_warning(&mut self) -> Option<String> {
        self.removal_warning.take()
    }

    fn persist(&mut self, id: DownloadId) -> Result<(), String> {
        let Some(dl) = self.downloads.iter().find(|d| d.id() == id) else {
            return Ok(());
        };
        let now = now_epoch_ms();
        // The desktop preloads validators before starting. Only a new pause acknowledgement
        // can describe the partial after this worker has had a chance to replace its contents.
        let clear_validators = dl.kind() == DownloadKind::Http
            && dl.status() == DownloadStatus::Downloading
            && dl.http_output().is_some();
        // A checkpoint without a preceding edit must still match its cached path. IS
        // compares NULLs safely for a first start and for legacy unowned records.
        let original_output = self
            .original_http_outputs
            .get(&id)
            .map_or(dl.http_output(), Option::as_deref);
        let updated = self
            .conn
            .execute(
                "UPDATE downloads
                 SET status = ?1, priority = ?2, bytes_done = ?3, bytes_total = ?4,
                     last_error = ?5, updated_at = ?6, http_output = ?7, http_file_identity = ?8,
                     etag = CASE WHEN ?9 THEN NULL ELSE etag END,
                     last_modified = CASE WHEN ?9 THEN NULL ELSE last_modified END
                 WHERE id = ?10
                   AND (kind != 'Http'
                        OR (status != 'Completed' AND http_output IS ?11 AND http_file_identity IS NULL)
                        OR (status = 'Completed' AND ?1 = 'Completed'
                            AND http_output IS ?7 AND http_file_identity IS ?8))",
                params![
                    status_to_str(dl.status()),
                    priority_to_str(dl.priority()),
                    download_integer(dl.bytes_done())?,
                    dl.bytes_total().map(download_integer).transpose()?,
                    dl.last_error(),
                    now,
                    http_output_text(dl.http_output())?,
                    dl.http_file_identity(),
                    i64::from(clear_validators),
                    download_integer(dl.id().as_u64())?,
                    http_output_text(original_output)?,
                ],
            )
            .map_err(|err| format!("failed to persist download {}: {err}", id.as_u64()))?;
        if updated != 1 {
            return Err(format!(
                "failed to persist download {}: no row updated",
                id.as_u64()
            ));
        }
        self.original_http_outputs.remove(&id);
        Ok(())
    }

    fn save_resume_meta(&mut self, id: DownloadId, meta: &HttpResumeMeta) -> Result<(), String> {
        let dl = self
            .downloads
            .iter()
            .find(|dl| dl.id() == id && dl.kind() == DownloadKind::Http)
            .ok_or_else(|| format!("cannot save resume metadata: unknown HTTP download {id}"))?;
        // A pause may still deliver validators after its progress checkpoint failed.
        // Recheck ownership in this write, including the NULL path of queued tasks.
        let now = now_epoch_ms();
        let updated = self
            .conn
            .execute(
                "UPDATE downloads
                 SET etag = ?1, last_modified = ?2, bytes_total = COALESCE(?3, bytes_total),
                     updated_at = ?4
                 WHERE id = ?5 AND kind = 'Http' AND status != 'Completed'
                   AND http_output IS ?6 AND http_file_identity IS NULL",
                params![
                    meta.etag.as_deref(),
                    meta.last_modified.as_deref(),
                    meta.expected_total.map(|b| b as i64),
                    now,
                    id.as_u64() as i64,
                    http_output_text(dl.http_output())?,
                ],
            )
            .map_err(|err| {
                format!(
                    "failed to save resume metadata for download {}: {err}",
                    id.as_u64()
                )
            })?;
        if updated != 1 {
            return Err(format!(
                "failed to save resume metadata for download {}: no row updated",
                id.as_u64()
            ));
        }
        // A later checkpoint writes bytes_total from this cached download.
        if let Some(download) = self.get_mut(id) {
            download.record_http_total(meta.expected_total);
        }
        Ok(())
    }

    fn load_resume_meta(&self, id: DownloadId) -> Result<Option<HttpResumeMeta>, String> {
        self.conn
            .query_row(
                "SELECT etag, last_modified, bytes_total FROM downloads WHERE id = ?1",
                params![id.as_u64() as i64],
                |row| {
                    let etag: Option<String> = row.get(0)?;
                    let last_modified: Option<String> = row.get(1)?;
                    let expected_total: Option<i64> = row.get(2)?;
                    Ok(HttpResumeMeta {
                        etag,
                        last_modified,
                        expected_total: expected_total.map(|v| v.max(0) as u64),
                    })
                },
            )
            .optional()
            .map_err(|err| {
                format!(
                    "failed to load resume metadata for download {}: {err}",
                    id.as_u64()
                )
            })
    }

    fn save_torrent_selection(&mut self, id: DownloadId, indices: &[usize]) -> Result<(), String> {
        let encoded = serde_json::to_string(indices)
            .map_err(|err| format!("failed to encode torrent selection: {err}"))?;
        self.conn
            .execute(
                "INSERT INTO torrent_selections (download_id, selected_indices) VALUES (?1, ?2)
                 ON CONFLICT(download_id) DO UPDATE SET selected_indices = excluded.selected_indices",
                params![download_integer(id.as_u64())?, encoded],
            )
            .map_err(|err| {
                format!(
                    "failed to save torrent selection for download {}: {err}",
                    id.as_u64()
                )
            })?;
        Ok(())
    }

    fn load_torrent_selection(&self, id: DownloadId) -> Result<Option<Vec<usize>>, String> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT selected_indices FROM torrent_selections WHERE download_id = ?1",
                params![download_integer(id.as_u64())?],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| {
                format!(
                    "failed to load torrent selection for download {}: {err}",
                    id.as_u64()
                )
            })?;
        match raw {
            Some(json) => serde_json::from_str::<Vec<usize>>(&json)
                .map(Some)
                .map_err(|err| {
                    format!(
                        "corrupt torrent selection JSON for download {}: {err}",
                        id.as_u64()
                    )
                }),
            None => Ok(None),
        }
    }

    fn save_quota(&mut self, tracker: &QuotaTracker) -> Result<(), String> {
        let now = now_epoch_ms();
        let saved = self
            .conn
            .execute(
                "INSERT INTO quota_usage (
                    id, http_down_bytes, http_up_bytes, torrent_down_bytes, torrent_up_bytes, updated_at
                 ) VALUES (1, ?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(id) DO UPDATE SET
                    http_down_bytes = excluded.http_down_bytes,
                    http_up_bytes = excluded.http_up_bytes,
                    torrent_down_bytes = excluded.torrent_down_bytes,
                    torrent_up_bytes = excluded.torrent_up_bytes,
                    updated_at = excluded.updated_at",
                params![
                    tracker.http_down_bytes as i64,
                    tracker.http_up_bytes as i64,
                    tracker.torrent_down_bytes as i64,
                    tracker.torrent_up_bytes as i64,
                    now,
                ],
            )
            .map_err(|err| format!("failed to save quota usage: {err}"))?;
        if saved != 1 {
            return Err(String::from("failed to save quota usage: no row written"));
        }
        Ok(())
    }

    fn load_quota(&self) -> Result<QuotaTracker, String> {
        self.conn
            .query_row(
                "SELECT http_down_bytes, http_up_bytes, torrent_down_bytes, torrent_up_bytes
                 FROM quota_usage WHERE id = 1",
                [],
                |row| {
                    Ok(QuotaTracker {
                        http_down_bytes: row.get::<_, i64>(0)?.max(0) as u64,
                        http_up_bytes: row.get::<_, i64>(1)?.max(0) as u64,
                        torrent_down_bytes: row.get::<_, i64>(2)?.max(0) as u64,
                        torrent_up_bytes: row.get::<_, i64>(3)?.max(0) as u64,
                    })
                },
            )
            .optional()
            .map(|opt| opt.unwrap_or_default())
            .map_err(|err| format!("failed to load quota usage: {err}"))
    }

    fn save_network_policy(&mut self, policy: &NetworkPolicy) -> Result<(), String> {
        let ks = if policy.kill_switch_enabled { "1" } else { "0" };
        let iface = policy.required_interface.as_deref().unwrap_or("");
        let proxy = policy.proxy_url.as_deref().unwrap_or("");
        let dht = if policy.disable_dht_on_proxy {
            "1"
        } else {
            "0"
        };
        self.set_settings(&[
            ("net.kill_switch_enabled", ks),
            ("net.required_interface", iface),
            ("net.proxy_url", proxy),
            ("net.disable_dht_on_proxy", dht),
        ])
    }

    fn load_network_policy(&self) -> Result<NetworkPolicy, String> {
        let kill_switch_enabled = self
            .get_setting("net.kill_switch_enabled")?
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let required_interface = self
            .get_setting("net.required_interface")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let proxy_url = self
            .get_setting("net.proxy_url")?
            .and_then(|raw| validate_proxy_url(&raw).ok());
        let disable_dht_on_proxy = self
            .get_setting("net.disable_dht_on_proxy")?
            .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
        Ok(NetworkPolicy {
            kill_switch_enabled,
            required_interface,
            proxy_url,
            disable_dht_on_proxy,
        })
    }

    fn save_tmdb_token(&mut self, token: Option<&str>) -> Result<(), String> {
        match token.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => self.credentials.set(TMDB_TOKEN_KEY, value),
            None => self.credentials.remove(TMDB_TOKEN_KEY),
        }
    }

    fn load_tmdb_token(&self) -> Result<Option<String>, String> {
        Ok(self
            .credentials
            .get(TMDB_TOKEN_KEY)?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()))
    }

    fn save_connection_config(&mut self, config: &ConnectionConfig) -> Result<(), String> {
        let cfg = config.normalized();
        let http_conns = cfg.http_connections.to_string();
        let listen_port = cfg.listen_port.to_string();
        let peer_limit = cfg.peer_limit.to_string();
        let upnp = if cfg.enable_upnp { "1" } else { "0" };
        let utp = if cfg.enable_utp { "1" } else { "0" };
        let seeding = if cfg.allow_upload_and_seeding {
            "1"
        } else {
            "0"
        };
        self.set_settings(&[
            ("conn.http_connections", &http_conns),
            ("conn.listen_port", &listen_port),
            ("conn.enable_upnp", upnp),
            ("conn.enable_utp", utp),
            ("conn.peer_limit", &peer_limit),
            ("conn.allow_upload_and_seeding", seeding),
        ])
    }

    fn load_connection_config(&self) -> Result<ConnectionConfig, String> {
        let def = ConnectionConfig::default();
        let http_connections = self
            .get_setting("conn.http_connections")?
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(def.http_connections);
        let listen_port = self
            .get_setting("conn.listen_port")?
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(def.listen_port);
        let enable_upnp = self
            .get_setting("conn.enable_upnp")?
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        let enable_utp = self
            .get_setting("conn.enable_utp")?
            .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
        let peer_limit = self
            .get_setting("conn.peer_limit")?
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(def.peer_limit);
        let allow_upload_and_seeding = self
            .get_setting("conn.allow_upload_and_seeding")?
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
        Ok(ConnectionConfig {
            http_connections,
            listen_port,
            enable_upnp,
            enable_utp,
            peer_limit,
            allow_upload_and_seeding,
        }
        .normalized())
    }

    fn save_quota_policy(&mut self, policy: &QuotaPolicy) -> Result<(), String> {
        let monthly = policy
            .monthly_limit_bytes
            .filter(|&v| v > 0)
            .map(|v| v.to_string())
            .unwrap_or_default();
        let warning = policy.warning_percent.clamp(1, 100).to_string();
        let auto_pause = if policy.auto_pause_on_limit { "1" } else { "0" };
        self.set_settings(&[
            ("quota.monthly_limit_bytes", &monthly),
            ("quota.warning_percent", &warning),
            ("quota.auto_pause_on_limit", auto_pause),
        ])
    }

    fn load_quota_policy(&self) -> Result<QuotaPolicy, String> {
        let def = QuotaPolicy::default();
        let monthly_limit_bytes = self
            .get_setting("quota.monthly_limit_bytes")?
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0);
        let warning_percent = self
            .get_setting("quota.warning_percent")?
            .and_then(|v| v.parse::<u8>().ok())
            .map_or(def.warning_percent, |v| v.clamp(1, 100));
        let auto_pause_on_limit = self
            .get_setting("quota.auto_pause_on_limit")?
            .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
        Ok(QuotaPolicy {
            monthly_limit_bytes,
            warning_percent,
            auto_pause_on_limit,
        })
    }

    fn save_queue_policy(&mut self, policy: QueuePolicy) -> Result<(), String> {
        let max_c = policy.max_concurrent().clamp(1, 16).to_string();
        self.set_settings(&[("queue.max_concurrent", &max_c)])
    }

    fn load_queue_policy(&self) -> Result<QueuePolicy, String> {
        let max_concurrent = self
            .get_setting("queue.max_concurrent")?
            .and_then(|v| v.parse::<usize>().ok())
            .map_or_else(
                || QueuePolicy::default().max_concurrent(),
                |v| v.clamp(1, 16),
            );
        Ok(QueuePolicy::new(max_concurrent))
    }

    fn save_seeding_policy(&mut self, policy: SeedingPolicy) -> Result<(), String> {
        let raw = match policy {
            SeedingPolicy::StopOnCompletion => "stop_on_completion",
            SeedingPolicy::SeedUntilStopped => "seed_until_stopped",
        };
        self.set_settings(&[("seeding.policy", raw)])
    }

    fn load_seeding_policy(&self) -> Result<SeedingPolicy, String> {
        Ok(match self.get_setting("seeding.policy")?.as_deref() {
            Some("stop_on_completion") => SeedingPolicy::StopOnCompletion,
            Some("seed_until_stopped") => SeedingPolicy::SeedUntilStopped,
            _ => SeedingPolicy::default(),
        })
    }

    fn save_ui_preferences(&mut self, prefs: &UiPreferences) -> Result<(), String> {
        let theme = if prefs.theme.eq_ignore_ascii_case("light") {
            "light"
        } else {
            "dark"
        };
        let save_dir = prefs.save_dir.as_deref().unwrap_or("");
        let auto_art = if prefs.auto_fetch_artwork { "1" } else { "0" };
        let dl_limit = prefs
            .download_limit_bps
            .filter(|&v| v > 0)
            .map(|v| v.to_string())
            .unwrap_or_default();
        let ul_limit = prefs
            .upload_limit_bps
            .filter(|&v| v > 0)
            .map(|v| v.to_string())
            .unwrap_or_default();
        self.set_settings(&[
            ("ui.theme", theme),
            ("ui.save_dir", save_dir),
            ("ui.auto_fetch_artwork", auto_art),
            ("ui.download_limit_bps", &dl_limit),
            ("ui.upload_limit_bps", &ul_limit),
        ])
    }

    fn load_ui_preferences(&self) -> Result<UiPreferences, String> {
        let theme = match self.get_setting("ui.theme")?.as_deref() {
            Some(v) if v.eq_ignore_ascii_case("light") => String::from("light"),
            _ => String::from("dark"),
        };
        let save_dir = self
            .get_setting("ui.save_dir")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let auto_fetch_artwork = self
            .get_setting("ui.auto_fetch_artwork")?
            .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
        let download_limit_bps = self
            .get_setting("ui.download_limit_bps")?
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0);
        let upload_limit_bps = self
            .get_setting("ui.upload_limit_bps")?
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0);
        Ok(UiPreferences {
            theme,
            save_dir,
            auto_fetch_artwork,
            download_limit_bps,
            upload_limit_bps,
        })
    }

    fn save_schedule(&mut self, rule: &ScheduleRule) -> Result<u64, String> {
        SqliteStore::save_schedule(self, rule)
    }

    fn update_schedule_enabled(&mut self, id: u64, enabled: bool) -> Result<(), String> {
        let updated = self
            .conn
            .execute(
                "UPDATE schedules SET enabled = ?1 WHERE id = ?2",
                params![i64::from(enabled), id as i64],
            )
            .map_err(|err| format!("failed to update schedule {id}: {err}"))?;
        if updated != 1 {
            return Err(format!("failed to update schedule {id}: no row updated"));
        }
        Ok(())
    }

    fn load_schedules(&self) -> Result<Vec<ScheduleRule>, String> {
        SqliteStore::load_schedules(self)
    }

    fn delete_schedule(&mut self, id: u64) -> Result<(), String> {
        SqliteStore::delete_schedule(self, id)
    }
}

/// Enables connection settings and retries WAL setup if simultaneous first opens contend.
fn configure_connection(conn: &Connection) -> Result<(), String> {
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|err| format!("failed to set sqlite busy timeout: {err}"))?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(|err| format!("failed to enable sqlite foreign keys: {err}"))?;

    // SQLite may return SQLITE_BUSY immediately while changing journal mode on a brand-new file,
    // even with a busy handler installed. Retrying only that operation keeps concurrent startup
    // bounded while allowing the process holding the lock to finish.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(err) if is_database_locked(&err) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(format!("failed to enable sqlite WAL mode: {err}")),
        }
    }
}

fn is_database_locked(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn apply_migrations(conn: &mut Connection) -> Result<(), String> {
    // `BEGIN IMMEDIATE` acquires the write lock before we inspect `schema_migrations`. Concurrent
    // processes opening the same database therefore wait (bounded by `busy_timeout`) instead of
    // both seeing a pending migration and racing to apply it. Each version is checked again inside
    // the lock, so the first process applies all pending migrations and the rest become no-ops.
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| format!("failed to start migration transaction: {error}"))?;
    transaction
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at INTEGER NOT NULL
            );",
        )
        .map_err(|error| format!("failed to ensure schema_migrations: {error}"))?;

    for (version, sql) in MIGRATIONS {
        let applied: bool = transaction
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = ?1)",
                params![version],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to check migration {version:04}: {error}"))?;
        if applied {
            continue;
        }
        transaction
            .execute_batch(sql)
            .map_err(|error| format!("failed to apply migration {version:04}: {error}"))?;
        transaction
            .execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                params![version, now_epoch_ms()],
            )
            .map_err(|error| format!("failed to record migration {version:04}: {error}"))?;
    }

    transaction
        .commit()
        .map_err(|error| format!("failed to commit migrations: {error}"))
}

/// Only desktop startup can assume tasks left in `Downloading` or `Checking` were interrupted.
/// Pause them so the worker can validate files and resume metadata before transferring again.
fn recover_interrupted_downloads(conn: &mut Connection) -> Result<(), String> {
    let tx = conn
        .transaction()
        .map_err(|err| format!("failed to start recovery tx: {err}"))?;

    let interrupted_ids: Vec<i64> = {
        let mut stmt = tx
            .prepare("SELECT id FROM downloads WHERE status IN ('Downloading', 'Checking')")
            .map_err(|err| format!("failed to query interrupted downloads: {err}"))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, i64>(0))
            .map_err(|err| format!("failed to map interrupted downloads: {err}"))?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(row.map_err(|err| format!("row error during recovery: {err}"))?);
        }
        ids
    };

    if !interrupted_ids.is_empty() {
        let now = now_epoch_ms();
        tx.execute(
            "UPDATE downloads SET status = 'Paused', updated_at = ?1 WHERE status IN ('Downloading', 'Checking')",
            params![now],
        )
        .map_err(|err| format!("failed to recover interrupted downloads: {err}"))?;

        for id in interrupted_ids {
            tx.execute(
                "INSERT INTO download_events (download_id, event_type, occurred_at, summary)
                 VALUES (?1, 'recovered', ?2, 'Recovered interrupted download as Paused')",
                params![id, now],
            )
            .map_err(|err| format!("failed to log recovery event: {err}"))?;
        }
    }

    tx.commit()
        .map_err(|err| format!("failed to commit recovery tx: {err}"))?;
    Ok(())
}

fn load_downloads(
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

const TMDB_TOKEN_KEY: &str = "artwork.tmdb_token";

/// Credential-store key under which the raw source URL for a download is kept.
fn source_url_key(id: u64) -> String {
    format!("download.{id}.source_url")
}

/// Moves the raw secret in `raw` into the credential store and returns the redacted display form
/// that is safe for SQLite.
///
/// `raw` values that carry no secret (local paths, already-redacted URLs) are returned unchanged
/// and leave the credential store untouched, so the migration scrub never deletes a stored secret.
fn store_source_url(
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
fn default_credentials(db_path: &Path) -> Box<dyn CredentialStore> {
    Box::new(FileSecretStore::new(db_path.with_file_name("secrets.json")))
}

/// Idempotently moves secret-bearing `downloads.source_url` values into the credential store and
/// leaves only their redacted display form in SQLite (issue #31).
///
/// Runs on every open; because the redacted form re-redacts to itself, subsequent runs are no-ops.
fn scrub_plaintext_source_urls(
    conn: &mut Connection,
    credentials: &dyn CredentialStore,
) -> Result<(), String> {
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn
            .prepare("SELECT id, source_url FROM downloads WHERE source_url IS NOT NULL")
            .map_err(|err| format!("failed to prepare source_url scrub: {err}"))?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|err| format!("failed to query source_url rows: {err}"))?;
        let mut collected = Vec::new();
        for row in mapped {
            collected.push(row.map_err(|err| format!("failed to decode source_url row: {err}"))?);
        }
        collected
    };

    for (id, raw) in rows {
        let redacted = store_source_url(credentials, id.max(0) as u64, &raw)?;
        if redacted == raw {
            continue;
        }
        conn.execute(
            "UPDATE downloads SET source_url = ?1 WHERE id = ?2",
            params![redacted, id],
        )
        .map_err(|err| format!("failed to redact stored source_url: {err}"))?;
    }
    Ok(())
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

const fn kind_to_str(kind: DownloadKind) -> &'static str {
    match kind {
        DownloadKind::Http => "Http",
        DownloadKind::Torrent => "Torrent",
    }
}

fn str_to_kind(raw: &str) -> Result<DownloadKind, String> {
    match raw {
        "Http" => Ok(DownloadKind::Http),
        "Torrent" => Ok(DownloadKind::Torrent),
        other => Err(format!("unknown download kind in db: {other}")),
    }
}

const fn status_to_str(status: DownloadStatus) -> &'static str {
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

fn str_to_status(raw: &str) -> Result<DownloadStatus, String> {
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

const fn priority_to_str(priority: Priority) -> &'static str {
    match priority {
        Priority::Low => "Low",
        Priority::Normal => "Normal",
        Priority::High => "High",
    }
}

fn str_to_priority(raw: &str) -> Result<Priority, String> {
    match raw {
        "Low" => Ok(Priority::Low),
        "Normal" => Ok(Priority::Normal),
        "High" => Ok(Priority::High),
        other => Err(format!("unknown priority in db: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::{AppError, AppService, DownloadStore, RemoveMode};
    use crate::domain::TransferEvent;

    fn temp_db(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("rustorrent_scrub_{label}_{nanos}"))
            .join("rustorrent.db")
    }

    fn legacy_db(db: &Path, migrations: usize) -> Connection {
        let dir = db.parent().expect("directory");
        std::fs::create_dir_all(dir).expect("create directory");
        let raw = Connection::open(db).expect("create");
        for (version, sql) in &MIGRATIONS[..migrations] {
            raw.execute_batch(sql).expect("apply prior migration");
            raw.execute(
                "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, 0)",
                params![version],
            )
            .expect("record migration");
        }
        raw
    }

    #[test]
    fn torrent_import_migration_preserves_legacy_selection_without_claiming_ownership() {
        let db = temp_db("torrent-migration");
        let dir = db.parent().expect("directory");
        let raw = legacy_db(&db, 7);
        raw.execute_batch(
            "INSERT INTO downloads (id, kind, name, status, priority, source_url, bytes_done, created_at, updated_at)
             VALUES (1, 'Torrent', 'Legacy', 'Paused', 'Normal', 'legacy.torrent', 0, 0, 0);
             INSERT INTO torrent_selections VALUES (1, '[1,3]');
             UPDATE download_id_sequence SET next_value = 1;",
        )
        .expect("legacy torrent");
        drop(raw);

        let store = SqliteStore::open(&db).expect("migrate");
        let id = store.list()[0].id();
        assert_eq!(store.list()[0].source_url(), Some("legacy.torrent"));
        assert_eq!(store.load_torrent_selection(id).unwrap(), Some(vec![1, 3]));
        assert_eq!(torrents::metadata_identity(&store.conn, id).unwrap(), None);
        assert_eq!(store.load_magnet_files(id).unwrap(), None);
        drop(store);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn magnet_metadata_rejects_unrepresentable_totals_and_ids() {
        let db = temp_db("magnet-size");
        let mut store = SqliteStore::open(&db).expect("open");
        let id = store.next_id().unwrap();
        let uri = "magnet:?xt=urn:btih:0000000000000000000000000000000000000000&dn=Placeholder";
        let mut task = Download::with_magnet(id, uri).unwrap();
        store.save(task.clone()).unwrap();
        task.record_magnet_metadata("Resolved", u64::MAX);
        let files = [TorrentFileEntry {
            index: 0,
            relative_path: String::from("one"),
            length_bytes: u64::MAX,
            selected: true,
        }];
        assert!(store.save_magnet_metadata(&task, &files).is_err());
        assert!(store.load_magnet_files(DownloadId::new(u64::MAX)).is_err());
        drop(store);
        let store = SqliteStore::open(&db).unwrap();
        assert_eq!(store.list()[0].name(), "Placeholder");
        assert_eq!(store.load_magnet_files(id).unwrap(), None);
        drop(store);
        std::fs::remove_dir_all(db.parent().unwrap()).expect("cleanup");
    }

    #[test]
    fn http_output_migration_keeps_legacy_completed_rows_unowned() {
        let db = temp_db("http-migration");
        let dir = db.parent().expect("directory");
        let raw = legacy_db(&db, 6);
        raw.execute_batch(
            "INSERT INTO downloads (id, kind, name, status, priority, bytes_done, created_at, updated_at)
             VALUES (1, 'Http', 'shared.bin', 'Completed', 'Normal', 4, 0, 0);
             UPDATE download_id_sequence SET next_value = 1;",
        )
        .expect("legacy row");
        drop(raw);

        let mut store = SqliteStore::open(&db).expect("migrate");
        let task = &store.list()[0];
        assert_eq!(task.status(), DownloadStatus::Completed);
        assert_eq!(task.http_output(), None);
        assert_eq!(task.http_file_identity(), None);
        store.persist(task.id()).expect("unchanged legacy output");
        drop(store);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_completed_snapshot_must_match_both_path_and_identity() {
        let db = temp_db("http-completed");
        let dir = db.parent().expect("directory");
        let mut store = SqliteStore::open(&db).expect("create");
        let id = store.next_id().expect("id");
        let mut download =
            Download::with_url(id, "https://example.com/shared.bin", None).expect("url");
        let path = dir.join("shared.bin");
        download.mark_completed(4);
        download.set_http_output(path.clone(), Some(String::from("first")));
        store.save(download).expect("add");
        drop(store);

        let raw = Connection::open(&db).expect("second connection");
        let mut stale = SqliteStore::open(&db).expect("load completed");
        assert_eq!(stale.list()[0].http_output(), Some(path.as_path()));
        assert_eq!(stale.list()[0].http_file_identity(), Some("first"));
        stale.persist(id).expect("same completed output");
        raw.execute("UPDATE downloads SET http_file_identity = 'second'", [])
            .expect("same path, different identity");
        assert!(stale.persist(id).is_err());
        assert!(stale.remove(id).is_err());

        let moved = dir.join("moved.bin");
        raw.execute(
            "UPDATE downloads SET http_output = ?1, http_file_identity = 'first'",
            [moved.to_str().expect("utf8")],
        )
        .expect("different path, same identity");
        assert!(stale.persist(id).is_err());
        drop(raw);
        drop(stale);

        let current = SqliteStore::open(&db).expect("reopen");
        assert_eq!(current.list()[0].http_output(), Some(moved.as_path()));
        assert_eq!(current.list()[0].http_file_identity(), Some("first"));
        drop(current);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_resume_consumes_the_acknowledged_pause_validators() {
        let db = temp_db("http-validators");
        let dir = db.parent().expect("directory");
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        app.start_download_in_dir(id, dir).expect("start");
        app.pause_download(id).expect("pause");
        let meta = HttpResumeMeta {
            etag: Some(String::from("old")),
            last_modified: Some(String::from("Wed, 21 Oct 2026 07:28:00 GMT")),
            expected_total: None,
        };
        app.save_resume_meta(id, &meta);
        app.set_priority(id, Priority::High).expect("priority");
        assert_eq!(app.load_resume_meta(id).expect("paused"), Some(meta));
        app.start_download_in_dir(id, dir).expect("resume");
        assert_eq!(
            app.load_resume_meta(id).expect("running"),
            Some(HttpResumeMeta::default())
        );
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    fn assert_stale_pause_preserves_metadata(label: &str, setup: &str) {
        let db = temp_db(label);
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        app.start_download(id).expect("start without a saved path");
        let other = Connection::open(&db).expect("second connection");
        other.execute_batch(setup).expect("change ownership");
        let current = app.load_resume_meta(id).expect("read current metadata");
        let obsolete = HttpResumeMeta {
            etag: Some(String::from("old")),
            last_modified: Some(String::from("old date")),
            expected_total: Some(99),
        };
        // The desktop delivers validators separately after accepting the pause event.
        assert!(app.apply_transfer_event(&TransferEvent::Paused {
            id,
            bytes_done: 1,
            downloaded_delta: 0,
            resume_meta: obsolete.clone(),
        }));
        assert!(app.take_storage_error().is_some(), "checkpoint rejected");
        app.save_resume_meta(id, &obsolete);
        assert_eq!(app.load_resume_meta(id).expect("read after pause"), current);
        assert!(app.take_storage_error().is_some(), "metadata rejected");
        drop(other);
        drop(app);
        std::fs::remove_dir_all(db.parent().expect("directory")).expect("cleanup");
    }

    #[test]
    fn http_resume_meta_rejects_a_stale_pause_for_a_different_partial() {
        assert_stale_pause_preserves_metadata(
            "http-meta-partial",
            "UPDATE downloads SET status = 'Paused', http_output = 'another.part',
             bytes_total = 10, etag = 'new', last_modified = 'new date'",
        );
    }

    #[test]
    fn http_resume_meta_rejects_a_stale_pause_for_an_unowned_completion() {
        assert_stale_pause_preserves_metadata(
            "http-meta-completed",
            "UPDATE downloads SET status = 'Completed', bytes_total = 4, bytes_done = 4",
        );
    }

    #[test]
    fn http_resume_meta_reports_an_ignored_write_for_a_queued_task() {
        let db = temp_db("http-meta-ignored");
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        let meta = HttpResumeMeta {
            etag: Some(String::from("saved")),
            ..HttpResumeMeta::default()
        };
        app.save_resume_meta(id, &meta);
        assert_eq!(app.last_storage_error(), None);
        Connection::open(&db)
            .expect("second connection")
            .execute_batch(
                "CREATE TRIGGER skip_meta BEFORE UPDATE OF etag ON downloads
                 BEGIN SELECT RAISE(IGNORE); END;",
            )
            .expect("ignore metadata writes");
        app.save_resume_meta(id, &HttpResumeMeta::default());
        assert!(app.last_storage_error().is_some());
        assert_eq!(app.load_resume_meta(id).expect("read"), Some(meta));
        drop(app);
        std::fs::remove_dir_all(db.parent().expect("directory")).expect("cleanup");
    }

    #[test]
    fn http_output_legacy_restart_clears_old_progress_and_validators() {
        let db = temp_db("http-legacy");
        let dir = db.parent().expect("directory");
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/file", None)
            .expect("add");
        app.pause_download(id).expect("pause");
        assert!(
            app.remove_download_in_dir(id, RemoveMode::DeleteFiles, dir)
                .is_err()
        );
        drop(app);
        Connection::open(&db)
            .expect("second")
            .execute(
                "UPDATE downloads SET bytes_done=42, bytes_total=128, etag='old'",
                [],
            )
            .expect("legacy");
        let mut app = AppService::new(SqliteStore::open(&db).expect("open"));
        app.start_download_in_dir(id, dir).expect("fresh start");
        assert_eq!(app.list_downloads()[0].bytes_done(), 0);
        assert_eq!(app.list_downloads()[0].bytes_total(), None);
        drop(app);
        let app = AppService::new(SqliteStore::open(&db).expect("recover"));
        assert_eq!(
            app.load_resume_meta(id).expect("read"),
            Some(HttpResumeMeta::default())
        );
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    fn assert_http_start_rolls_back(label: &str, setup: &str) {
        let db = temp_db(label);
        let dir = db.parent().expect("directory");
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        Connection::open(&db)
            .expect("second connection")
            .execute_batch(setup)
            .expect("prevent download update");

        let err = app
            .start_download_in_dir(id, dir)
            .expect_err("starting requires a durable output path");
        assert!(matches!(err, AppError::Storage(_)), "got {err:?}");
        let task = &app.list_downloads()[0];
        assert_eq!(task.status(), DownloadStatus::Queued);
        assert_eq!(task.http_output(), None);
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_start_rolls_back_when_another_store_already_completed_the_task() {
        assert_http_start_rolls_back(
            "http-stale",
            "UPDATE downloads SET status = 'Completed', http_output = 'promoted.bin'",
        );
    }

    fn paused_in_another_store(db: &Path) -> (AppService<SqliteStore>, DownloadId, PathBuf) {
        let mut stale = AppService::new(SqliteStore::open(db).expect("create"));
        let id = stale
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        let mut current = AppService::new(SqliteStore::open(db).expect("second store"));
        current
            .start_download_in_dir(id, db.parent().expect("directory"))
            .expect("start");
        current.pause_download(id).expect("pause");
        let part = current.list_downloads()[0]
            .http_output()
            .expect("partial")
            .to_owned();
        (stale, id, part)
    }

    fn completed_output(id: DownloadId, dir: &Path) -> TransferEvent {
        let final_path = dir.join("shared.bin");
        std::fs::write(&final_path, b"done").expect("fixture");
        TransferEvent::Completed {
            id,
            http_file_identity: crate::application::LocalFileCleaner::file_identity(&final_path, 4)
                .expect("fixture identity"),
            final_path,
            bytes_total: 4,
            downloaded_delta: 4,
        }
    }

    #[test]
    fn http_output_stale_checkpoint_cannot_clear_a_paused_partial() {
        let db = temp_db("http-stale-checkpoint");
        let (mut stale, _, part) = paused_in_another_store(&db);
        stale.persist_all();
        let current = SqliteStore::open(&db).expect("reopen");
        assert_eq!(current.list()[0].http_output(), Some(part.as_path()));
        assert_eq!(current.list()[0].status(), DownloadStatus::Paused);
        assert!(stale.last_storage_error().is_some());
        drop(current);
        drop(stale);
        std::fs::remove_dir_all(db.parent().expect("directory")).expect("cleanup");
    }

    #[test]
    fn http_output_stale_start_cannot_replace_a_paused_partial() {
        assert_http_start_rolls_back(
            "http-stale-start",
            "UPDATE downloads SET status = 'Paused', http_output = 'existing.part'",
        );
    }

    #[test]
    fn http_output_stale_completion_cannot_replace_a_paused_partial() {
        let db = temp_db("http-stale-promotion");
        let dir = db.parent().expect("directory");
        let (mut stale, id, part) = paused_in_another_store(&db);
        assert!(stale.apply_transfer_event(&completed_output(id, dir)));
        let current = SqliteStore::open(&db).expect("reopen");
        assert_eq!(current.list()[0].http_output(), Some(part.as_path()));
        assert_eq!(current.list()[0].status(), DownloadStatus::Paused);
        assert!(stale.last_storage_error().is_some());
        drop(current);
        drop(stale);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_stale_removal_cannot_delete_a_paused_partial_record() {
        let db = temp_db("http-stale-remove");
        let (mut stale, id, part) = paused_in_another_store(&db);
        let result = stale.remove_download(id, RemoveMode::KeepFiles);
        assert!(matches!(result, Err(AppError::Storage(_))));
        assert_eq!(stale.list_downloads().len(), 1);
        let current = SqliteStore::open(&db).expect("reopen");
        assert_eq!(current.list()[0].http_output(), Some(part.as_path()));
        assert_eq!(current.event_count("removed").expect("events"), 0);
        drop(current);
        drop(stale);
        std::fs::remove_dir_all(db.parent().expect("directory")).expect("cleanup");
    }

    #[test]
    fn http_output_paused_partial_can_be_promoted_after_restart() {
        let db = temp_db("http-promotion");
        let dir = db.parent().expect("directory");
        let (stale, id, part) = paused_in_another_store(&db);
        drop(stale);
        let mut app = AppService::new(SqliteStore::open(&db).expect("reopen"));
        app.start_download_in_dir(id, dir).expect("resume");
        assert_eq!(app.list_downloads()[0].http_output(), Some(part.as_path()));
        assert!(app.apply_transfer_event(&completed_output(id, dir)));
        app.persist_all();
        assert_eq!(app.last_storage_error(), None);
        let current = SqliteStore::open(&db).expect("load completed");
        assert_eq!(current.list()[0].status(), DownloadStatus::Completed);
        assert_eq!(
            current.list()[0].http_output(),
            Some(dir.join("shared.bin").as_path())
        );
        assert_eq!(
            current.list()[0].http_file_identity(),
            app.list_downloads()[0].http_file_identity()
        );
        drop(current);
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_failed_promotion_must_be_saved_before_deletion() {
        let db = temp_db("http-before-delete");
        let dir = db.parent().expect("directory");
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        app.start_download_in_dir(id, dir).expect("start");
        let raw = Connection::open(&db).expect("second connection");
        raw.execute_batch(
            "CREATE TRIGGER skip_update BEFORE UPDATE ON downloads
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("block write");
        assert!(app.apply_transfer_event(&completed_output(id, dir)));
        assert!(app.take_storage_error().is_some());
        let path = dir.join("shared.bin");
        assert!(matches!(
            app.remove_download_in_dir(id, RemoveMode::DeleteFiles, dir),
            Err(AppError::Storage(_))
        ));
        assert_eq!(std::fs::read(&path).expect("retained output"), b"done");
        raw.execute_batch("DROP TRIGGER skip_update")
            .expect("unblock write");
        app.remove_download_in_dir(id, RemoveMode::DeleteFiles, dir)
            .expect("retry deletion");
        assert!(!path.exists());
        assert!(app.list_downloads().is_empty());
        drop(raw);
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_failed_promotion_can_retry_against_the_same_partial() {
        let db = temp_db("http-retry");
        let dir = db.parent().expect("directory");
        let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
        let id = app
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        app.start_download_in_dir(id, dir).expect("start");
        let raw = Connection::open(&db).expect("second connection");
        raw.execute_batch(
            "CREATE TRIGGER skip_update BEFORE UPDATE ON downloads
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("block write");
        assert!(app.apply_transfer_event(&completed_output(id, dir)));
        assert!(app.take_storage_error().is_some());
        raw.execute_batch("DROP TRIGGER skip_update")
            .expect("unblock write");
        app.persist_all();
        assert_eq!(app.last_storage_error(), None);
        let current = SqliteStore::open(&db).expect("load completed");
        assert_eq!(current.list()[0].status(), DownloadStatus::Completed);
        assert_eq!(
            current.list()[0].http_output(),
            Some(dir.join("shared.bin").as_path())
        );
        drop(current);
        drop(raw);
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_start_rolls_back_when_the_download_row_disappears() {
        assert_http_start_rolls_back("http-missing", "DELETE FROM downloads");
    }

    #[test]
    fn http_output_start_rolls_back_when_the_update_is_ignored() {
        assert_http_start_rolls_back(
            "http-ignored",
            "CREATE TRIGGER skip_update BEFORE UPDATE ON downloads
             BEGIN SELECT RAISE(IGNORE); END;",
        );
    }

    #[test]
    fn http_output_survives_crash_and_resume_in_a_changed_default_directory() {
        let db = temp_db("http-part");
        let dir = db.parent().expect("directory");
        let (id, part) = {
            let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
            let id = app
                .add_http_download("https://example.com/shared.bin", None)
                .expect("add");
            app.start_download_in_dir(id, dir).expect("start");
            let path = app.list_downloads()[0]
                .http_output()
                .expect("part")
                .to_owned();
            std::fs::write(&path, b"resume").expect("fixture");
            (id, path)
        };
        let other = dir.join("other");
        let mut app = AppService::new(SqliteStore::open(&db).expect("reopen"));
        app.start_download_in_dir(id, &other).expect("resume");
        assert_eq!(app.list_downloads()[0].http_output(), Some(part.as_path()));
        assert_eq!(std::fs::read(&part).expect("read"), b"resume");
        app.remove_download_in_dir(id, RemoveMode::DeleteFiles, &other)
            .expect("delete");
        assert!(!part.exists());
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn http_output_rejects_another_tasks_partial_before_resume_or_delete() {
        let db = temp_db("http-mismatch");
        let dir = db.parent().expect("directory");
        let id = {
            let mut app = AppService::new(SqliteStore::open(&db).expect("create"));
            app.add_http_download("https://example.com/shared.bin", None)
                .expect("add")
        };
        let other = dir.join(".biotorrent-99-123.part");
        std::fs::write(&other, b"keep").expect("fixture");
        Connection::open(&db)
            .expect("raw")
            .execute(
                "UPDATE downloads SET http_output = ?1",
                [other.to_str().expect("utf8")],
            )
            .expect("mismatched record");
        let mut app = AppService::new(SqliteStore::open(&db).expect("reopen"));
        assert!(app.start_download_in_dir(id, dir).is_err());
        assert!(
            app.remove_download_in_dir(id, RemoveMode::DeleteFiles, dir)
                .is_err()
        );
        assert_eq!(app.list_downloads()[0].status(), DownloadStatus::Queued);
        assert_eq!(std::fs::read(other).expect("read"), b"keep");
        drop(app);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn open_scrubs_legacy_plaintext_source_urls_into_credential_store() {
        let db_path = temp_db("legacy");
        let secret = "LEGACY-PASSKEY-SECRET";
        let raw = format!("https://tracker.test/announce?passkey={secret}");

        // Create the schema, then inject a legacy plaintext row the way pre-fix builds wrote it.
        drop(SqliteStore::open(&db_path).expect("create schema"));
        {
            let conn = Connection::open(&db_path).expect("raw open");
            conn.execute(
                "INSERT INTO downloads (
                    id, kind, name, status, priority, source_url, bytes_done, created_at, updated_at
                 ) VALUES (?1, 'Http', ?2, 'Queued', 'Normal', ?3, 0, 0, 0)",
                params![1i64, "legacy.iso", raw],
            )
            .expect("insert legacy row");
        }

        // Reopening runs the idempotent scrub exactly as migration 0005 intends.
        let store = SqliteStore::open(&db_path).expect("reopen");
        assert_eq!(
            store.list()[0].source_url(),
            Some(raw.as_str()),
            "the running app must still re-hydrate the raw source for resume"
        );

        let secrets = std::fs::read_to_string(db_path.with_file_name("secrets.json"))
            .expect("credential file");
        assert!(
            secrets.contains(secret),
            "the plaintext secret must be migrated into the credential store"
        );

        let conn = Connection::open(&db_path).expect("raw reopen");
        let stored: String = conn
            .query_row("SELECT source_url FROM downloads WHERE id = 1", [], |r| {
                r.get(0)
            })
            .expect("stored source");
        assert!(
            !stored.contains(secret),
            "SQLite must never keep the plaintext secret"
        );
        assert_eq!(stored, redact_source_url(&raw));

        let _ = std::fs::remove_dir_all(db_path.parent().expect("parent"));
    }
}
