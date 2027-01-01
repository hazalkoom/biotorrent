#![cfg(test)]

use super::*;
use crate::domain::DownloadStatus;

/// Minimal fake store used purely to test [`AppService`] in isolation.
#[derive(Default)]
struct TestStore {
    counter: u64,
    items: Vec<Download>,
    saved_http_bytes: u64,
}

impl DownloadRepository for TestStore {
    fn next_id(&mut self) -> Result<DownloadId, String> {
        self.counter += 1;
        Ok(DownloadId::new(self.counter))
    }

    fn save(&mut self, download: Download) -> Result<(), String> {
        self.items.push(download);
        Ok(())
    }

    fn list(&self) -> &[Download] {
        &self.items
    }

    fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.items.iter_mut().find(|d| d.id() == id)
    }

    fn remove(&mut self, id: DownloadId) -> Result<Option<Download>, String> {
        Ok(self
            .items
            .iter()
            .position(|d| d.id() == id)
            .map(|idx| self.items.remove(idx)))
    }
}

impl QuotaRepository for TestStore {
    fn save_quota(&mut self, tracker: &QuotaTracker) -> Result<(), String> {
        self.saved_http_bytes = tracker.http_down_bytes;
        Ok(())
    }
}

impl SettingsRepository for TestStore {}
impl ScheduleRepository for TestStore {}

#[test]
fn add_download_persists_task_and_increments_id() {
    let mut service = AppService::new(TestStore::default());

    let first = service
        .add_download("debian.iso", DownloadKind::Http)
        .expect("first download should succeed");
    let second = service
        .add_download("linux.torrent", DownloadKind::Torrent)
        .expect("second download should succeed");

    assert_eq!(first, DownloadId::new(1));
    assert_eq!(second, DownloadId::new(2));
    assert_eq!(service.list_downloads().len(), 2);
}

#[test]
fn invalid_download_is_not_saved() {
    let mut service = AppService::new(TestStore::default());
    let result = service.add_download("   ", DownloadKind::Http);

    assert_eq!(result, Err(AppError::Domain(DomainError::EmptyName)));
    assert!(service.list_downloads().is_empty());
}

#[test]
fn start_and_pause_download_update_status() {
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_download("ubuntu.iso", DownloadKind::Http)
        .expect("valid download");

    service.start_download(id).expect("queued -> downloading");
    assert_eq!(
        service.list_downloads()[0].status(),
        DownloadStatus::Downloading
    );

    service.pause_download(id).expect("downloading -> paused");
    assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
}

#[test]
fn missing_download_id_returns_not_found() {
    let mut service = AppService::new(TestStore::default());
    let missing = DownloadId::new(99);

    assert_eq!(
        service.start_download(missing),
        Err(AppError::NotFound(missing))
    );
    assert_eq!(
        service.pause_download(missing),
        Err(AppError::NotFound(missing))
    );
    assert_eq!(
        service.stop_download(missing),
        Err(AppError::NotFound(missing))
    );
    assert_eq!(
        service.set_priority(missing, Priority::High),
        Err(AppError::NotFound(missing))
    );
    assert_eq!(
        service.remove_download(missing, RemoveMode::KeepFiles),
        Err(AppError::NotFound(missing))
    );
}

#[test]
fn stop_set_priority_and_remove_download_succeed() {
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_download("fedora.iso", DownloadKind::Http)
        .expect("valid download");

    service
        .set_priority(id, Priority::High)
        .expect("priority update");
    assert_eq!(service.list_downloads()[0].priority(), Priority::High);

    service.start_download(id).expect("start");
    service.stop_download(id).expect("stop");
    assert_eq!(
        service.list_downloads()[0].status(),
        DownloadStatus::Stopped
    );

    let removed = service
        .remove_download(id, RemoveMode::KeepFiles)
        .expect("remove existing task");
    assert_eq!(removed.id(), id);
    assert!(service.list_downloads().is_empty());
}

