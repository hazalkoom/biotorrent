//! SQLite persistence adapter with versioned migrations and crash recovery.
//!
//! Express.js mental model:
//! - Think of [`SqliteStore`] as your `better-sqlite3` repository/DAO.
//! - On startup (`SqliteStore::open`), it enables WAL mode, applies any pending `.sql` migrations
//!   inside a transaction, recovers any tasks that were interrupted mid-download (`Downloading` ->
//!   `Paused`), and loads all tasks into memory.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::adapters::http::HttpResumeMeta;
use crate::adapters::secrets::{CredentialStore, FileSecretStore};
use crate::application::DownloadStore;
use crate::domain::network::{
    ConnectionConfig, NetworkPolicy, redact_source_url, validate_proxy_url,
};
use crate::domain::quota::QuotaTracker;
use crate::domain::schedule::{LocalTime, ScheduleAction, ScheduleRule};
use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, Priority};

const MIGRATION_0001: &str = include_str!("../../../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../../../migrations/0002_quota_usage.sql");
const MIGRATION_0003: &str = include_str!("../../../migrations/0003_schedules.sql");
const MIGRATION_0004: &str = include_str!("../../../migrations/0004_torrent_selection.sql");
const MIGRATION_0005: &str = include_str!("../../../migrations/0005_redact_secrets.sql");

/// SQLite-backed [`DownloadStore`] implementation.
pub struct SqliteStore {
    conn: Connection,
    next_raw_id: u64,
    downloads: Vec<Download>,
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
        Self::open_with_credentials(
            path,
            Box::new(FileSecretStore::new(default_secrets_path(path))),
        )
    }

    /// Opens the database using an explicit [`CredentialStore`] for secrets that must not live in
    /// SQLite. Production uses the file-backed [`FileSecretStore`]; tests and OS keychain
    /// deployments can inject their own implementation.
    ///
    /// # Errors
    ///
    /// Same as [`SqliteStore::open`].
    pub fn open_with_credentials(
        path: &Path,
        credentials: Box<dyn CredentialStore>,
    ) -> Result<Self, String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create db directory: {err}"))?;
        }

        let mut conn =
            Connection::open(path).map_err(|err| format!("failed to open sqlite db: {err}"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;",
        )
        .map_err(|err| format!("failed to configure sqlite pragmas: {err}"))?;

        apply_migrations(&mut conn)?;
        scrub_plaintext_source_urls(&mut conn, credentials.as_ref())?;
        recover_interrupted_downloads(&mut conn)?;
        let (downloads, next_raw_id) = load_downloads(&conn, credentials.as_ref())?;

        Ok(Self {
            conn,
            next_raw_id,
            downloads,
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
    /// Returns an error string if the SQLite write fails.
    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.set_settings(&[(key, value)])
    }

    fn set_settings(&mut self, pairs: &[(&str, &str)]) -> Result<(), String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start settings transaction: {err}"))?;
        for (key, value) in pairs {
            tx.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )
            .map_err(|err| format!("failed to save setting '{key}': {err}"))?;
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
    /// Returns an error string if the SQLite insert fails.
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
        self.conn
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
    /// Returns an error string if the SQLite delete fails.
    pub fn delete_schedule(&mut self, id: u64) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM schedules WHERE id = ?1", params![id as i64])
            .map_err(|err| format!("failed to delete schedule {id}: {err}"))?;
        Ok(())
    }
}

impl DownloadStore for SqliteStore {
    fn next_id(&mut self) -> Result<DownloadId, String> {
        self.next_raw_id += 1;
        Ok(DownloadId::new(self.next_raw_id))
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
            Some(value) => Some(store_source_url(
                self.credentials.as_ref(),
                id_u64,
                value,
            )?),
            None => None,
        };

        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start save transaction: {err}"))?;
        tx.execute(
            "INSERT INTO downloads (
                id, kind, name, status, priority, source_url,
                bytes_done, bytes_total, last_error, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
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
        self.downloads.iter_mut().find(|d| d.id() == id)
    }

    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
        let Some(idx) = self.downloads.iter().position(|d| d.id() == id) else {
            return Ok(None);
        };
        let name = self.downloads[idx].name().to_owned();
        let now = now_epoch_ms();
        let id_u64 = id.as_u64();
        let id_i64 = id_u64 as i64;

        let tx = self
            .conn
            .transaction()
            .map_err(|err| format!("failed to start remove transaction: {err}"))?;
        tx.execute("DELETE FROM downloads WHERE id = ?1", params![id_i64])
            .map_err(|err| format!("failed to delete download {id_u64}: {err}"))?;
        tx.execute(
            "INSERT INTO download_events (download_id, event_type, occurred_at, summary)
             VALUES (?1, 'removed', ?2, ?3)",
            params![id_i64, now, format!("Removed {name}")],
        )
        .map_err(|err| format!("failed to log remove event for download {id_u64}: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit removal of download {id_u64}: {err}"))?;

