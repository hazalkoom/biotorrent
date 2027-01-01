#![cfg(test)]

use super::*;
use crate::application::{AppError, AppService, RemoveMode};
use crate::domain::Priority;
use crate::domain::TransferEvent;
use crate::domain::network::redact_source_url;

fn temp_db(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir()
        .join(format!("rustorrent_scrub_{label}_{nanos}"))
        .join("rustorrent.db")
}

#[test]
fn http_output_migration_keeps_legacy_completed_rows_unowned() {
    let db = temp_db("http-migration");
    let dir = db.parent().expect("directory");
    std::fs::create_dir_all(dir).expect("create directory");
    let raw = Connection::open(&db).expect("create");
    for (version, sql) in &MIGRATIONS[..6] {
        raw.execute_batch(sql).expect("apply prior migration");
        raw.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, 0)",
            params![version],
        )
        .expect("record migration");
    }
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
    let mut download = Download::with_url(id, "https://example.com/shared.bin", None).expect("url");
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

    let secrets =
        std::fs::read_to_string(db_path.with_file_name("secrets.json")).expect("credential file");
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

#[test]
fn update_schedule_enabled_rejects_unknown_id() {
    use crate::application::ScheduleRepository;

    let db_path = temp_db("missing-schedule-update");
    let mut store = SqliteStore::open(&db_path).expect("open");
    let err = ScheduleRepository::update_schedule_enabled(&mut store, 999_999, true)
        .expect_err("unknown schedule id must error");
    assert!(err.contains("no row updated"), "unexpected error: {err}");

    let _ = std::fs::remove_dir_all(db_path.parent().expect("parent"));
}