#[test]
fn add_http_download_and_apply_transfer_events_update_state() {
    use std::path::PathBuf;

    use crate::domain::TransferProgress;

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/archive.tar.gz", None)
        .expect("valid https url");
    service.start_download(id).expect("start");

    service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
        id,
        bytes_done: 512,
        bytes_total: Some(1024),
        speed_bytes_per_sec: 4096,
        downloaded_delta: 512,
        is_checking: false,
    }));
    assert_eq!(service.list_downloads()[0].bytes_done(), 512);
    assert_eq!(service.list_downloads()[0].speed_bytes_per_sec(), 4096);

    service.apply_transfer_event(&TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: PathBuf::from("downloads/archive.tar.gz"),
        bytes_total: 1024,
        downloaded_delta: 512,
    });
    assert_eq!(
        service.list_downloads()[0].status(),
        DownloadStatus::Completed
    );
    assert_eq!(service.list_downloads()[0].bytes_done(), 1024);
    assert_eq!(service.quota().http_down_bytes, 1024);
}

#[test]
fn quota_counts_only_actual_downloaded_bytes_not_preexisting_or_total_size() {
    use std::path::PathBuf;

    use crate::domain::TransferProgress;

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_torrent_file_download(Path::new("/tmp/show.torrent"))
        .expect("valid torrent");
    service.start_download(id).expect("start");

    // Re-verifying 5_000_000 existing bytes on disk must record 0 quota.
    service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
        id,
        bytes_done: 5_000_000,
        bytes_total: Some(10_000_000),
        speed_bytes_per_sec: 12_345,
        downloaded_delta: 0,
        is_checking: true,
    }));
    assert_eq!(
        service.list_downloads()[0].status(),
        DownloadStatus::Checking
    );
    assert_eq!(service.list_downloads()[0].speed_bytes_per_sec(), 0);
    assert_eq!(service.quota().total_bytes(), 0);

    // Actual transfer fetches 100 bytes; completing a 10MB torrent must count only 100 B.
    service.apply_transfer_event(&TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: PathBuf::from("downloads/show"),
        bytes_total: 10_000_000,
        downloaded_delta: 100,
    });
    assert_eq!(service.quota().torrent_down_bytes, 100);
    assert_eq!(service.quota().total_bytes(), 100);
}

#[test]
fn add_magnet_and_torrent_file_register_torrent_tasks() {
    let mut service = AppService::new(TestStore::default());
    let mag_id = service
        .add_magnet_download(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Sample",
        )
        .expect("valid magnet");
    let file_id = service
        .add_torrent_file_download(Path::new("/tmp/sample.torrent"))
        .expect("valid torrent path");

    assert_eq!(mag_id, DownloadId::new(1));
    assert_eq!(file_id, DownloadId::new(2));
    assert_eq!(service.list_downloads()[0].kind(), DownloadKind::Torrent);
    assert_eq!(service.list_downloads()[1].name(), "sample");
}

#[test]
fn seeding_policy_and_schedules_manage_rules_cleanly() {
    use crate::domain::schedule::ALL_WEEKDAYS;

    let mut service = AppService::new(TestStore::default());
    assert_eq!(service.seeding_policy(), SeedingPolicy::SeedUntilStopped);
    assert!(service.set_seeding_policy(SeedingPolicy::StopOnCompletion));
    assert_eq!(service.seeding_policy(), SeedingPolicy::StopOnCompletion);

    let id = service.add_schedule(ScheduleRule {
        id: 0,
        name: String::from("Peak Pause"),
        enabled: true,
        weekdays_mask: ALL_WEEKDAYS,
        start: LocalTime::new(19, 0).expect("t"),
        end: LocalTime::new(23, 0).expect("t"),
        action: ScheduleAction::Pause,
    });
    assert_eq!(
        service.evaluate_schedule(Weekday::Mon, LocalTime::new(20, 0).expect("t")),
        ScheduleAction::Pause
    );
    assert!(service.toggle_schedule(id));
    assert_eq!(
        service.evaluate_schedule(Weekday::Mon, LocalTime::new(20, 0).expect("t")),
        ScheduleAction::Allow
    );
    assert!(service.remove_schedule(id));
    assert!(service.schedules().is_empty());
    assert!(!service.toggle_schedule(id));
    assert!(!service.remove_schedule(id));
    assert_eq!(service.last_storage_error(), None);
}

