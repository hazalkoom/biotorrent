//! Integration tests for SQLite persistence, migrations, and crash recovery.

use std::path::PathBuf;

use rustorrent::adapters::http::{HttpResumeMeta, TransferEvent, TransferProgress};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, DownloadStore, RemoveMode};
use rustorrent::domain::{Download, DownloadKind, DownloadStatus, Priority};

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
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(store.get_setting("theme").as_deref(), Some("light"));

        let service = AppService::new(store);
        assert_eq!(service.list_downloads().len(), 1);
        let dl = &service.list_downloads()[0];
        assert_eq!(dl.id(), saved_id);
        assert_eq!(dl.name(), "debian.iso");
        assert_eq!(dl.priority(), Priority::High);
        assert_eq!(dl.status(), DownloadStatus::Queued);

        let meta = service.load_resume_meta(saved_id).expect("resume meta");
        assert_eq!(meta.etag.as_deref(), Some("\"abc123\""));
        assert_eq!(meta.expected_total, Some(4096));
    }

    let _ = std::fs::remove_dir_all(&dir);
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

        service.reset_quota();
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
fn persists_schedules_across_restarts_and_applies_migration_0003() {
    use rustorrent::domain::schedule::{ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule};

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
        let id = store.next_id();
        let dl = Download::with_torrent_file_named(
            id,
            std::path::Path::new("/tmp/show.torrent"),
            Some("MyShow"),
        )
        .expect("torrent");
        store.save(dl);
        store.save_torrent_selection(id, &[0, 2, 5]);
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(store.load_torrent_selection(id), Some(vec![0, 2, 5]));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn removing_torrent_cascades_torrent_selection_deletion() {
    let (dir, db_path) = temp_db_path("torrent-cascade");

    let id = {
        let mut store = SqliteStore::open(&db_path).expect("open db");
        let id = store.next_id();
        let dl = Download::with_torrent_file_named(
            id,
            std::path::Path::new("/tmp/show.torrent"),
            Some("MyShow"),
        )
        .expect("torrent");
        store.save(dl);
        store.save_torrent_selection(id, &[0, 3]);
        assert_eq!(store.load_torrent_selection(id), Some(vec![0, 3]));
        store.remove(id);
        id
    };

    {
        let store = SqliteStore::open(&db_path).expect("reopen db");
        assert_eq!(store.load_torrent_selection(id), None);
    }

    let _ = std::fs::remove_dir_all(&dir);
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
