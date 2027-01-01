//! Integration tests for SQLite persistence, migrations, and crash recovery.

use std::path::PathBuf;

use rustorrent::adapters::http::{HttpResumeMeta, TransferEvent, TransferProgress};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, DownloadStore, RemoveMode};
use rustorrent::domain::schedule::{ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule};
use rustorrent::domain::{Download, DownloadKind, DownloadStatus, Priority};
use rustorrent::ui::gui::DesktopApp;

fn temp_db_path(label: &str) -> (PathBuf, PathBuf) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rustorrent_db_{label}_{nanos}"));
    let db = dir.join("rustorrent.db");
    (dir, db)
}

#[test]
fn auxiliary_open_preserves_active_transfers_until_desktop_restart() {
    let (directory, db_path) = temp_db_path("auxiliary_open");
    {
        let mut desktop = SqliteStore::open(&db_path).expect("open desktop database");
        for kind in [DownloadKind::Torrent, DownloadKind::Http] {
            let id = desktop.next_id().expect("allocate ID");
            let mut task = Download::new(id, format!("active-{kind:?}"), kind).expect("task");
            task.start().expect("start");
            task.set_checking(kind == DownloadKind::Torrent);
            desktop.save(task).expect("save active task");
        }

        let auxiliary = SqliteStore::open_auxiliary(&db_path).expect("open alongside desktop");
        assert_eq!(auxiliary.list()[0].status(), DownloadStatus::Checking);
        assert_eq!(auxiliary.list()[1].status(), DownloadStatus::Downloading);
        assert_eq!(desktop.event_count("recovered").expect("recovery count"), 0);
    }
    {
        let desktop = SqliteStore::open(&db_path).expect("restart desktop");
        assert_eq!(desktop.event_count("recovered").expect("recovery count"), 2);
        assert_eq!(desktop.list()[0].status(), DownloadStatus::Paused);
        assert_eq!(desktop.list()[1].status(), DownloadStatus::Paused);
    }
    std::fs::remove_dir_all(directory).expect("remove fixture directory");
}

#[test]
fn recovery_preserves_other_states_and_logs_each_interrupted_download_once() {
    let (directory, db_path) = temp_db_path("recovery_status_matrix");
    let mut expected = Vec::new();
    {
        let mut store = SqliteStore::open(&db_path).expect("open fixture database");
        for (index, status) in [
            DownloadStatus::Queued,
            DownloadStatus::Checking,
            DownloadStatus::Downloading,
            DownloadStatus::Paused,
            DownloadStatus::Completed,
            DownloadStatus::Stopped,
            DownloadStatus::Failed,
        ]
        .into_iter()
        .enumerate()
        {
            let id = store.next_id().expect("allocate fixture ID");
            let bytes_done = if status == DownloadStatus::Completed {
                64
            } else {
                index as u64 + 1
            };
            store
                .save(Download::from_persisted(
                    id,
                    format!("status-{index}.bin"),
                    DownloadKind::Http,
                    status,
                    Priority::Normal,
                    None,
                    bytes_done,
                    Some(64),
                    None,
                ))
                .expect("save fixture download");
            let recovered_status = match status {
                DownloadStatus::Checking | DownloadStatus::Downloading => DownloadStatus::Paused,
                other => other,
            };
            expected.push((id, recovered_status, bytes_done));
        }
    }

    for reopen in 0..2 {
        let store = SqliteStore::open(&db_path).expect("reopen fixture database");
        assert_eq!(store.event_count("recovered").expect("recovery count"), 2);
        assert_eq!(store.list().len(), expected.len());
        for (download, &(id, status, bytes_done)) in store.list().iter().zip(&expected) {
            assert_eq!(download.id(), id, "reopen {reopen}");
            assert_eq!(download.status(), status, "ID {id:?}, reopen {reopen}");
            assert_eq!(download.bytes_done(), bytes_done, "ID {id:?}");
            assert_eq!(download.bytes_total(), Some(64), "ID {id:?}");
        }
    }
    std::fs::remove_dir_all(directory).expect("remove fixture directory");
}

#[test]
fn opening_database_rejects_unknown_download_enum_values() {
    for (column, diagnostic) in [
        ("kind", "unknown download kind in db"),
        ("status", "unknown download status in db"),
        ("priority", "unknown priority in db"),
    ] {
        let (directory, db_path) = temp_db_path(&format!("invalid_{column}"));
        let id = {
            let mut store = SqliteStore::open(&db_path).expect("open fixture database");
            let id = store.next_id().expect("allocate fixture ID");
            store
                .save(Download::new(id, "fixture.bin", DownloadKind::Http).expect("download"))
                .expect("save fixture download");
            id
        };
        {
            let raw = rusqlite::Connection::open(&db_path).expect("open raw database");
            raw.execute(
                &format!("UPDATE downloads SET {column} = 'UnknownFixtureValue' WHERE id = ?1"),
                rusqlite::params![id.as_u64() as i64],
            )
            .expect("corrupt fixture enum");
        }
        let error = SqliteStore::open(&db_path)
            .err()
            .expect("invalid persisted enum must fail to open");
        assert!(error.contains(diagnostic), "{column}: {error}");
        assert!(error.contains("UnknownFixtureValue"), "{column}: {error}");
        std::fs::remove_dir_all(directory).expect("remove fixture directory");
    }
}