#[test]
fn schedule_id_exhaustion_never_reuses_an_active_id() {
    let mut service = AppService::new(TestStore::default());
    service.next_schedule_id = u64::MAX;
    let rule = ScheduleRule {
        id: 0,
        name: String::from("Pause"),
        enabled: true,
        weekdays_mask: crate::domain::schedule::ALL_WEEKDAYS,
        start: LocalTime::new(9, 0).expect("time"),
        end: LocalTime::new(17, 0).expect("time"),
        action: ScheduleAction::Pause,
    };
    assert_eq!(service.add_schedule(rule.clone()), u64::MAX);
    assert_eq!(service.add_schedule(rule), 0);
    assert!(service.take_storage_error().is_some());
    assert_eq!(service.schedules().len(), 1);
    assert_eq!(service.schedules()[0].id, u64::MAX);
}

#[test]
fn draining_http_failure_saves_in_flight_usage_without_advancing_the_checkpoint() {
    use crate::domain::TransferProgress;

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_download("archive", DownloadKind::Http)
        .expect("add");
    service.start_download(id).expect("start");
    service.pause_download(id).expect("pause");
    service.requeue_download(id).expect("requeue");
    let checkpoint = service.list_downloads()[0].clone();
    let progress = TransferEvent::Progress(TransferProgress {
        id,
        bytes_done: 7,
        bytes_total: Some(80),
        speed_bytes_per_sec: 100,
        downloaded_delta: 7,
        is_checking: false,
    });
    assert!(!service.apply_worker_event(&progress, true));
    assert_eq!(service.quota().http_down_bytes, 7);
    assert_eq!(service.store.saved_http_bytes, 0);
    let failure = TransferEvent::Failed {
        id,
        error: String::from("failed flush"),
        downloaded_delta: 0,
    };
    assert!(!service.apply_worker_event(&failure, true));
    assert_eq!(service.store.saved_http_bytes, 7);
    assert_eq!(service.list_downloads()[0], checkpoint);
}

#[test]
fn pause_before_first_progress_records_only_http_totals() {
    for kind in [DownloadKind::Http, DownloadKind::Torrent] {
        let mut service = AppService::new(TestStore::default());
        let id = service.add_download("file.bin", kind).expect("add");
        service.start_download(id).expect("start");
        let paused = TransferEvent::Paused {
            id,
            bytes_done: 256,
            resume_meta: HttpResumeMeta {
                expected_total: Some(1024),
                ..HttpResumeMeta::default()
            },
            downloaded_delta: 0,
        };
        assert!(service.apply_transfer_event(&paused));
        let dl = &service.list_downloads()[0];
        assert_eq!(dl.status(), DownloadStatus::Paused);
        assert_eq!(dl.bytes_done(), 256);
        assert_eq!(
            dl.bytes_total(),
            (kind == DownloadKind::Http).then_some(1024)
        );
    }
}

