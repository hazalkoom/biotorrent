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

mod mappers;
mod migrations;
mod settings;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use crate::adapters::secrets::CredentialStore;
use crate::application::{DownloadStore, UiPreferences};
use crate::domain::HttpResumeMeta;
use crate::domain::network::{ConnectionConfig, NetworkPolicy};
use crate::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker};
use crate::domain::schedule::{LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy};
use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, TorrentFileEntry};
#[cfg(test)]
use migrations::MIGRATIONS;
#[cfg(test)]
use std::time::{SystemTime, UNIX_EPOCH};

use mappers::{
    default_credentials, http_output_text, kind_to_str, load_downloads, now_epoch_ms,
    priority_to_str, source_url_key, status_to_str, store_source_url,
};
use migrations::{
    apply_migrations, configure_connection, recover_interrupted_downloads,
    scrub_plaintext_source_urls,
};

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
    /// Uses the supplied [`CredentialStore`] in place of the default
    /// [`crate::adapters::secrets::FileSecretStore`].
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
        let now = now_epoch_ms();
        let id_u64 = download.id().as_u64();
        let id_i64 = id_u64 as i64;
        let bytes_done_i64 = download.bytes_done() as i64;
        let bytes_total_i64 = download.bytes_total().map(|b| b as i64);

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
        tx.commit()
            .map_err(|err| format!("failed to commit download {id_u64}: {err}"))?;

        self.downloads.push(download);
        Ok(())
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
        let Some(idx) = self.downloads.iter().position(|d| d.id() == id) else {
            return Ok(None);
        };
        let dl = &self.downloads[idx];
        let name = dl.name();
        let now = now_epoch_ms();
        let id_u64 = id.as_u64();
        let id_i64 = id_u64 as i64;

        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start remove transaction: {err}"))?;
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
        self.credentials
            .remove(&source_url_key(id_u64))
            .map_err(|err| format!("failed to remove credentials for download {id_u64}: {err}"))?;
        Ok(Some(removed))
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
                     last_modified = CASE WHEN ?9 THEN NULL ELSE last_modified END,
                     name = ?12
                 WHERE id = ?10
                   AND (kind != 'Http'
                        OR (status != 'Completed' AND http_output IS ?11 AND http_file_identity IS NULL)
                        OR (status = 'Completed' AND ?1 = 'Completed'
                            AND http_output IS ?7 AND http_file_identity IS ?8))",
                params![
                    status_to_str(dl.status()),
                    priority_to_str(dl.priority()),
                    dl.bytes_done() as i64,
                    dl.bytes_total().map(|b| b as i64),
                    dl.last_error(),
                    now,
                    http_output_text(dl.http_output())?,
                    dl.http_file_identity(),
                    i64::from(clear_validators),
                    dl.id().as_u64() as i64,
                    http_output_text(original_output)?,
                    dl.name(),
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
                params![id.as_u64() as i64, encoded],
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
                params![id.as_u64() as i64],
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

    fn save_torrent_files(
        &mut self,
        id: DownloadId,
        files: &[TorrentFileEntry],
    ) -> Result<(), String> {
        let id_i64 = id.as_u64() as i64;
        let tx = self.conn.transaction().map_err(|err| {
            format!("failed to start transaction for torrent files of download {id}: {err}")
        })?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM downloads WHERE id = ?1 AND kind = 'Torrent'",
                params![id_i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(|err| format!("failed to verify torrent download {id}: {err}"))?;
        if exists.is_none() {
            return Err(format!("cannot save torrent files: unknown torrent {id}"));
        }
        tx.execute(
            "DELETE FROM torrent_files WHERE download_id = ?1",
            params![id_i64],
        )
        .map_err(|err| format!("failed to clear torrent files for download {id}: {err}"))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO torrent_files (download_id, file_index, relative_path, length_bytes)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|err| format!("failed to prepare torrent files insert: {err}"))?;
            for entry in files {
                let file_index = i64::try_from(entry.index)
                    .map_err(|_| format!("torrent file index {} exceeds i64", entry.index))?;
                let length_bytes = i64::try_from(entry.length_bytes).map_err(|_| {
                    format!("torrent file length {} exceeds i64", entry.length_bytes)
                })?;
                stmt.execute(params![
                    id_i64,
                    file_index,
                    &entry.relative_path,
                    length_bytes
                ])
                .map_err(|err| {
                    format!("failed to insert torrent file entry for download {id}: {err}")
                })?;
            }
        }
        tx.commit()
            .map_err(|err| format!("failed to commit torrent files for download {id}: {err}"))?;
        Ok(())
    }

    fn load_torrent_files(&self, id: DownloadId) -> Result<Option<Vec<TorrentFileEntry>>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT file_index, relative_path, length_bytes
                 FROM torrent_files
                 WHERE download_id = ?1
                 ORDER BY file_index ASC",
            )
            .map_err(|err| {
                format!("failed to prepare torrent files query for download {id}: {err}")
            })?;
        let rows = stmt
            .query_map(params![id.as_u64() as i64], |row| {
                let index_raw: i64 = row.get(0)?;
                let relative_path: String = row.get(1)?;
                let length_raw: i64 = row.get(2)?;
                Ok(TorrentFileEntry {
                    index: index_raw.max(0) as usize,
                    relative_path,
                    length_bytes: length_raw.max(0) as u64,
                    selected: true,
                })
            })
            .map_err(|err| format!("failed to load torrent files for download {id}: {err}"))?;
        let mut entries = Vec::new();
        for row in rows {
            entries.push(
                row.map_err(|err| format!("corrupt torrent file row for download {id}: {err}"))?,
            );
        }
        if entries.is_empty() {
            Ok(None)
        } else {
            Ok(Some(entries))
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
        self.save_network_policy_impl(policy)
    }

    fn load_network_policy(&self) -> Result<NetworkPolicy, String> {
        self.load_network_policy_impl()
    }

    fn save_tmdb_token(&mut self, token: Option<&str>) -> Result<(), String> {
        self.save_tmdb_token_impl(token)
    }

    fn load_tmdb_token(&self) -> Result<Option<String>, String> {
        self.load_tmdb_token_impl()
    }

    fn save_connection_config(&mut self, config: &ConnectionConfig) -> Result<(), String> {
        self.save_connection_config_impl(config)
    }

    fn load_connection_config(&self) -> Result<ConnectionConfig, String> {
        self.load_connection_config_impl()
    }

    fn save_quota_policy(&mut self, policy: &QuotaPolicy) -> Result<(), String> {
        self.save_quota_policy_impl(policy)
    }

    fn load_quota_policy(&self) -> Result<QuotaPolicy, String> {
        self.load_quota_policy_impl()
    }

    fn save_queue_policy(&mut self, policy: QueuePolicy) -> Result<(), String> {
        self.save_queue_policy_impl(policy)
    }

    fn load_queue_policy(&self) -> Result<QueuePolicy, String> {
        self.load_queue_policy_impl()
    }

    fn save_seeding_policy(&mut self, policy: SeedingPolicy) -> Result<(), String> {
        self.save_seeding_policy_impl(policy)
    }

    fn load_seeding_policy(&self) -> Result<SeedingPolicy, String> {
        self.load_seeding_policy_impl()
    }

    fn save_ui_preferences(&mut self, prefs: &UiPreferences) -> Result<(), String> {
        self.save_ui_preferences_impl(prefs)
    }

    fn load_ui_preferences(&self) -> Result<UiPreferences, String> {
        self.load_ui_preferences_impl()
    }

    fn save_schedule(&mut self, rule: &ScheduleRule) -> Result<u64, String> {
        SqliteStore::save_schedule(self, rule)
    }

    fn update_schedule_enabled(&mut self, id: u64, enabled: bool) -> Result<(), String> {
        self.update_schedule_enabled_impl(id, enabled)
    }

    fn load_schedules(&self) -> Result<Vec<ScheduleRule>, String> {
        SqliteStore::load_schedules(self)
    }

    fn delete_schedule(&mut self, id: u64) -> Result<(), String> {
        SqliteStore::delete_schedule(self, id)
    }
}

#[cfg(test)]
mod tests;
