//! SQLite schema migrations, WAL configuration, recovery, and legacy scrubbing.

use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, TransactionBehavior, params};

use super::mappers::{now_epoch_ms, store_source_url};
use crate::adapters::secrets::CredentialStore;

const MIGRATION_0001: &str = include_str!("../../../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../../../migrations/0002_quota_usage.sql");
const MIGRATION_0003: &str = include_str!("../../../migrations/0003_schedules.sql");
const MIGRATION_0004: &str = include_str!("../../../migrations/0004_torrent_selection.sql");
const MIGRATION_0005: &str = include_str!("../../../migrations/0005_redact_secrets.sql");
const MIGRATION_0006: &str = include_str!("../../../migrations/0006_download_id_sequence.sql");
const MIGRATION_0007: &str = include_str!("../../../migrations/0007_http_output.sql");
const MIGRATION_0008: &str = include_str!("../../../migrations/0008_torrent_metadata.sql");

/// Ordered migration list; `version` is the row written to `schema_migrations`.
pub(super) const MIGRATIONS: &[(i64, &str)] = &[
    (1, MIGRATION_0001),
    (2, MIGRATION_0002),
    (3, MIGRATION_0003),
    (4, MIGRATION_0004),
    (5, MIGRATION_0005),
    (6, MIGRATION_0006),
    (7, MIGRATION_0007),
    (8, MIGRATION_0008),
];

/// Enables connection settings and retries WAL setup if simultaneous first opens contend.
pub(super) fn configure_connection(conn: &Connection) -> Result<(), String> {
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

pub(super) fn apply_migrations(conn: &mut Connection) -> Result<(), String> {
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
pub(super) fn recover_interrupted_downloads(conn: &mut Connection) -> Result<(), String> {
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

/// Idempotently moves secret-bearing `downloads.source_url` values into the credential store and
/// leaves only their redacted display form in SQLite (issue #31).
///
/// Runs on every open; because the redacted form re-redacts to itself, subsequent runs are no-ops.
pub(super) fn scrub_plaintext_source_urls(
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