#[test]
fn late_transfer_events_do_not_overwrite_settled_statuses_or_quota() {
    use std::path::PathBuf;

    use crate::domain::{HttpResumeMeta, TransferProgress};

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/archive.iso", None)
        .expect("add");
    service.start_download(id).expect("start");
    assert!(
        service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 200,
            bytes_total: Some(1000),
            speed_bytes_per_sec: 100,
            downloaded_delta: 200,
            is_checking: false,
        }))
    );

    let late_progress = TransferEvent::Progress(TransferProgress {
        id,
        bytes_done: 900,
        bytes_total: Some(2000),
        speed_bytes_per_sec: 500,
        downloaded_delta: 700,
        is_checking: true,
    });
    let late_failed = TransferEvent::Failed {
        id,
        error: String::from("stale error"),
        downloaded_delta: 400,
    };
    let late_completed = TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: PathBuf::from("archive.iso"),
        bytes_total: 1000,
        downloaded_delta: 800,
    };
    let late_paused = |expected_total| TransferEvent::Paused {
        id,
        bytes_done: 500,
        resume_meta: HttpResumeMeta {
            expected_total,
            ..HttpResumeMeta::default()
        },
        downloaded_delta: 300,
    };

    // After Pause: late progress/checking/failed/completed are dropped.
    service.pause_download(id).expect("pause");
    assert!(!service.apply_transfer_event(&late_progress));
    assert!(!service.apply_transfer_event(&late_failed));
    assert!(!service.apply_transfer_event(&late_completed));
    assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
    assert_eq!(service.list_downloads()[0].bytes_done(), 200);
    assert_eq!(service.list_downloads()[0].speed_bytes_per_sec(), 0);
    assert_eq!(service.quota().total_bytes(), 200);

    // Worker confirmation of Pause records the final flushed delta without leaving Paused.
    assert!(service.apply_transfer_event(&late_paused(None)));
    assert_eq!(service.list_downloads()[0].status(), DownloadStatus::Paused);
    assert_eq!(service.list_downloads()[0].bytes_done(), 500);
    assert_eq!(service.list_downloads()[0].bytes_total(), Some(1000));
    assert_eq!(service.quota().total_bytes(), 500);

    // After Stop, Failed, and Completed: all late events are dropped.
    for target in ["stopped", "failed", "completed"] {
        service.start_download(id).expect("restart");
        match target {
            "stopped" => service.stop_download(id).expect("stop"),
            "completed" => {
                assert!(service.apply_transfer_event(&TransferEvent::Completed {
                    id,
                    http_file_identity: None,
                    final_path: PathBuf::from("archive.iso"),
                    bytes_total: 1000,
                    downloaded_delta: 0,
                }));
            }
            _ => {
                assert!(service.apply_transfer_event(&TransferEvent::Failed {
                    id,
                    error: String::from("network error"),
                    downloaded_delta: 0,
                }));
            }
        }
        let expected = service.list_downloads()[0].status();
        let before_bytes = service.list_downloads()[0].bytes_done();
        let before_quota = service.quota().total_bytes();
        assert!(!service.apply_transfer_event(&late_progress));
        assert!(!service.apply_transfer_event(&late_paused(Some(2000))));
        assert!(!service.apply_transfer_event(&late_completed));
        assert!(!service.apply_transfer_event(&late_failed));
        assert_eq!(service.list_downloads()[0].status(), expected);
        assert_eq!(service.list_downloads()[0].bytes_done(), before_bytes);
        assert_eq!(service.list_downloads()[0].bytes_total(), Some(1000));
        assert_eq!(service.quota().total_bytes(), before_quota);
    }
}

fn unique_test_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "biotorrent-app-{tag}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    dir
}

struct FailingCleaner;

impl FileCleaner for FailingCleaner {
    fn delete_download_files(
        &self,
        _download: &Download,
        _save_dir: &Path,
        _final_path: Option<&Path>,
    ) -> Result<(), String> {
        Err(String::from("permission denied"))
    }
}

#[test]
fn remove_download_rejects_delete_files_without_save_dir() {
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/sample.bin", None)
        .expect("add");
    let err = service
        .remove_download(id, RemoveMode::DeleteFiles)
        .expect_err("DeleteFiles without save_dir must fail");
    assert!(matches!(err, AppError::Cleanup(_)));
    assert_eq!(service.list_downloads().len(), 1);
}