        let removed = self.downloads.remove(idx);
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
        self.conn
            .execute(
                "UPDATE downloads
                 SET status = ?1, priority = ?2, bytes_done = ?3, bytes_total = ?4,
                     last_error = ?5, updated_at = ?6
                 WHERE id = ?7",
                params![
                    status_to_str(dl.status()),
                    priority_to_str(dl.priority()),
                    dl.bytes_done() as i64,
                    dl.bytes_total().map(|b| b as i64),
                    dl.last_error(),
                    now,
                    dl.id().as_u64() as i64,
                ],
            )
            .map_err(|err| format!("failed to persist download {}: {err}", id.as_u64()))?;
        Ok(())
    }

    fn save_resume_meta(&mut self, id: DownloadId, meta: &HttpResumeMeta) -> Result<(), String> {
        let now = now_epoch_ms();
        self.conn
            .execute(
                "UPDATE downloads
                 SET etag = ?1, last_modified = ?2, bytes_total = COALESCE(?3, bytes_total),
                     updated_at = ?4
                 WHERE id = ?5",
                params![
                    meta.etag.as_deref(),
                    meta.last_modified.as_deref(),
                    meta.expected_total.map(|b| b as i64),
                    now,
                    id.as_u64() as i64,
                ],
            )
            .map_err(|err| {
                format!(
                    "failed to save resume metadata for download {}: {err}",
                    id.as_u64()
                )
            })?;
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

    fn save_quota(&mut self, tracker: &QuotaTracker) -> Result<(), String> {
        let now = now_epoch_ms();
        self.conn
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
}

fn apply_migrations(conn: &mut Connection) -> Result<(), String> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='schema_migrations')",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("failed to inspect sqlite_master: {err}"))?;

    let applied_v1 = if has_table {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = 1)",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|err| format!("failed to check schema_migrations: {err}"))?
    } else {
        false
    };

    if !applied_v1 {
        let tx = conn
            .transaction()
            .map_err(|err| format!("failed to start migration tx: {err}"))?;
        tx.execute_batch(MIGRATION_0001)
            .map_err(|err| format!("failed to apply migration 0001: {err}"))?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (1, ?1)",
            params![now_epoch_ms()],
        )
        .map_err(|err| format!("failed to record migration 0001: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit migration 0001: {err}"))?;
    }

    let applied_v2: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = 2)",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("failed to check migration 0002: {err}"))?;

    if !applied_v2 {
        let tx = conn
            .transaction()
            .map_err(|err| format!("failed to start migration 0002 tx: {err}"))?;
        tx.execute_batch(MIGRATION_0002)
            .map_err(|err| format!("failed to apply migration 0002: {err}"))?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (2, ?1)",
            params![now_epoch_ms()],
        )
        .map_err(|err| format!("failed to record migration 0002: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit migration 0002: {err}"))?;
    }

    let applied_v3: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = 3)",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("failed to check migration 0003: {err}"))?;

    if !applied_v3 {
        let tx = conn
            .transaction()
            .map_err(|err| format!("failed to start migration 0003 tx: {err}"))?;
        tx.execute_batch(MIGRATION_0003)
            .map_err(|err| format!("failed to apply migration 0003: {err}"))?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (3, ?1)",
            params![now_epoch_ms()],
        )
        .map_err(|err| format!("failed to record migration 0003: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit migration 0003: {err}"))?;
    }

    let applied_v4: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = 4)",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("failed to check migration 0004: {err}"))?;

    if !applied_v4 {
        let tx = conn
            .transaction()
            .map_err(|err| format!("failed to start migration 0004 tx: {err}"))?;
        tx.execute_batch(MIGRATION_0004)
            .map_err(|err| format!("failed to apply migration 0004: {err}"))?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (4, ?1)",
            params![now_epoch_ms()],
        )
        .map_err(|err| format!("failed to record migration 0004: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit migration 0004: {err}"))?;
    }

    let applied_v5: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version = 5)",
            [],
            |row| row.get(0),
        )
        .map_err(|err| format!("failed to check migration 0005: {err}"))?;

    if !applied_v5 {
        let tx = conn
            .transaction()
            .map_err(|err| format!("failed to start migration 0005 tx: {err}"))?;
        tx.execute_batch(MIGRATION_0005)
            .map_err(|err| format!("failed to apply migration 0005: {err}"))?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (5, ?1)",
            params![now_epoch_ms()],
        )
        .map_err(|err| format!("failed to record migration 0005: {err}"))?;
        tx.commit()
            .map_err(|err| format!("failed to commit migration 0005: {err}"))?;
    }
    Ok(())
}

/// Crash-recovery invariant: any task left in `Downloading` when the process terminated
/// unexpectedly must be downgraded to `Paused` (never `Completed`) so the user/app validates
/// `.part` and server validators before resuming.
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
) -> Result<(Vec<Download>, u64), String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, kind, name, status, priority, source_url, bytes_done, bytes_total, last_error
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
            ))
        })
        .map_err(|err| format!("failed to load downloads: {err}"))?;

    let mut downloads = Vec::new();
    let mut max_id: u64 = 0;

    for row in rows {
        let (id_raw, kind_s, name, status_s, prio_s, source_url, done_i, total_i, last_err) =
            row.map_err(|err| format!("failed to decode download row: {err}"))?;
        let id_u64 = id_raw.max(0) as u64;
        max_id = max_id.max(id_u64);

        // Re-hydrate the raw source URL from the credential store when SQLite holds only its
        // redacted display form (issue #31).
        let source_url = source_url.map(|redacted| {
            credentials
                .get(&source_url_key(id_u64))
                .ok()
                .flatten()
                .unwrap_or(redacted)
        });

        let dl = Download::from_persisted(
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
        downloads.push(dl);
    }

    Ok((downloads, max_id))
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

/// Default credential file location, alongside the SQLite database.
fn default_secrets_path(db_path: &Path) -> std::path::PathBuf {
    db_path.with_file_name("secrets.json")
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
    use crate::application::DownloadStore;

    fn temp_db(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("rustorrent_scrub_{label}_{nanos}"))
            .join("rustorrent.db")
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