#[test]
fn persists_downloads_priorities_resume_meta_and_settings_across_restarts() {
    let (dir, db_path) = temp_db_path("persist");

    let saved_id = {
        let mut store = SqliteStore::open(&db_path).expect("open db");
        store.set_setting("theme", "light").expect("set theme");

        let mut service = AppService::new(store);
        let id = service
            .add_http_download("https://example.com/debian.iso", None)
            .expect("add http");
        service
            .set_priority(id, Priority::High)
            .expect("set priority");
        service.save_resume_meta(
            id,
            &HttpResumeMeta {
                etag: Some(String::from("\"abc123\"")),
                last_modified: Some(String::from("Wed, 21 Oct 2026 07:28:00 GMT")),
                expected_total: Some(4096),
            },
        );
        service.persist_all();
        assert_eq!(service.last_storage_error(), None);
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(
            store.get_setting("theme").expect("get theme").as_deref(),
            Some("light")
        );

        let service = AppService::new(store);
        assert_eq!(service.list_downloads().len(), 1);
        let dl = &service.list_downloads()[0];
        assert_eq!(dl.id(), saved_id);
        assert_eq!(dl.name(), "debian.iso");
        assert_eq!(dl.priority(), Priority::High);
        assert_eq!(dl.status(), DownloadStatus::Queued);

        let meta = service
            .load_resume_meta(saved_id)
            .expect("load resume meta")
            .expect("resume meta");
        assert_eq!(meta.etag.as_deref(), Some("\"abc123\""));
        assert_eq!(meta.expected_total, Some(4096));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// Read the live database directly to verify the persisted state independently of the store cache.
fn persisted_status(raw: &rusqlite::Connection, name: &str) -> String {
    raw.query_row(
        "SELECT status FROM downloads WHERE name = ?1",
        [name],
        |row| row.get::<_, String>(0),
    )
    .expect("persisted status")
}

fn persisted_http_output(raw: &rusqlite::Connection, name: &str) -> Option<PathBuf> {
    raw.query_row(
        "SELECT http_output FROM downloads WHERE name = ?1",
        [name],
        |row| row.get::<_, Option<String>>(0),
    )
    .expect("persisted HTTP output")
    .map(PathBuf::from)
}

#[test]
fn rejected_invalid_partial_pause_keeps_the_error_and_leaves_the_slot_available() {
    let (dir, db) = temp_db_path("rejected_invalid_pause");
    {
        let mut service = AppService::new(SqliteStore::open(&db).expect("create db"));
        assert!(service.set_max_concurrent(1));
        for name in ["rejected", "invalid", "valid"] {
            service.add_download(name, DownloadKind::Http).expect("add");
        }
    }
    {
        let raw = rusqlite::Connection::open(&db).expect("raw open");
        raw.execute_batch(
            "UPDATE downloads SET http_output = 'relative.part' WHERE name != 'valid';
             CREATE TRIGGER reject_one_pause BEFORE UPDATE ON downloads
             WHEN OLD.name = 'rejected' AND NEW.status = 'Paused'
             BEGIN SELECT RAISE(ABORT, 'pause rejected'); END;",
        )
        .expect("inject failure");
        let mut app = DesktopApp::new(AppService::new(SqliteStore::open(&db).expect("reopen db")));
        app.handle_ipc_json(r#"{"cmd":"set_max_concurrent","max":1}"#);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.counts.active, 1);
        assert_eq!(persisted_status(&raw, "rejected"), "Queued");
        assert_eq!(persisted_status(&raw, "invalid"), "Paused");
        assert_eq!(persisted_status(&raw, "valid"), "Downloading");
        let message = snapshot.last_error.expect("visible storage failure");
        assert!(message.contains("pause rejected"), "{message}");
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn invalid_saved_partial_already_queued_does_not_block_a_legacy_download() {
    let (dir, db_path) = temp_db_path("invalid_partial_queued");
    let legacy = {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("create db"));
        assert!(service.set_max_concurrent(1));
        let invalid = service
            .add_download("invalid", DownloadKind::Http)
            .expect("add invalid");
        service
            .set_priority(invalid, Priority::High)
            .expect("priority");
        let legacy = service
            .add_download("legacy", DownloadKind::Http)
            .expect("add legacy");
        service
            .add_download("newer", DownloadKind::Http)
            .expect("add newer task at the same priority");
        legacy
    };
    {
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        assert_eq!(
            raw.execute(
                "UPDATE downloads SET http_output = 'relative.part' WHERE name = 'invalid'",
                [],
            )
            .expect("save malformed path"),
            1
        );
        let service = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
        assert_eq!(persisted_http_output(&raw, "legacy"), None);
        let next = service.next_queued_to_start();
        let mut app = DesktopApp::new(service);
        assert_eq!(app.snapshot().counts.queued, 3);
        app.handle_ipc_json(r#"{"cmd":"set_max_concurrent","max":1}"#);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.counts.active, 1);
        assert!(
            snapshot
                .last_error
                .as_deref()
                .is_some_and(|message| message.contains("Invalid saved HTTP partial path"))
        );
        assert_eq!(persisted_status(&raw, "legacy"), "Downloading");
        assert!(matches!(
            persisted_status(&raw, "invalid").as_str(),
            "Paused" | "Queued"
        ));
        assert_eq!(next, vec![legacy]);
        assert_eq!(persisted_status(&raw, "newer"), "Queued");
        let output = persisted_http_output(&raw, "legacy").expect("new partial path");
        assert!(output.is_absolute());
        let name = output
            .file_name()
            .expect("file name")
            .to_str()
            .expect("utf8");
        assert!(name.starts_with(&format!(".biotorrent-{}-", legacy.as_u64())));
        assert!(name.ends_with(".part"));
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn early_http_pause_preserves_total_through_checkpoint_and_restart() {
    let (dir, db_path) = temp_db_path("early_pause");
    let meta = HttpResumeMeta {
        etag: Some(String::from("\"early\"")),
        expected_total: Some(4096),
        ..HttpResumeMeta::default()
    };
    let id = {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let id = service
            .add_http_download("https://example.com/file.bin", None)
            .expect("add");
        service.start_download(id).expect("start");
        service.pause_download(id).expect("pause requested");
        assert!(service.apply_transfer_event(&TransferEvent::Paused {
            id,
            bytes_done: 512,
            resume_meta: meta.clone(),
            downloaded_delta: 512,
        }));
        service.save_resume_meta(id, &meta);
        service.persist_all();
        assert_eq!(service.last_storage_error(), None);
        id
    };
    {
        let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
        let dl = &reopened.list_downloads()[0];
        assert_eq!(dl.status(), DownloadStatus::Paused);
        assert_eq!(dl.bytes_done(), 512);
        assert_eq!(dl.bytes_total(), Some(4096));
        assert_eq!(reopened.load_resume_meta(id).expect("load"), Some(meta));
    }
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn missing_or_unsaved_http_totals_preserve_the_cached_size() {
    let (dir, db_path) = temp_db_path("resume_write");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let id = service
            .add_http_download("https://example.com/file.bin", None)
            .expect("add");
        let mut meta = HttpResumeMeta {
            expected_total: Some(1024),
            ..HttpResumeMeta::default()
        };
        service.save_resume_meta(id, &meta);
        service.save_resume_meta(id, &HttpResumeMeta::default());
        assert_eq!(service.last_storage_error(), None);
        assert_eq!(service.list_downloads()[0].bytes_total(), Some(1024));

        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER skip_meta BEFORE UPDATE OF etag ON downloads
             BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("create trigger");
        meta.expected_total = Some(2048);
        service.save_resume_meta(id, &meta);
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.list_downloads()[0].bytes_total(), Some(1024));
    }
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn resume_all_persists_overflow_and_rolls_back_a_rejected_requeue() {
    let (dir, db_path) = temp_db_path("resume_all");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        assert!(service.set_max_concurrent(1));
        let busy = service
            .add_download("busy", DownloadKind::Http)
            .expect("add");
        service.start_download(busy).expect("start");
        for name in ["overflow", "rejected"] {
            let id = service.add_download(name, DownloadKind::Http).expect("add");
            service.pause_download(id).expect("pause");
        }
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER fail_resume BEFORE UPDATE ON downloads
             WHEN OLD.name = 'rejected' AND NEW.status = 'Queued'
             BEGIN SELECT RAISE(ABORT, 'resume rejected'); END;",
        )
        .expect("create trigger");
        let mut app = DesktopApp::new(service);
        app.resume_all_paused();
        let snapshot = app.snapshot();
        assert_eq!(snapshot.counts.active, 1);
        assert_eq!(snapshot.counts.queued, 1);
        assert_eq!(snapshot.counts.paused, 1);
        assert!(snapshot.last_error.is_some());
    }
    let service = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    assert_eq!(service.list_downloads()[1].status(), DownloadStatus::Queued);
    assert_eq!(service.list_downloads()[2].status(), DownloadStatus::Paused);
    drop(service);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn crash_recovery_transitions_interrupted_downloading_task_to_paused() {
    let (dir, db_path) = temp_db_path("crash_recovery");

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        let id = service
            .add_http_download("https://example.com/large.bin", None)
            .expect("add");
        service.start_download(id).expect("start");
        assert_eq!(
            service.list_downloads()[0].status(),
            DownloadStatus::Downloading
        );
        // Drop without pausing or completing to simulate a sudden process crash.
    }

    {
        let store = SqliteStore::open(&db_path).expect("reopen after crash");
        assert_eq!(store.event_count("recovered").expect("count"), 1);

        let service = AppService::new(store);
        assert_eq!(service.list_downloads().len(), 1);
        assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_download_persists_deletion_across_restart() {
    let (dir, db_path) = temp_db_path("remove");

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        let id = service
            .add_download("arch.torrent", DownloadKind::Torrent)
            .expect("add");
        service
            .remove_download(id, RemoveMode::KeepFiles)
            .expect("remove");
    }

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(store.event_count("removed").expect("count"), 1);
        let service = AppService::new(store);
        assert!(service.list_downloads().is_empty());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reopening_migrated_database_is_idempotent() {
    let (dir, db_path) = temp_db_path("idempotent");

    for _ in 0..3 {
        let store = SqliteStore::open(&db_path).expect("open idempotent");
        drop(store);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persists_quota_usage_across_restarts_and_applies_migration_0002() {
    let (dir, db_path) = temp_db_path("quota");

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        let id = service
            .add_http_download("https://example.com/file.bin", None)
            .expect("add");
        service.start_download(id).expect("start");
        service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 500,
            bytes_total: Some(1000),
            speed_bytes_per_sec: 1000,
            downloaded_delta: 500,
            is_checking: false,
        }));
        service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: PathBuf::from("downloads/file.bin"),
            bytes_total: 1000,
            downloaded_delta: 500,
        });
        assert_eq!(service.quota().http_down_bytes, 1000);
    }

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        let mut service = AppService::new(store);
        assert_eq!(service.quota().http_down_bytes, 1000);
        assert_eq!(service.quota().total_bytes(), 1000);

        assert!(service.reset_quota());
        assert_eq!(service.quota().total_bytes(), 0);
    }

    {
        let store = SqliteStore::open(&db_path).expect("reopen after reset");
        let service = AppService::new(store);
        assert_eq!(service.quota().total_bytes(), 0);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_http_quota_checkpoints_progress_and_failure_once_across_restart() {
    let (dir, db_path) = temp_db_path("failed-http-quota");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let id = service
            .add_http_download("http://127.0.0.1/file", None)
            .expect("add");
        service.start_download(id).expect("start");
        assert!(
            service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 1024,
                bytes_total: Some(2048),
                speed_bytes_per_sec: 32,
                downloaded_delta: 32,
                is_checking: false,
            }))
        );
        let failure = TransferEvent::Failed {
            id,
            error: String::from("stream interrupted"),
            downloaded_delta: 8,
        };
        assert!(service.apply_transfer_event(&failure));
        assert!(!service.apply_transfer_event(&failure));
        assert_eq!(service.quota().http_down_bytes, 40);
        assert!(service.take_storage_error().is_none());
    }
    {
        let service = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
        assert_eq!(service.quota().http_down_bytes, 40);
        assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Failed);
        assert_eq!(service.list_downloads()[0].bytes_done(), 1024);
    }
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn persists_schedules_across_restarts_and_applies_migration_0003() {
    let (dir, db_path) = temp_db_path("schedules");

    let assigned_id = {
        let mut store = SqliteStore::open(&db_path).expect("open db");
        let rule = ScheduleRule {
            id: 0,
            name: String::from("Night Owl"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(23, 0).expect("time"),
            end: LocalTime::new(6, 0).expect("time"),
            action: ScheduleAction::Limited {
                download_bps: Some(1_048_576),
                upload_bps: Some(262_144),
            },
        };
        store.save_schedule(&rule).expect("save schedule")
    };

    {
        let mut store = SqliteStore::open(&db_path).expect("reopen db");
        let loaded = store.load_schedules().expect("load schedules");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, assigned_id);
        assert_eq!(loaded[0].name, "Night Owl");
        assert_eq!(loaded[0].start.minutes_since_midnight(), 23 * 60);
        assert_eq!(loaded[0].end.minutes_since_midnight(), 6 * 60);

        store.delete_schedule(assigned_id).expect("delete");
        assert!(store.load_schedules().expect("empty").is_empty());
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persists_torrent_selected_files_across_restart_and_applies_migration_0004() {
    let (dir, db_path) = temp_db_path("torrent-selection");

    let id = {
        let mut store = SqliteStore::open(&db_path).expect("open db");
        let id = store.next_id().expect("next id");
        let dl = Download::with_torrent_file_named(
            id,
            std::path::Path::new("/tmp/show.torrent"),
            Some("MyShow"),
        )
        .expect("torrent");
        store.save(dl).expect("save");
        store
            .save_torrent_selection(id, &[0, 2, 5])
            .expect("save selection");
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(
            store.load_torrent_selection(id).expect("load selection"),
            Some(vec![0, 2, 5])
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removing_torrent_cascades_torrent_selection_deletion() {
    let (dir, db_path) = temp_db_path("torrent-cascade");

    let id = {
        let mut store = SqliteStore::open(&db_path).expect("open db");
        let id = store.next_id().expect("next id");
        let dl = Download::with_torrent_file_named(
            id,
            std::path::Path::new("/tmp/show.torrent"),
            Some("MyShow"),
        )
        .expect("torrent");
        store.save(dl).expect("save");
        store
            .save_torrent_selection(id, &[0, 3])
            .expect("save selection");
        assert_eq!(
            store.load_torrent_selection(id).expect("load selection"),
            Some(vec![0, 3])
        );
        store.remove(id).expect("remove");
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(
            store.load_torrent_selection(id).expect("load selection"),
            None
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

fn torrent_import_task(store: &mut SqliteStore) -> Download {
    let id = store.next_id().expect("allocate id");
    let mut task =
        Download::with_torrent_file(id, std::path::Path::new("example.torrent")).unwrap();
    task.update_selected_progress(None, 8);
    task
}

const METAINFO: &[u8] =
    b"d4:infod6:lengthi8e4:name7:example12:piece lengthi16384e6:pieces20:01234567890123456789ee";

#[test]
fn prepared_torrent_commit_is_transactional_and_retries_the_same_owned_file() {
    use rustorrent::application::LocalFileCleaner;

    let (dir, db) = temp_db_path("prepared-import");
    let mut store = SqliteStore::open(&db).unwrap();
    let id = store.next_id().unwrap();
    let destination = store
        .torrent_import_destination(id)
        .expect("durable destination");
    std::fs::create_dir(destination.parent().unwrap()).unwrap();
    std::fs::write(&destination, METAINFO).unwrap();
    let stamp = LocalFileCleaner::file_identity(&destination, METAINFO.len() as u64)
        .unwrap()
        .unwrap();
    let mut download = Download::with_torrent_file(id, &destination).unwrap();
    download.update_selected_progress(None, 8);
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_prepared BEFORE INSERT ON torrent_selections
         BEGIN SELECT RAISE(ABORT, 'prepared import failed'); END;",
    )
    .unwrap();
    assert!(
        store
            .save_prepared_torrent_import(download.clone(), &[0], Some(&stamp))
            .is_err()
    );
    assert!(store.list().is_empty());
    assert_eq!(store.event_count("added").unwrap(), 0);
    assert_eq!(store.load_torrent_selection(id).unwrap(), None);
    assert_eq!(std::fs::read(&destination).unwrap(), METAINFO);
    raw.execute_batch("DROP TRIGGER reject_prepared;").unwrap();
    store
        .save_prepared_torrent_import(download, &[0], Some(&stamp))
        .unwrap();
    assert_eq!(store.list().len(), 1);
    assert_eq!(store.load_torrent_selection(id).unwrap(), Some(vec![0]));
    drop(raw);
    drop(store);
    let store = SqliteStore::open(&db).unwrap();
    store.validate_torrent_source(id, &destination).unwrap();
    assert_eq!(store.list()[0].source_url(), destination.to_str());
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn prepared_torrent_commit_rejects_missing_changed_and_external_ownership() {
    use rustorrent::application::LocalFileCleaner;

    let (dir, db) = temp_db_path("prepared-ownership");
    let mut store = SqliteStore::open(&db).unwrap();
    let id = store.next_id().unwrap();
    let destination = store.torrent_import_destination(id).unwrap();
    std::fs::create_dir(destination.parent().unwrap()).unwrap();
    std::fs::write(&destination, METAINFO).unwrap();
    let stamp = LocalFileCleaner::file_identity(&destination, METAINFO.len() as u64)
        .unwrap()
        .unwrap();
    let mut download = Download::with_torrent_file(id, &destination).unwrap();
    download.update_selected_progress(None, 8);
    assert!(
        store
            .save_prepared_torrent_import(download.clone(), &[0], None)
            .is_err()
    );
    let external = dir.join("external.torrent");
    std::fs::write(&external, METAINFO).unwrap();
    let mut external_download = Download::with_torrent_file(id, &external).unwrap();
    external_download.update_selected_progress(None, 8);
    assert!(
        store
            .save_prepared_torrent_import(external_download, &[0], Some(&stamp))
            .is_err()
    );
    std::fs::write(&destination, b"replacement").unwrap();
    assert!(
        store
            .save_prepared_torrent_import(download.clone(), &[0], Some(&stamp))
            .is_err()
    );
    assert_eq!(std::fs::read(&destination).unwrap(), b"replacement");
    std::fs::remove_file(&destination).unwrap();
    assert!(
        store
            .save_prepared_torrent_import(download, &[0], Some(&stamp))
            .is_err()
    );
    assert_eq!(std::fs::read(&external).unwrap(), METAINFO);
    assert!(store.list().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn torrent_import_preserves_sqlite_limit_and_rejects_larger_totals() {
    let (dir, db) = temp_db_path("import-size-bound");
    let mut store = SqliteStore::open(&db).unwrap();
    let mut task = torrent_import_task(&mut store);
    task.update_selected_progress(None, u64::MAX);
    assert!(store.save_torrent_import(task, METAINFO, &[0]).is_err());
    assert!(store.list().is_empty());
    assert_eq!(std::fs::read_dir(dir.join("torrents")).unwrap().count(), 0);

    let mut task = torrent_import_task(&mut store);
    let id = task.id();
    task.update_selected_progress(None, i64::MAX as u64);
    store.save_torrent_import(task, METAINFO, &[0]).unwrap();
    store
        .get_mut(id)
        .unwrap()
        .update_selected_progress(None, i64::MAX as u64 + 1);
    assert!(store.persist(id).is_err());
    drop(store);
    let store = SqliteStore::open(&db).unwrap();
    assert_eq!(store.list()[0].bytes_total(), Some(i64::MAX as u64));
    drop(store);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_import_rolls_back_new_copy_and_task_on_selection_failure() {
    let (dir, db) = temp_db_path("import-rollback");
    let mut store = SqliteStore::open(&db).unwrap();
    let task = torrent_import_task(&mut store);
    let raw = rusqlite::Connection::open(&db).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER reject_selection BEFORE INSERT ON torrent_selections
         BEGIN SELECT RAISE(ABORT, 'selection failed'); END;",
    )
    .unwrap();
    let error = store.save_torrent_import(task, METAINFO, &[0]).unwrap_err();
    assert!(error.contains("selection failed"), "{error}");
    assert!(store.list().is_empty());
    assert_eq!(store.event_count("added").unwrap(), 0);
    assert_eq!(std::fs::read_dir(dir.join("torrents")).unwrap().count(), 0);
    drop(raw);
    drop(store);
    assert!(SqliteStore::open(&db).unwrap().list().is_empty());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_removal_reports_all_cleanup_errors_after_commit() {
    for obstruct_cache in [false, true] {
        let (dir, db) = temp_db_path("removal-warning");
        let mut store = SqliteStore::open(&db).unwrap();
        let task = torrent_import_task(&mut store);
        let id = task.id();
        store.save_torrent_import(task, METAINFO, &[0]).unwrap();
        let cache = dir.join("torrents");
        let file = format!("{}.torrent", id.as_u64());
        if obstruct_cache {
            std::fs::rename(&cache, dir.join("moved")).unwrap();
            std::fs::write(&cache, b"unrelated").unwrap();
        }
        std::fs::write(dir.join("secrets.json"), b"invalid JSON").unwrap();

        assert_eq!(store.remove(id).unwrap().unwrap().id(), id);
        assert!(store.list().is_empty());
        assert_eq!(store.event_count("removed").unwrap(), 1);
        let warning = store.take_removal_warning().expect("cleanup warning");
        assert!(warning.contains("Cannot remove credentials"), "{warning}");
        assert_eq!(
            warning.contains("torrent cache"),
            obstruct_cache,
            "{warning}"
        );
        assert_eq!(store.take_removal_warning(), None);
        if obstruct_cache {
            assert_eq!(
                std::fs::read(dir.join("moved").join(file)).unwrap(),
                METAINFO
            );
        } else {
            assert!(!cache.join(file).exists());
        }
        drop(store);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[test]
fn torrent_import_preserves_conflicting_replaced_and_legacy_files() {
    let (dir, db) = temp_db_path("import-ownership");
    let mut store = SqliteStore::open(&db).unwrap();
    let task = torrent_import_task(&mut store);
    let cache = dir.join("torrents");
    std::fs::create_dir(&cache).unwrap();
    let existing = cache.join(format!("{}.torrent", task.id().as_u64()));
    std::fs::write(&existing, b"unrelated").unwrap();
    assert!(store.save_torrent_import(task, METAINFO, &[0]).is_err());
    assert!(store.list().is_empty());
    assert_eq!(std::fs::read(&existing).unwrap(), b"unrelated");

    let task = torrent_import_task(&mut store);
    let id = task.id();
    store.save_torrent_import(task, METAINFO, &[0]).unwrap();
    let managed = cache.join(format!("{}.torrent", id.as_u64()));
    store.validate_torrent_source(id, &managed).expect("owned");
    assert!(store.validate_torrent_source(id, &existing).is_err());
    std::fs::write(&managed, b"replacement").unwrap();
    assert!(store.validate_torrent_source(id, &managed).is_err());
    store.remove(id).expect("remove task");
    assert_eq!(store.take_removal_warning(), None);
    assert_eq!(std::fs::read(&managed).unwrap(), b"replacement");

    let legacy_id = store.next_id().unwrap();
    let legacy_path = cache.join(format!("{}.torrent", legacy_id.as_u64()));
    std::fs::write(&legacy_path, METAINFO).unwrap();
    store
        .save(Download::with_torrent_file(legacy_id, &legacy_path).unwrap())
        .unwrap();
    store.save_torrent_selection(legacy_id, &[0]).unwrap();
    store
        .validate_torrent_source(legacy_id, &legacy_path)
        .expect("legacy");
    store.remove(legacy_id).expect("remove legacy task");
    assert_eq!(std::fs::read(&legacy_path).unwrap(), METAINFO);
    drop(store);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[cfg(unix)]
#[test]
fn torrent_import_uses_private_modes_and_refuses_linked_directories() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let (dir, db) = temp_db_path("import-private");
    let mut store = SqliteStore::open(&db).unwrap();
    let task = torrent_import_task(&mut store);
    let id = task.id();
    store.save_torrent_import(task, METAINFO, &[0]).unwrap();
    let cache = dir.join("torrents");
    let file = format!("{}.torrent", id.as_u64());
    assert_eq!(
        std::fs::metadata(&cache).unwrap().permissions().mode() & 0o077,
        0
    );
    assert_eq!(
        std::fs::metadata(cache.join(&file))
            .unwrap()
            .permissions()
            .mode()
            & 0o077,
        0
    );
    let moved = dir.join("moved");
    std::fs::rename(&cache, &moved).unwrap();
    symlink(&moved, &cache).unwrap();
    assert!(
        store
            .validate_torrent_source(id, &cache.join(&file))
            .is_err()
    );
    let other_task = torrent_import_task(&mut store);
    assert!(
        store
            .save_torrent_import(other_task, METAINFO, &[0])
            .is_err()
    );
    store.remove(id).expect("remove task");
    assert_eq!(std::fs::read(moved.join(file)).unwrap(), METAINFO);
    drop(store);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn persist_all_and_reopen_restores_exact_progress_percentage_and_checking_recovery() {
    let (dir, db_path) = temp_db_path("persist-all-progress");

    let id = {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        let id = service
            .add_torrent_file_download(std::path::Path::new("/tmp/movie.torrent"))
            .expect("add torrent");
        service.start_download(id).expect("start");
        service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 750_000,
            bytes_total: Some(1_000_000),
            speed_bytes_per_sec: 0,
            downloaded_delta: 0,
            is_checking: true,
        }));
        service.persist_all();
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        let service = AppService::new(store);
        let dl = service
            .list_downloads()
            .iter()
            .find(|d| d.id() == id)
            .expect("task present");
        assert_eq!(dl.status(), DownloadStatus::Paused);
        assert_eq!(dl.bytes_done(), 750_000);
        assert_eq!(dl.bytes_total(), Some(1_000_000));
        assert!((dl.progress_fraction().expect("fraction") - 0.75).abs() < 0.001);
        assert_eq!(service.quota().total_bytes(), 0);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Reads the SQLite main file plus any `-wal` sidecar so nothing escapes the assertion.
fn db_bytes_with_wal(db_path: &PathBuf) -> Vec<u8> {
    let mut bytes = std::fs::read(db_path).unwrap_or_default();
    let mut wal = db_path.clone().into_os_string();
    wal.push("-wal");
    if let Ok(extra) = std::fs::read(PathBuf::from(wal)) {
        bytes.extend_from_slice(&extra);
    }
    bytes
}

/// Signed source URLs and magnet tracker passkeys must not be written to SQLite in plaintext
/// (issue #31); the raw values move to the owner-only credential store instead.
#[test]
fn source_url_secrets_are_redacted_in_sqlite_and_kept_in_credential_store() {
    let (dir, db_path) = temp_db_path("redact_source");
    let secret = "s3cr3t-passkey-9f2a";
    let signed = format!("https://cdn.example.test/movie.mkv?token={secret}&expires=9999999999");
    let magnet = format!(
        "magnet:?xt=urn:btih:0123456789abcdef&tr=https://tracker.example.test/announce?passkey={secret}"
    );

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        service.add_http_download(&signed, None).expect("add http");
        service.add_magnet_download(&magnet).expect("add magnet");
        service.persist_all();
    }

    let db_bytes = db_bytes_with_wal(&db_path);
    assert!(
        !bytes_contain(&db_bytes, secret.as_bytes()),
        "plaintext secret leaked into the SQLite database"
    );

    let secrets =
        std::fs::read_to_string(db_path.with_file_name("secrets.json")).expect("credential file");
    assert!(
        secrets.contains(secret),
        "the raw secret must be retained in the credential store for resume"
    );

    let store = SqliteStore::open(&db_path).expect("reopen db");
    let service = AppService::new(store);
    let rehydrated = service
        .list_downloads()
        .iter()
        .any(|d| d.source_url().is_some_and(|u| u.contains(secret)));
    assert!(
        rehydrated,
        "reopening must re-hydrate the raw source URL so authenticated downloads still resume"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The TMDB API token must not live in plaintext SQLite (issue #29).
#[test]
fn tmdb_token_is_not_persisted_in_sqlite_plaintext() {
    let (dir, db_path) = temp_db_path("tmdb_token");
    let token = "tmdb-secret-token-4b7c";

    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        service
            .set_tmdb_token(Some(token.to_string()))
            .expect("save tmdb token");
    }

    let db_bytes = db_bytes_with_wal(&db_path);
    assert!(
        !bytes_contain(&db_bytes, token.as_bytes()),
        "TMDB token leaked into the SQLite database"
    );

    let secrets =
        std::fs::read_to_string(db_path.with_file_name("secrets.json")).expect("credential file");
    assert!(
        secrets.contains(token),
        "TMDB token must be stored in the credential file"
    );

    let store = SqliteStore::open(&db_path).expect("reopen db");
    let service = AppService::new(store);
    assert_eq!(service.tmdb_token(), Some(token));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sqlite_write_failures_are_surfaced_and_memory_stays_consistent() {
    use rustorrent::application::AppError;
    use rustorrent::domain::network::{ConnectionConfig, NetworkPolicy};

    let (dir, db_path) = temp_db_path("write_errors");
    let store = SqliteStore::open(&db_path).expect("open db");
    let mut service = AppService::new(store);
    let existing_id = service
        .add_http_download("https://example.com/ok.bin", None)
        .expect("initial insert");

    // Inject deterministic SQLite failures on the same DB using triggers (works on all OS/users).
    let raw = rusqlite::Connection::open(&db_path).expect("raw open");
    raw.execute_batch(
        "CREATE TRIGGER fail_insert BEFORE INSERT ON downloads
         BEGIN SELECT RAISE(ABORT, 'disk full insert'); END;
         CREATE TRIGGER fail_update BEFORE UPDATE ON downloads
         BEGIN SELECT RAISE(ABORT, 'disk full update'); END;
         CREATE TRIGGER fail_delete BEFORE DELETE ON downloads
         BEGIN SELECT RAISE(ABORT, 'disk full delete'); END;
         CREATE TRIGGER fail_settings BEFORE INSERT ON settings
         BEGIN SELECT RAISE(ABORT, 'disk full settings'); END;",
    )
    .expect("create triggers");

    // Failed insert must return Storage error and must not leave a phantom item in memory.
    let err = service
        .add_http_download("https://example.com/nope.bin", None)
        .expect_err("insert must fail");
    assert!(matches!(err, AppError::Storage(_)), "got {err:?}");
    assert_eq!(service.list_downloads().len(), 1);

    // Failed status/priority updates must return Storage error and roll back memory.
    let err = service
        .start_download(existing_id)
        .expect_err("update must fail");
    assert!(matches!(err, AppError::Storage(_)), "got {err:?}");
    assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Queued);
    let err = service
        .set_priority(existing_id, Priority::High)
        .expect_err("priority update must fail");
    assert!(matches!(err, AppError::Storage(_)), "got {err:?}");
    assert_eq!(service.list_downloads()[0].priority(), Priority::Normal);

    service.save_resume_meta(
        existing_id,
        &HttpResumeMeta {
            expected_total: Some(4096),
            ..HttpResumeMeta::default()
        },
    );
    assert!(service.take_storage_error().is_some());
    assert_eq!(service.list_downloads()[0].bytes_total(), None);

    // Failed delete must return Storage error and retain the task in memory.
    let err = service
        .remove_download(existing_id, RemoveMode::KeepFiles)
        .expect_err("delete must fail");
    assert!(matches!(err, AppError::Storage(_)), "got {err:?}");
    assert_eq!(service.list_downloads().len(), 1);

    // Failed settings writes must return Err and leave in-memory policies unchanged.
    assert!(
        service
            .set_network_policy(NetworkPolicy {
                kill_switch_enabled: true,
                ..NetworkPolicy::default()
            })
            .is_err()
    );
    assert!(!service.network_policy().kill_switch_enabled);
    assert!(
        service
            .set_connection_config(ConnectionConfig {
                http_connections: 8,
                ..ConnectionConfig::default()
            })
            .is_err()
    );
    assert_eq!(
        service.connection_config().http_connections,
        ConnectionConfig::default().http_connections
    );

    // Corrupt torrent selection JSON must surface an error instead of returning None.
    raw.execute(
        "INSERT INTO torrent_selections (download_id, selected_indices) VALUES (?1, 'not-json')",
        rusqlite::params![existing_id.as_u64() as i64],
    )
    .expect("inject corrupt json");
    assert!(service.load_torrent_selection(existing_id).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn two_open_stores_allocate_unique_download_ids() {
    let (dir, db_path) = temp_db_path("multi_connection_ids");
    // Ensure schema exists before opening both handles, mirroring two long-lived processes.
    drop(SqliteStore::open(&db_path).expect("initial open"));

    let mut first = SqliteStore::open(&db_path).expect("open first");
    let mut second = SqliteStore::open(&db_path).expect("open second");

    let mut ids = Vec::new();
    for index in 0..5 {
        let a = first.next_id().expect("first id");
        let b = second.next_id().expect("second id");
        assert_ne!(a, b, "two open stores must never allocate the same ID");
        first
            .save(Download::new(a, format!("first-{index}.bin"), DownloadKind::Http).expect("dl"))
            .expect("save first");
        second
            .save(Download::new(b, format!("second-{index}.bin"), DownloadKind::Http).expect("dl"))
            .expect("save second");
        ids.push(a.as_u64());
        ids.push(b.as_u64());
    }

    let unique: std::collections::HashSet<u64> = ids.iter().copied().collect();
    assert_eq!(unique.len(), ids.len(), "all allocated IDs must be unique");
    assert_eq!(first.list().len(), 5);
    assert_eq!(second.list().len(), 5);

    // Reopening must keep counting above the persisted IDs rather than rewinding the sequence.
    let max_saved = *ids.iter().max().expect("max id");
    let mut reopened = SqliteStore::open(&db_path).expect("reopen");
    assert_eq!(reopened.list().len(), 10);
    let next = reopened.next_id().expect("next id");
    assert!(
        next.as_u64() > max_saved,
        "next id {next:?} must exceed {max_saved}"
    );
    reopened
        .save(Download::new(next, "after-reopen.bin", DownloadKind::Http).expect("dl"))
        .expect("save after reopen");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn concurrent_opens_apply_each_migration_exactly_once() {
    let (dir, db_path) = temp_db_path("migration_race");
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let path = db_path.clone();
            std::thread::spawn(move || SqliteStore::open(&path).map(|_| ()))
        })
        .collect();

    for handle in handles {
        let result = handle.join().expect("thread join");
        result.expect("concurrent open should wait for the migration lock and succeed");
    }

    let conn = rusqlite::Connection::open(&db_path).expect("raw open");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("read journal mode");
    assert_eq!(journal_mode, "wal");
    let versions: Vec<i64> = {
        let mut stmt = conn
            .prepare("SELECT version FROM schema_migrations ORDER BY version ASC")
            .expect("prepare");
        let rows = stmt.query_map([], |row| row.get(0)).expect("query");
        rows.map(|row| row.expect("row")).collect()
    };
    assert_eq!(versions, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    let sequence_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM download_id_sequence", [], |row| {
            row.get(0)
        })
        .expect("count sequence rows");
    assert_eq!(
        sequence_rows, 1,
        "migration 0006 must seed exactly one sequence row"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_primary_key_save_fails_without_polluting_memory() {
    let (dir, db_path) = temp_db_path("dup_pk");
    let mut store = SqliteStore::open(&db_path).expect("open db");
    let id = store.next_id().expect("next id");
    let first = Download::new(id, "first.bin", DownloadKind::Http).expect("dl");
    let dup = Download::new(id, "duplicate.bin", DownloadKind::Http).expect("dl");
    store.save(first).expect("save first");
    assert!(store.save(dup).is_err());
    assert_eq!(store.list().len(), 1);
    assert_eq!(store.list()[0].name(), "first.bin");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persists_uploaded_bytes_in_quota_across_restarts() {
    let (dir, db_path) = temp_db_path("quota_upload");
    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        service.record_upload_bytes(DownloadKind::Torrent, 2_048);
        service.record_upload_bytes(DownloadKind::Http, 512);
        assert_eq!(service.quota().torrent_up_bytes, 2_048);
        assert_eq!(service.quota().http_up_bytes, 512);
    }

    let reopened = SqliteStore::open(&db_path).expect("reopen db");
    let service = AppService::new(reopened);
    assert_eq!(service.quota().torrent_up_bytes, 2_048);
    assert_eq!(service.quota().http_up_bytes, 512);
    assert_eq!(service.quota().total_bytes(), 2_560);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persists_quota_queue_seeding_and_ui_preferences_across_restarts() {
    use rustorrent::application::UiPreferences;
    use rustorrent::domain::quota::QuotaPolicy;
    use rustorrent::domain::schedule::SeedingPolicy;

    let (dir, db_path) = temp_db_path("policies_and_ui_prefs");
    {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        assert!(service.set_quota_policy(QuotaPolicy {
            monthly_limit_bytes: Some(50 * 1024 * 1024 * 1024),
            warning_percent: 75,
            auto_pause_on_limit: false,
        }));
        assert!(service.set_max_concurrent(7));
        assert!(service.set_seeding_policy(SeedingPolicy::StopOnCompletion));
        assert!(service.set_ui_preferences(UiPreferences {
            theme: String::from("light"),
            save_dir: Some(String::from("/tmp/my-downloads")),
            auto_fetch_artwork: false,
            download_limit_bps: Some(2_000_000),
            upload_limit_bps: Some(500_000),
        }));
    }

    {
        let reopened = SqliteStore::open(&db_path).expect("reopen db");
        let mut service = AppService::new(reopened);
        assert_eq!(
            service.quota_policy(),
            &QuotaPolicy {
                monthly_limit_bytes: Some(50 * 1024 * 1024 * 1024),
                warning_percent: 75,
                auto_pause_on_limit: false,
            }
        );
        assert_eq!(service.queue_policy().max_concurrent(), 7);
        assert_eq!(service.seeding_policy(), SeedingPolicy::StopOnCompletion);
        assert_eq!(
            service.ui_preferences(),
            &UiPreferences {
                theme: String::from("light"),
                save_dir: Some(String::from("/tmp/my-downloads")),
                auto_fetch_artwork: false,
                download_limit_bps: Some(2_000_000),
                upload_limit_bps: Some(500_000),
            }
        );

        // Clearing optional limits back to None and clamping max_concurrent must persist too.
        assert!(service.set_quota_policy(QuotaPolicy {
            monthly_limit_bytes: None,
            warning_percent: 90,
            auto_pause_on_limit: true,
        }));
        assert!(service.set_max_concurrent(0));
        assert!(service.set_ui_preferences(UiPreferences {
            theme: String::from("dark"),
            save_dir: None,
            auto_fetch_artwork: true,
            download_limit_bps: None,
            upload_limit_bps: None,
        }));
    }

    let reopened = SqliteStore::open(&db_path).expect("reopen db again");
    let service = AppService::new(reopened);
    assert_eq!(service.quota_policy().monthly_limit_bytes, None);
    assert_eq!(service.quota_policy().warning_percent, 90);
    assert!(service.quota_policy().auto_pause_on_limit);
    assert_eq!(service.queue_policy().max_concurrent(), 1);
    assert_eq!(service.ui_preferences().theme, "dark");
    assert_eq!(service.ui_preferences().save_dir, None);
    assert!(service.ui_preferences().auto_fetch_artwork);
    assert_eq!(service.ui_preferences().download_limit_bps, None);
    assert_eq!(service.ui_preferences().upload_limit_bps, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_policy_writes_leave_active_policies_unchanged() {
    use rustorrent::domain::quota::QuotaPolicy;
    use rustorrent::domain::schedule::SeedingPolicy;

    let (dir, db_path) = temp_db_path("failed_policy_writes");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let original_quota = service.quota_policy().clone();
        let original_queue = service.queue_policy();
        let original_seeding = service.seeding_policy();
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER fail_settings BEFORE INSERT ON settings
             BEGIN SELECT RAISE(ABORT, 'policy rejected'); END;",
        )
        .expect("create trigger");
        assert!(!service.set_quota_policy(QuotaPolicy {
            monthly_limit_bytes: Some(50),
            ..QuotaPolicy::default()
        }));
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.quota_policy(), &original_quota);
        assert!(!service.set_max_concurrent(1));
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.queue_policy(), original_queue);
        assert!(!service.set_seeding_policy(SeedingPolicy::StopOnCompletion));
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.seeding_policy(), original_seeding);
    }
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn ignored_setting_write_rolls_back_the_whole_transaction() {
    use rustorrent::application::UiPreferences;

    let (dir, db_path) = temp_db_path("ignored_setting");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER skip_save_dir BEFORE INSERT ON settings
             WHEN NEW.key = 'ui.save_dir' BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("create trigger");
        assert!(!service.set_ui_preferences(UiPreferences {
            theme: String::from("light"),
            save_dir: Some(String::from("other")),
            ..UiPreferences::default()
        }));
        let error = service.take_storage_error().expect("error");
        assert!(error.contains("ui.save_dir"));
        assert_eq!(service.ui_preferences(), &UiPreferences::default());
    }
    let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    assert_eq!(reopened.ui_preferences(), &UiPreferences::default());
    drop(reopened);
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn failed_quota_reset_preserves_accounted_bytes_on_retry() {
    let (dir, db_path) = temp_db_path("failed_reset");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        service.record_upload_bytes(DownloadKind::Torrent, 500);
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER fail_reset BEFORE INSERT ON quota_usage
             BEGIN SELECT RAISE(ABORT, 'reset rejected'); END;",
        )
        .expect("create trigger");
        assert!(!service.reset_quota());
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.quota().total_bytes(), 500);
        raw.execute_batch("DROP TRIGGER fail_reset")
            .expect("allow writes");
        raw.execute_batch(
            "CREATE TRIGGER skip_reset BEFORE INSERT ON quota_usage
             WHEN NEW.torrent_up_bytes = 0 BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("ignore reset");
        assert!(!service.reset_quota());
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.quota().total_bytes(), 500);
        service.record_upload_bytes(DownloadKind::Torrent, 1);
    }
    let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    assert_eq!(reopened.quota().total_bytes(), 501);
    drop(reopened);
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn maximum_queue_concurrency_matches_after_restart() {
    let (dir, db_path) = temp_db_path("queue_limit");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        assert!(service.set_max_concurrent(usize::MAX));
        assert_eq!(service.queue_policy().max_concurrent(), 16);
    }
    let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    assert_eq!(reopened.queue_policy().max_concurrent(), 16);
    drop(reopened);
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn failed_ui_preferences_write_preserves_all_settings_in_memory_and_on_restart() {
    use rustorrent::application::UiPreferences;

    let (dir, db_path) = temp_db_path("failed_preferences");
    let saved = UiPreferences {
        theme: String::from("light"),
        save_dir: Some(String::from("downloads")),
        auto_fetch_artwork: false,
        download_limit_bps: Some(1_000),
        upload_limit_bps: Some(500),
    };
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        assert!(service.set_ui_preferences(saved.clone()));
        assert_eq!(service.last_storage_error(), None);
        // Fail on the last key so the transaction has to roll back earlier changes.
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER fail_preferences BEFORE INSERT ON settings
             WHEN NEW.key = 'ui.upload_limit_bps'
             BEGIN SELECT RAISE(ABORT, 'preferences rejected'); END;",
        )
        .expect("create trigger");
        assert!(!service.set_ui_preferences(UiPreferences::default()));
        let error = service.take_storage_error().expect("error");
        assert!(error.contains("preferences rejected"), "{error}");
        assert_eq!(service.ui_preferences(), &saved);

        let mut app = DesktopApp::new(service);
        for command in [
            r#"{"cmd":"toggle_theme"}"#,
            r#"{"cmd":"set_save_dir","path":"other"}"#,
            r#"{"cmd":"set_auto_fetch_artwork","enabled":true}"#,
            r#"{"cmd":"set_rate_limit","bytes_per_sec":100}"#,
            r#"{"cmd":"set_upload_limit","bytes_per_sec":200}"#,
        ] {
            app.handle_ipc_json(command);
            let snapshot = app.snapshot();
            let error = snapshot.last_error.expect("visible write failure");
            assert!(error.contains("preferences rejected"), "{command}: {error}");
            assert_eq!(snapshot.theme, saved.theme);
            assert_eq!(Some(snapshot.save_dir.as_str()), saved.save_dir.as_deref());
            assert_eq!(snapshot.auto_fetch_artwork, saved.auto_fetch_artwork);
            assert_eq!(snapshot.rate_limit_bps, saved.download_limit_bps);
            assert_eq!(snapshot.upload_limit_bps, saved.upload_limit_bps);
        }
    }
    let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    assert_eq!(reopened.ui_preferences(), &saved);
    drop(reopened);
    std::fs::remove_dir_all(dir).expect("clean up db");
}

fn evening_pause(id: u64) -> ScheduleRule {
    ScheduleRule {
        id,
        name: String::from("Evening Peak"),
        enabled: true,
        weekdays_mask: ALL_WEEKDAYS,
        start: LocalTime::new(19, 0).expect("time"),
        end: LocalTime::new(23, 0).expect("time"),
        action: ScheduleAction::Pause,
    }
}

#[test]
fn failed_schedule_insert_does_not_leave_a_rule_or_collide_with_retry() {
    let (dir, db_path) = temp_db_path("failed_schedule_insert");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON schedules
             BEGIN SELECT RAISE(ABORT, 'insert rejected'); END;",
        )
        .expect("create trigger");
        let failed_id = service.add_schedule(evening_pause(0));
        let error = service.take_storage_error().expect("error");
        assert!(error.contains("insert rejected"), "{error}");
        assert!(service.schedules().is_empty());
        assert_eq!(failed_id, 0);

        raw.execute_batch("DROP TRIGGER fail_insert")
            .expect("allow insert");
        let id = service.add_schedule(evening_pause(0));
        assert!(id > 0);
        assert_eq!(service.schedules(), &[evening_pause(id)]);
        assert_eq!(service.last_storage_error(), None);
    }
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn failed_schedule_edits_preserve_the_saved_rule_and_surface_each_error() {
    let (dir, db_path) = temp_db_path("failed_schedule_edits");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let id = service.add_schedule(evening_pause(0));
        assert!(id > 0);
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER fail_insert BEFORE INSERT ON schedules
             BEGIN SELECT RAISE(ABORT, 'insert rejected'); END;
             CREATE TRIGGER fail_update BEFORE UPDATE ON schedules
             BEGIN SELECT RAISE(ABORT, 'toggle rejected'); END;
             CREATE TRIGGER fail_delete BEFORE DELETE ON schedules
             BEGIN SELECT RAISE(ABORT, 'delete rejected'); END;",
        )
        .expect("create triggers");
        assert!(!service.toggle_schedule(id));
        let error = service.take_storage_error().expect("error");
        assert!(error.contains("toggle rejected"), "{error}");
        assert!(service.schedules()[0].enabled);
        assert!(!service.remove_schedule(id));
        let error = service.take_storage_error().expect("error");
        assert!(error.contains("delete rejected"), "{error}");
        assert_eq!(service.schedules(), &[evening_pause(id)]);

        let mut app = DesktopApp::new(service);
        let saved = app.snapshot().schedules;
        assert_eq!(saved.len(), 1);
        assert!(saved[0].enabled);
        let add = r#"{"cmd":"add_schedule_preset","preset":"work_hours"}"#;
        let toggle = format!(r#"{{"cmd":"toggle_schedule","id":{id}}}"#);
        let remove = format!(r#"{{"cmd":"remove_schedule","id":{id}}}"#);
        for (command, expected) in [
            (add, "insert rejected"),
            (toggle.as_str(), "toggle rejected"),
            (remove.as_str(), "delete rejected"),
        ] {
            app.handle_ipc_json(command);
            let snapshot = app.snapshot();
            let error = snapshot.last_error.expect("visible write failure");
            assert!(error.contains(expected), "{command}: {error}");
            assert_eq!(snapshot.schedules, saved);
        }
    }
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn ignored_schedule_writes_cannot_reuse_an_id_or_change_an_existing_rule() {
    let (dir, db_path) = temp_db_path("ignored_schedule_writes");
    {
        let mut service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let id = service.add_schedule(evening_pause(0));
        let raw = rusqlite::Connection::open(&db_path).expect("raw open");
        raw.execute_batch(
            "CREATE TRIGGER skip_insert BEFORE INSERT ON schedules BEGIN SELECT RAISE(IGNORE); END;
             CREATE TRIGGER skip_update BEFORE UPDATE ON schedules BEGIN SELECT RAISE(IGNORE); END;
             CREATE TRIGGER skip_delete BEFORE DELETE ON schedules BEGIN SELECT RAISE(IGNORE); END;",
        )
        .expect("create triggers");
        assert_eq!(service.add_schedule(evening_pause(0)), 0);
        assert!(service.take_storage_error().is_some());
        assert!(!service.toggle_schedule(id));
        assert!(service.take_storage_error().is_some());
        assert!(!service.remove_schedule(id));
        assert!(service.take_storage_error().is_some());
        assert_eq!(service.schedules(), &[evening_pause(id)]);
    }
    std::fs::remove_dir_all(dir).expect("clean up db");
}

#[test]
fn app_service_persists_schedules_add_toggle_remove_across_restarts() {
    let (dir, db_path) = temp_db_path("service_schedules");
    let (id1, id2) = {
        let store = SqliteStore::open(&db_path).expect("open db");
        let mut service = AppService::new(store);
        let id1 = service.add_schedule(ScheduleRule {
            id: 0,
            name: String::from("Night Owl"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(23, 0).expect("time"),
            end: LocalTime::new(6, 0).expect("time"),
            action: ScheduleAction::Allow,
        });
        let id2 = service.add_schedule(evening_pause(0));
        assert!(service.toggle_schedule(id1));
        (id1, id2)
    };

    {
        let reopened = SqliteStore::open(&db_path).expect("reopen db");
        let mut service = AppService::new(reopened);
        assert_eq!(service.schedules().len(), 2);
        let s1 = service
            .schedules()
            .iter()
            .find(|r| r.id == id1)
            .expect("rule 1");
        assert!(!s1.enabled);
        assert_eq!(s1.name, "Night Owl");
        assert!(service.remove_schedule(id2));
        assert_eq!(service.schedules().len(), 1);
    }

    let final_store = SqliteStore::open(&db_path).expect("reopen db again");
    let service = AppService::new(final_store);
    assert_eq!(service.schedules().len(), 1);
    assert_eq!(service.schedules()[0].id, id1);
    assert!(!service.schedules()[0].enabled);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_output_cleanup_after_restart_preserves_collisions_and_changed_directory() {
    let (dir, db) = temp_db_path("output");
    let other = dir.join("other");
    std::fs::create_dir_all(&other).expect("mkdir");
    let original = dir.join("sample.bin");
    let tracked = dir.join("sample (1).bin");
    let unrelated = other.join("sample.bin");
    for file in [&original, &tracked, &unrelated] {
        std::fs::write(file, b"data").expect("fixture");
    }
    let id = {
        let mut app = AppService::new(SqliteStore::open(&db).expect("open"));
        let id = app
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        app.start_download(id).expect("start");
        assert!(
            app.apply_transfer_event(&TransferEvent::Completed {
                id,
                http_file_identity: rustorrent::application::LocalFileCleaner::file_identity(
                    &tracked, 4
                )
                .expect("fixture identity"),
                final_path: tracked.clone(),
                bytes_total: 4,
                downloaded_delta: 4,
            })
        );
        id
    };
    let mut app = AppService::new(SqliteStore::open(&db).expect("reopen"));
    app.remove_download_in_dir(id, RemoveMode::DeleteFiles, &other)
        .expect("delete");
    assert!(!tracked.exists());
    for file in [original, unrelated] {
        assert_eq!(std::fs::read(file).expect("original"), b"data");
    }
    drop(app);
    std::fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn http_output_cleanup_refuses_legacy_completion_without_a_verified_path() {
    let (dir, db) = temp_db_path("output-legacy");
    let id = {
        let mut app = AppService::new(SqliteStore::open(&db).expect("open"));
        app.add_http_download("https://example.com/sample.bin", None)
            .expect("add")
    };
    let original = dir.join("sample.bin");
    std::fs::write(&original, b"keep").expect("fixture");
    rusqlite::Connection::open(&db)
        .expect("raw open")
        .execute("UPDATE downloads SET status = 'Completed'", [])
        .expect("legacy row");
    let mut app = AppService::new(SqliteStore::open(&db).expect("reopen"));
    assert!(matches!(
        app.remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir),
        Err(rustorrent::application::AppError::Cleanup(_))
    ));
    assert_eq!(std::fs::read(original).expect("read"), b"keep");
    app.remove_download(id, RemoveMode::KeepFiles)
        .expect("keep");
    drop(app);
    std::fs::remove_dir_all(dir).expect("remove fixture");
}

#[test]
fn http_output_preserves_a_different_file_at_the_same_path_after_restart() {
    let (dir, db) = temp_db_path("replacement");
    let path = dir.join("sample.bin");
    let id = {
        let mut app = AppService::new(SqliteStore::open(&db).expect("open"));
        let id = app
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        app.start_download(id).expect("start");
        std::fs::write(&path, b"old").expect("original");
        assert!(
            app.apply_transfer_event(&TransferEvent::Completed {
                id,
                http_file_identity: rustorrent::application::LocalFileCleaner::file_identity(
                    &path, 3
                )
                .expect("fixture identity"),
                final_path: path.clone(),
                bytes_total: 3,
                downloaded_delta: 3,
            })
        );
        id
    };
    std::fs::rename(&path, dir.join("moved")).expect("move");
    std::fs::write(&path, b"new").expect("replacement");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("open")
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800))
        .expect("fixed timestamp");
    let mut app = AppService::new(SqliteStore::open(&db).expect("reopen"));
    assert!(matches!(
        app.remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir),
        Err(rustorrent::application::AppError::Cleanup(_))
    ));
    assert_eq!(std::fs::read(path).expect("replacement survives"), b"new");
    app.remove_download(id, RemoveMode::KeepFiles)
        .expect("keep");
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}