#[test]
fn http_output_reused_after_move_invalidates_the_old_owner() {
    let dir = unique_test_dir("reused");
    let path = dir.join("sample.bin");
    let mut service = AppService::new(TestStore::default());
    let mut ids = Vec::new();
    for contents in [b"old", b"new"] {
        let id = service
            .add_http_download("https://example.com/sample.bin", None)
            .expect("add");
        ids.push(id);
        service.start_download_in_dir(id, &dir).expect("start");
        std::fs::write(&path, contents).expect("file");
        if contents == b"old" {
            std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("open")
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800))
                .expect("fixed timestamp");
        }
        assert!(
            service.apply_transfer_event(&TransferEvent::Completed {
                id,
                http_file_identity: crate::application::LocalFileCleaner::file_identity(&path, 3)
                    .expect("fixture identity"),
                final_path: path.clone(),
                bytes_total: 3,
                downloaded_delta: 3,
            })
        );
        if contents == b"old" {
            std::fs::rename(&path, dir.join("moved")).expect("move");
        }
    }
    service
        .remove_download(ids[1], RemoveMode::KeepFiles)
        .expect("keep");
    assert!(matches!(
        service.remove_download_in_dir(ids[0], RemoveMode::DeleteFiles, &dir),
        Err(AppError::Cleanup(_))
    ));
    assert_eq!(std::fs::read(path).expect("new file"), b"new");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn remove_download_in_dir_deletes_only_the_completed_http_output() {
    let dir = unique_test_dir("http-delete");
    let tracked = dir.join("sample (1).bin");
    let plain = dir.join("sample.bin");
    let part = dir.join("sample.bin.part");
    let segs = dir.join("sample.bin.part.segs");
    let segs_tmp = dir.join("sample.bin.part.segs.tmp");
    for path in [&tracked, &plain, &part, &segs, &segs_tmp] {
        std::fs::write(path, b"data").expect("write artifact");
    }

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/sample.bin", None)
        .expect("add");
    service.start_download(id).expect("start");
    assert!(
        service.apply_transfer_event(&TransferEvent::Completed {
            id,
            http_file_identity: crate::application::LocalFileCleaner::file_identity(&tracked, 4)
                .expect("fixture identity"),
            final_path: tracked.clone(),
            bytes_total: 4,
            downloaded_delta: 4,
        })
    );

    service
        .remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir)
        .expect("delete files");
    assert!(service.list_downloads().is_empty());
    assert!(!tracked.exists());
    for path in [&plain, &part, &segs, &segs_tmp] {
        assert_eq!(std::fs::read(path).expect("unrelated file"), b"data");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn http_output_existing_completed_file_requires_a_recorded_identity() {
    let dir = unique_test_dir("http-no-identity");
    let path = dir.join("sample.bin");
    std::fs::write(&path, b"keep").expect("existing file");
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/sample.bin", None)
        .expect("add");
    service.start_download_in_dir(id, &dir).expect("start");
    assert!(service.apply_transfer_event(&TransferEvent::Completed {
        id,
        final_path: path.clone(),
        http_file_identity: None,
        bytes_total: 4,
        downloaded_delta: 4,
    }));

    assert!(matches!(
        service.remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir),
        Err(AppError::Cleanup(_))
    ));
    let task = &service.list_downloads()[0];
    assert_eq!(task.status(), DownloadStatus::Completed);
    assert_eq!(task.http_output(), Some(path.as_path()));
    assert_eq!(task.http_file_identity(), None);
    assert_eq!(std::fs::read(path).expect("preserved file"), b"keep");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn http_output_missing_completed_file_is_already_deleted() {
    let dir = unique_test_dir("http-missing-completed");
    let original = dir.join("sample.bin");
    let tracked = dir.join("sample (1).bin");
    std::fs::write(&original, b"keep").expect("original");
    std::fs::write(&tracked, b"done").expect("completed file");
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/sample.bin", None)
        .expect("add");
    service.start_download_in_dir(id, &dir).expect("start");
    assert!(service.apply_transfer_event(&TransferEvent::Completed {
        id,
        final_path: tracked.clone(),
        http_file_identity: LocalFileCleaner::file_identity(&tracked, 4).expect("identity"),
        bytes_total: 4,
        downloaded_delta: 4,
    }));
    std::fs::remove_file(&tracked).expect("already deleted outside the app");

    service
        .remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir)
        .expect("missing completed file should allow task removal");
    assert!(service.list_downloads().is_empty());
    assert_eq!(
        std::fs::read(original).expect("preserved original"),
        b"keep"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn remove_download_in_dir_keep_files_preserves_http_artifacts() {
    let dir = unique_test_dir("http-keep");
    let plain = dir.join("keep.bin");
    let part = dir.join("keep.bin.part");
    let segs = dir.join("keep.bin.part.segs");
    for path in [&plain, &part, &segs] {
        std::fs::write(path, b"keep").expect("write artifact");
    }

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/keep.bin", None)
        .expect("add");
    service
        .remove_download_in_dir(id, RemoveMode::KeepFiles, &dir)
        .expect("keep files");
    assert!(service.list_downloads().is_empty());
    for path in [&plain, &part, &segs] {
        assert!(path.exists(), "expected {} to remain", path.display());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_download_in_dir_delete_files_is_idempotent_when_files_missing() {
    let dir = unique_test_dir("http-missing");
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/ghost.bin", None)
        .expect("add");
    service
        .remove_download_in_dir(id, RemoveMode::DeleteFiles, &dir)
        .expect("missing files should still succeed");
    assert!(service.list_downloads().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn remove_download_with_cleanup_preserves_task_when_cleaner_fails() {
    let dir = unique_test_dir("cleaner-fail");
    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_http_download("https://example.com/locked.bin", None)
        .expect("add");
    let err = service
        .remove_download_with_cleanup(id, RemoveMode::DeleteFiles, &dir, &FailingCleaner)
        .expect_err("cleaner error must propagate");
    assert!(matches!(err, AppError::Cleanup(msg) if msg.contains("permission denied")));
    assert_eq!(service.list_downloads().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn offline_torrent_delete_preserves_the_task_and_unverified_directory() {
    let dir = unique_test_dir("torrent-delete");
    let payload_dir = dir.join("ShowPack");
    std::fs::create_dir_all(&payload_dir).expect("create torrent dir");
    std::fs::write(payload_dir.join("ep1.mkv"), b"video").expect("write ep1");

    let mut service = AppService::new(TestStore::default());
    let id = service
        .add_download("ShowPack", DownloadKind::Torrent)
        .expect("add");
    service
        .remove_download_in_dir(id, RemoveMode::KeepFiles, &dir)
        .expect("keep");
    assert!(payload_dir.exists());

    let id2 = service
        .add_download("ShowPack", DownloadKind::Torrent)
        .expect("add again");
    let err = service
        .remove_download_in_dir(id2, RemoveMode::DeleteFiles, &dir)
        .expect_err("a display name is insufficient to identify torrent files");
    assert!(matches!(err, AppError::Cleanup(_)));
    assert_eq!(service.list_downloads()[0].id(), id2);
    assert_eq!(
        std::fs::read(payload_dir.join("ep1.mkv")).expect("sibling"),
        b"video"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_upload_bytes_updates_quota_and_triggers_exceeded_status() {
    let mut service = AppService::new(TestStore::default());
    service.set_quota_policy(QuotaPolicy {
        monthly_limit_bytes: Some(1_000),
        warning_percent: 80,
        auto_pause_on_limit: true,
    });

    service.record_upload_bytes(DownloadKind::Torrent, 0);
    assert_eq!(service.quota().torrent_up_bytes, 0);
    assert_eq!(service.quota_status(), QuotaStatus::Ok);

    service.record_upload_bytes(DownloadKind::Torrent, 600);
    assert_eq!(service.quota().torrent_up_bytes, 600);
    assert_eq!(service.quota().http_up_bytes, 0);

    service.record_upload_bytes(DownloadKind::Http, 400);
    assert_eq!(service.quota().http_up_bytes, 400);
    assert_eq!(
        service.quota_status(),
        QuotaStatus::Exceeded {
            used_bytes: 1_000,
            limit_bytes: 1_000,
        }
    );
}

#[test]
fn apply_resolved_torrent_metadata_handles_missing_http_empty_and_default_store() {
    let mut service = AppService::new(TestStore::default());
    let http_id = service
        .add_http_download("https://example.com/file.bin", None)
        .expect("add http");
    let torrent_id = service
        .add_magnet_download("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567")
        .expect("add magnet");

    let files = vec![TorrentFileEntry {
        index: 0,
        relative_path: String::from("ep1.mkv"),
        length_bytes: 2048,
        selected: true,
    }];

    // Default DownloadStore implementations are no-ops returning Ok(()) / Ok(None).
    service.save_torrent_files(torrent_id, &files);
    assert_eq!(service.last_storage_error(), None);
    assert_eq!(service.load_torrent_files(torrent_id), Ok(None));

    // Unknown and HTTP tasks are rejected cleanly.
    assert!(!service.apply_resolved_torrent_metadata(DownloadId::new(999), Some("Ghost"), &files));
    assert!(!service.apply_resolved_torrent_metadata(http_id, Some("WrongKind"), &files));

    // None name and empty file list preserve existing name and total.
    let initial_name = service
        .list_downloads()
        .iter()
        .find(|dl| dl.id() == torrent_id)
        .expect("torrent")
        .name()
        .to_owned();
    assert!(service.apply_resolved_torrent_metadata(torrent_id, None, &[]));
    let dl = service
        .list_downloads()
        .iter()
        .find(|dl| dl.id() == torrent_id)
        .expect("torrent");
    assert_eq!(dl.name(), initial_name);
    assert_eq!(dl.bytes_total(), None);

    // Resolved name and non-empty files update both name and selected total.
    assert!(service.apply_resolved_torrent_metadata(torrent_id, Some("Resolved"), &files));
    let dl = service
        .list_downloads()
        .iter()
        .find(|dl| dl.id() == torrent_id)
        .expect("torrent");
    assert_eq!(dl.name(), "Resolved");
    assert_eq!(dl.bytes_total(), Some(2048));
    assert_eq!(service.last_storage_error(), None);
}

#[test]
fn default_repository_trait_methods_return_safe_defaults() {
    use crate::domain::HttpResumeMeta;
    use crate::domain::schedule::ALL_WEEKDAYS;

    struct DefaultPortsStore;

    impl DownloadRepository for DefaultPortsStore {
        fn next_id(&mut self) -> Result<DownloadId, String> {
            Ok(DownloadId::new(1))
        }

        fn save(&mut self, _download: Download) -> Result<(), String> {
            Ok(())
        }

        fn list(&self) -> &[Download] {
            &[]
        }

        fn get_mut(&mut self, _id: DownloadId) -> Option<&mut Download> {
            None
        }

        fn remove(&mut self, _id: DownloadId) -> Result<Option<Download>, String> {
            Ok(None)
        }
    }

    impl QuotaRepository for DefaultPortsStore {}
    impl SettingsRepository for DefaultPortsStore {}
    impl ScheduleRepository for DefaultPortsStore {}

    let mut store = DefaultPortsStore;
    let id = DownloadId::new(1);
    let resume = HttpResumeMeta::default();
    let files = [TorrentFileEntry {
        index: 0,
        relative_path: String::from("file.bin"),
        length_bytes: 128,
        selected: true,
    }];
    let tracker = QuotaTracker::default();
    let quota_policy = QuotaPolicy::default();
    let net_policy = NetworkPolicy::default();
    let conn_cfg = ConnectionConfig::default();
    let queue_policy = QueuePolicy::default();
    let seeding_policy = SeedingPolicy::default();
    let prefs = UiPreferences::default();
    let rule = ScheduleRule {
        id: 42,
        name: String::from("Default"),
        enabled: true,
        weekdays_mask: ALL_WEEKDAYS,
        start: LocalTime::new(1, 0).expect("start"),
        end: LocalTime::new(2, 0).expect("end"),
        action: ScheduleAction::Pause,
    };

    assert_eq!(store.persist(id), Ok(()));
    assert_eq!(store.save_resume_meta(id, &resume), Ok(()));
    assert_eq!(store.load_resume_meta(id), Ok(None));
    assert_eq!(store.save_torrent_selection(id, &[0]), Ok(()));
    assert_eq!(store.load_torrent_selection(id), Ok(None));
    assert_eq!(store.save_torrent_files(id, &files), Ok(()));
    assert_eq!(store.load_torrent_files(id), Ok(None));

    assert_eq!(store.save_quota(&tracker), Ok(()));
    assert_eq!(store.load_quota(), Ok(QuotaTracker::default()));
    assert_eq!(store.save_quota_policy(&quota_policy), Ok(()));
    assert_eq!(store.load_quota_policy(), Ok(QuotaPolicy::default()));

    assert_eq!(store.save_network_policy(&net_policy), Ok(()));
    assert_eq!(store.load_network_policy(), Ok(NetworkPolicy::default()));
    assert_eq!(store.save_tmdb_token(Some("tok")), Ok(()));
    assert_eq!(store.load_tmdb_token(), Ok(None));
    assert_eq!(store.save_connection_config(&conn_cfg), Ok(()));
    assert_eq!(
        store.load_connection_config(),
        Ok(ConnectionConfig::default())
    );
    assert_eq!(store.save_queue_policy(queue_policy), Ok(()));
    assert_eq!(store.load_queue_policy(), Ok(QueuePolicy::default()));
    assert_eq!(store.save_seeding_policy(seeding_policy), Ok(()));
    assert_eq!(store.load_seeding_policy(), Ok(SeedingPolicy::default()));
    assert_eq!(store.save_ui_preferences(&prefs), Ok(()));
    assert_eq!(store.load_ui_preferences(), Ok(UiPreferences::default()));

    assert_eq!(store.save_schedule(&rule), Ok(42));
    assert_eq!(store.update_schedule_enabled(42, false), Ok(()));
    assert_eq!(store.load_schedules(), Ok(Vec::new()));
    assert_eq!(store.delete_schedule(42), Ok(()));
}

#[test]
fn local_file_cleaner_covers_error_and_missing_artifact_paths() {
    use crate::test_support::TestDir;

    let dir = TestDir::new("cleaner-errors");
    let regular_file = dir.join("regular.bin");
    std::fs::write(&regular_file, b"abc").expect("write regular file");

    let err = LocalFileCleaner::file_identity(&regular_file.join("child"), 0)
        .expect_err("non-directory parent must return inspect error");
    assert!(
        err.contains("Cannot inspect HTTP output"),
        "unexpected error: {err}"
    );

    let cleaner = LocalFileCleaner;
    let missing_completed = dir.join("gone.bin");
    let mut completed =
        Download::new(DownloadId::new(1), "gone.bin", DownloadKind::Http).expect("completed");
    completed.start().expect("start");
    completed.set_http_output(missing_completed.clone(), Some(String::from("id")));
    completed.mark_completed(0);
    assert_eq!(
        cleaner.delete_download_files(&completed, dir.path(), Some(&missing_completed)),
        Ok(())
    );

    let queued = Download::new(DownloadId::new(2), "queued.bin", DownloadKind::Http).expect("dl");
    assert_eq!(
        cleaner.delete_download_files(&queued, dir.path(), None),
        Ok(())
    );

    let mut paused =
        Download::new(DownloadId::new(3), "paused.bin", DownloadKind::Http).expect("dl");
    paused.start().expect("start");
    paused.pause().expect("pause");
    let err = cleaner
        .delete_download_files(&paused, dir.path(), None)
        .expect_err("paused task without recorded output must fail closed");
    assert!(
        err.contains("Cannot verify the HTTP partial file"),
        "unexpected error: {err}"
    );

    let mut partial =
        Download::new(DownloadId::new(4), "partial.bin", DownloadKind::Http).expect("dl");
    let part_path = dir.join(".biotorrent-4-12345.part");
    std::fs::write(&part_path, b"partial").expect("write part");
    let segs_dir = part_path.with_extension("part.segs");
    std::fs::create_dir(&segs_dir).expect("create segs dir");
    partial.begin_http_output(part_path);
    let err = cleaner
        .delete_download_files(&partial, dir.path(), None)
        .expect_err("directory at .part.segs must fail remove_file");
    assert!(err.contains("failed to delete"), "unexpected error: {err}");
}
