#![cfg(test)]

use super::*;

#[test]
fn new_download_starts_queued_with_trimmed_name() {
    let dl = Download::new(DownloadId::new(1), "  ubuntu.iso  ", DownloadKind::Http)
        .expect("valid name should succeed");

    assert_eq!(dl.id(), DownloadId::new(1));
    assert_eq!(dl.name(), "ubuntu.iso");
    assert_eq!(dl.kind(), DownloadKind::Http);
    assert_eq!(dl.status(), DownloadStatus::Queued);
    assert_eq!(dl.priority(), Priority::Normal);
    assert_eq!(dl.bytes_done(), 0);
    assert_eq!(dl.bytes_total(), None);
}

#[test]
fn set_priority_updates_task_priority() {
    let mut dl =
        Download::new(DownloadId::new(1), "debian.iso", DownloadKind::Http).expect("valid name");

    dl.set_priority(Priority::High);
    assert_eq!(dl.priority(), Priority::High);

    dl.set_priority(Priority::Low);
    assert_eq!(dl.priority(), Priority::Low);
}

#[test]
fn stop_transitions_from_active_and_paused_states_and_rejects_stopped() {
    let mut dl =
        Download::new(DownloadId::new(1), "arch.iso", DownloadKind::Http).expect("valid name");
    dl.start().expect("queued -> downloading");
    dl.stop().expect("downloading -> stopped");
    assert_eq!(dl.status(), DownloadStatus::Stopped);

    assert_eq!(
        dl.stop(),
        Err(DomainError::InvalidTransition {
            from: DownloadStatus::Stopped,
            to: DownloadStatus::Stopped,
        })
    );

    let mut paused = Download::new(DownloadId::new(2), "nix.torrent", DownloadKind::Torrent)
        .expect("valid name");
    paused.pause().expect("queued -> paused");
    paused.stop().expect("paused -> stopped");
    assert_eq!(paused.status(), DownloadStatus::Stopped);
}

#[test]
fn empty_or_whitespace_name_is_rejected() {
    assert_eq!(
        Download::new(DownloadId::new(1), "   ", DownloadKind::Torrent),
        Err(DomainError::EmptyName)
    );
}

#[test]
fn requeue_accepts_only_paused_downloads_and_preserves_progress() {
    let mut dl = Download::new(DownloadId::new(1), "first", DownloadKind::Http).expect("add");
    assert!(dl.requeue().is_err());
    dl.start().expect("start");
    dl.set_priority(Priority::High);
    dl.update_progress(2, Some(8), 1);
    assert!(dl.requeue().is_err());
    dl.pause().expect("pause");
    dl.requeue().expect("requeue");
    assert_eq!(dl.status(), DownloadStatus::Queued);
    assert_eq!(dl.bytes_done(), 2);
    assert_eq!(dl.bytes_total(), Some(8));
    assert_eq!(dl.priority(), Priority::High);
    dl.stop().expect("stop");
    assert!(dl.requeue().is_err());
    assert_eq!(dl.status(), DownloadStatus::Stopped);
}

#[test]
fn valid_start_and_pause_transitions_succeed() {
    let mut dl = Download::new(DownloadId::new(1), "archive.tar.gz", DownloadKind::Http)
        .expect("valid name");

    assert!(dl.start().is_ok());
    assert_eq!(dl.status(), DownloadStatus::Downloading);

    assert!(dl.pause().is_ok());
    assert_eq!(dl.status(), DownloadStatus::Paused);
}

#[test]
fn pausing_an_already_paused_download_returns_invalid_transition() {
    let mut dl = Download::new(DownloadId::new(1), "distro.torrent", DownloadKind::Torrent)
        .expect("valid name");
    dl.pause().expect("queued -> paused is valid");

    assert_eq!(
        dl.pause(),
        Err(DomainError::InvalidTransition {
            from: DownloadStatus::Paused,
            to: DownloadStatus::Paused,
        })
    );
}

#[test]
fn with_url_accepts_http_https_and_rejects_unsafe_schemes() {
    let ok = Download::with_url(
        DownloadId::new(1),
        "https://example.com/files/ubuntu-24.04.iso",
        None,
    )
    .expect("https should be accepted");
    assert_eq!(ok.name(), "ubuntu-24.04.iso");
    assert_eq!(
        ok.source_url(),
        Some("https://example.com/files/ubuntu-24.04.iso")
    );

    assert_eq!(
        Download::with_url(DownloadId::new(2), "file:///etc/passwd", None),
        Err(DomainError::UnsupportedScheme(String::from("file")))
    );
    assert!(matches!(
        Download::with_url(DownloadId::new(3), "not a url", None),
        Err(DomainError::InvalidUrl(_))
    ));
}

#[test]
fn sanitize_filename_blocks_traversal_and_windows_reserved_names() {
    assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_filename("..\\..\\secret.txt"), "secret.txt");
    assert_eq!(sanitize_filename("CON.txt"), "_CON.txt");
    assert_eq!(sanitize_filename("..."), "download.bin");
}

#[test]
fn resolve_non_colliding_path_appends_counter_when_file_exists() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let temp_dir = std::env::temp_dir().join(format!("rustorrent_path_test_{nanos}"));
    std::fs::create_dir_all(&temp_dir).expect("create temp dir");

    let first = resolve_non_colliding_path(&temp_dir, "sample.bin");
    assert_eq!(first, temp_dir.join("sample.bin"));
    std::fs::write(&first, b"existing").expect("write existing");

    let second = resolve_non_colliding_path(&temp_dir, "sample.bin");
    assert_eq!(second, temp_dir.join("sample (1).bin"));

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[test]
fn progress_and_format_bytes_behave_accurately() {
    let mut dl = Download::with_url(
        DownloadId::new(1),
        "http://localhost/file.bin",
        Some("file.bin"),
    )
    .expect("valid");
    dl.start().expect("start");
    dl.update_progress(512, Some(1024), 2048);
    assert_eq!(dl.progress_fraction(), Some(0.5));
    assert_eq!(dl.speed_bytes_per_sec(), 2048);

    dl.mark_completed(1024);
    assert_eq!(dl.status(), DownloadStatus::Completed);
    assert_eq!(dl.progress_fraction(), Some(1.0));
    assert_eq!(dl.speed_bytes_per_sec(), 0);

    assert_eq!(format_bytes(500), "500 B");
    assert_eq!(format_bytes(2048), "2.0 KB");
    assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
}

#[test]
fn with_magnet_parses_dn_and_rejects_invalid_uris() {
    let dl = Download::with_magnet(
        DownloadId::new(1),
        "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu%20ISO",
    )
    .expect("valid magnet");
    assert_eq!(dl.kind(), DownloadKind::Torrent);
    assert_eq!(dl.name(), "Ubuntu ISO");

    assert!(matches!(
        Download::with_magnet(DownloadId::new(2), "https://example.com/file.iso"),
        Err(DomainError::InvalidMagnet(_))
    ));
    assert!(matches!(
        Download::with_magnet(DownloadId::new(3), "magnet:?dn=NoHash"),
        Err(DomainError::InvalidMagnet(_))
    ));
}

#[test]
fn with_torrent_file_validates_extension_and_sanitizes_name() {
    let dl = Download::with_torrent_file(DownloadId::new(1), Path::new("/tmp/debian-12.torrent"))
        .expect("valid torrent path");
    assert_eq!(dl.kind(), DownloadKind::Torrent);
    assert_eq!(dl.name(), "debian-12");

    assert!(matches!(
        Download::with_torrent_file(DownloadId::new(2), Path::new("/tmp/notes.txt")),
        Err(DomainError::InvalidTorrentPath(_))
    ));
}

#[test]
fn with_torrent_file_named_uses_sanitized_metadata_name() {
    let dl = Download::with_torrent_file_named(
        DownloadId::new(1),
        Path::new("/tmp/998811.torrent"),
        Some("  Ubuntu 24.04 Desktop  "),
    )
    .expect("valid named torrent");
    assert_eq!(dl.name(), "Ubuntu 24.04 Desktop");

    let fallback = Download::with_torrent_file_named(
        DownloadId::new(2),
        Path::new("/tmp/debian-12.torrent"),
        Some("   "),
    )
    .expect("whitespace override falls back to stem");
    assert_eq!(fallback.name(), "debian-12");
}

#[test]
fn format_eta_covers_unknown_idle_completed_and_time_units() {
    assert_eq!(format_eta(100, None, 50), "—");
    assert_eq!(format_eta(100, Some(1000), 0), "—");
    assert_eq!(format_eta(1000, Some(1000), 100), "—");
    assert_eq!(format_eta(0, Some(450), 10), "45s");
    assert_eq!(format_eta(0, Some(125 * 100), 100), "2m 05s");
    assert_eq!(format_eta(0, Some(7_380 * 10), 10), "2h 03m");
    assert_eq!(format_eta(0, Some(180_000), 1), "2d 02h");
}

#[test]
fn checking_transitions_between_downloading_paused_and_stopped() {
    let mut dl =
        Download::new(DownloadId::new(1), "ubuntu.iso", DownloadKind::Torrent).expect("valid name");
    dl.start().expect("start");
    dl.update_progress(250, Some(1000), 500);
    dl.set_checking(true);
    assert_eq!(dl.status(), DownloadStatus::Checking);
    assert_eq!(dl.speed_bytes_per_sec(), 0);

    dl.set_checking(false);
    assert_eq!(dl.status(), DownloadStatus::Downloading);

    dl.set_checking(true);
    dl.pause().expect("pause from checking");
    assert_eq!(dl.status(), DownloadStatus::Paused);

    dl.start().expect("restart");
    dl.set_checking(true);
    assert_eq!(
        dl.stop(),
        Err(DomainError::InvalidTransition {
            from: DownloadStatus::Checking,
            to: DownloadStatus::Stopped,
        })
    );
    assert_eq!(dl.status(), DownloadStatus::Checking);

    dl.set_checking(false);
    dl.stop().expect("stop after checking finishes");
    assert_eq!(dl.status(), DownloadStatus::Stopped);
}

#[test]
fn progress_checking_and_pause_ack_ignore_inactive_statuses() {
    let mut dl =
        Download::new(DownloadId::new(1), "ubuntu.iso", DownloadKind::Torrent).expect("valid name");
    // Queued ignores progress, checking, and pause acknowledgements.
    dl.update_progress(10, Some(100), 50);
    dl.set_checking(true);
    assert!(!dl.acknowledge_pause(10));
    assert_eq!(dl.status(), DownloadStatus::Queued);
    assert_eq!(dl.bytes_done(), 0);
    assert_eq!(dl.bytes_total(), None);

    // Paused ignores late progress and checking, but accepts worker pause confirmation.
    dl.start().expect("start");
    dl.update_progress(100, Some(1000), 500);
    dl.pause().expect("pause");
    dl.update_progress(999, Some(2000), 999);
    dl.set_checking(true);
    assert_eq!(dl.status(), DownloadStatus::Paused);
    assert_eq!(dl.bytes_done(), 100);
    assert_eq!(dl.bytes_total(), Some(1000));
    assert_eq!(dl.speed_bytes_per_sec(), 0);
    assert!(dl.acknowledge_pause(120));
    assert_eq!(dl.bytes_done(), 120);

    // Stopped, Completed, and Failed ignore all three.
    dl.stop().expect("stop");
    dl.update_progress(500, Some(2000), 100);
    dl.set_checking(true);
    assert!(!dl.acknowledge_pause(500));
    assert_eq!(dl.status(), DownloadStatus::Stopped);
    assert_eq!(dl.bytes_done(), 120);

    dl.start().expect("restart");
    dl.mark_failed("boom");
    dl.update_progress(5, Some(2000), 100);
    dl.set_checking(true);
    assert!(!dl.acknowledge_pause(5));
    assert_eq!(dl.status(), DownloadStatus::Failed);
    assert_eq!(dl.bytes_done(), 120);

    dl.start().expect("reopen from failed");
    dl.mark_completed(1000);
    dl.update_progress(5, Some(2000), 100);
    dl.set_checking(true);
    assert!(!dl.acknowledge_pause(5));
    assert_eq!(dl.status(), DownloadStatus::Completed);
    assert_eq!(dl.bytes_done(), 1000);
}

#[test]
fn summarize_torrent_files_separates_full_and_selected_totals() {
    let mut entries = vec![
        TorrentFileEntry {
            index: 0,
            relative_path: String::from("ep1.mkv"),
            length_bytes: 1_500_000,
            selected: true,
        },
        TorrentFileEntry {
            index: 1,
            relative_path: String::from("ep2.mkv"),
            length_bytes: 2_500_000,
            selected: false,
        },
        TorrentFileEntry {
            index: 2,
            relative_path: String::from("ep3.mkv"),
            length_bytes: 1_000_000,
            selected: true,
        },
    ];

    let partial = summarize_torrent_files(&entries);
    assert_eq!(partial.full_bytes, 5_000_000);
    assert_eq!(partial.selected_bytes, 2_500_000);
    assert_eq!(partial.selected_count, 2);
    assert_eq!(partial.total_count, 3);

    for entry in &mut entries {
        entry.selected = true;
    }
    let all = summarize_torrent_files(&entries);
    assert_eq!(all.full_bytes, all.selected_bytes);
    assert_eq!(all.selected_count, 3);

    for entry in &mut entries {
        entry.selected = false;
    }
    let none = summarize_torrent_files(&entries);
    assert_eq!(none.full_bytes, 5_000_000);
    assert_eq!(none.selected_bytes, 0);
    assert_eq!(none.selected_count, 0);
}

#[test]
fn update_selected_progress_reopens_completed_download_and_recalculates_fraction() {
    let mut dl =
        Download::new(DownloadId::new(9), "Show", DownloadKind::Torrent).expect("valid download");
    dl.mark_completed(500);
    assert_eq!(dl.status(), DownloadStatus::Completed);
    assert_eq!(dl.progress_fraction(), Some(1.0));

    let reopened = dl.update_selected_progress(Some(500), 1000);
    assert!(reopened);
    assert_eq!(dl.status(), DownloadStatus::Paused);
    assert_eq!(dl.bytes_done(), 500);
    assert_eq!(dl.bytes_total(), Some(1000));
    assert_eq!(dl.progress_fraction(), Some(0.5));
    assert!(dl.start().is_ok());

    let reopened_after_skip = dl.update_selected_progress(None, 300);
    assert!(!reopened_after_skip);
    assert_eq!(dl.bytes_done(), 300);
    assert_eq!(dl.bytes_total(), Some(300));
}

#[test]
fn plan_http_segments_covers_total_with_no_gaps_or_overlaps() {
    assert!(plan_http_segments(0, 4, 1024).is_empty());
    assert_eq!(plan_http_segments(1, 4, 1024), vec![(0, 0)]);
    assert_eq!(plan_http_segments(500, 4, 1024), vec![(0, 499)]);
    assert_eq!(plan_http_segments(10_000, 1, 1024), vec![(0, 9_999)]);

    for total in [7u64, 100, 1023, 8 * 1024 * 1024, 10_000_019] {
        for conns in [2u8, 4, 6, 8, 16] {
            let segs = plan_http_segments(total, conns, 1);
            assert!(!segs.is_empty());
            assert!(segs.len() <= 8);
            assert_eq!(segs[0].0, 0);
            assert_eq!(segs.last().expect("non-empty").1, total - 1);
            for pair in segs.windows(2) {
                assert_eq!(pair[0].1 + 1, pair[1].0);
            }
        }
    }
}

#[test]
fn with_url_percent_decodes_and_sanitizes_filenames() {
    let dl_space = Download::with_url(DownloadId::new(1), "http://example.com/My%20File.iso", None)
        .expect("valid url");
    assert_eq!(dl_space.name(), "My File.iso");

    let dl_trav = Download::with_url(
        DownloadId::new(2),
        "http://example.com/a%2F..%2Fevil.exe",
        None,
    )
    .expect("valid url");
    assert_eq!(dl_trav.name(), "evil.exe");

    let dl_bad_hex = Download::with_url(DownloadId::new(3), "http://example.com/bad%ZZ.bin", None)
        .expect("valid url");
    assert_eq!(dl_bad_hex.name(), "download.bin");

    let dl_bad_utf8 = Download::with_url(DownloadId::new(4), "http://example.com/%FF%FE.bin", None)
        .expect("valid url");
    assert_eq!(dl_bad_utf8.name(), "download.bin");

    let dl_empty =
        Download::with_url(DownloadId::new(5), "http://example.com/", None).expect("valid url");
    assert_eq!(dl_empty.name(), "download.bin");

    let dl_override = Download::with_url(
        DownloadId::new(6),
        "http://example.com/My%20File.iso",
        Some("Custom%20Name.bin"),
    )
    .expect("valid url");
    assert_eq!(dl_override.name(), "Custom%20Name.bin");
}

#[test]
fn copy_part_file_records_the_closed_destination_and_preserves_collisions() {
    let dir = std::env::temp_dir().join(format!("biotorrent-copy-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fresh directory");
    let part = dir.join("file.part");
    let existing = dir.join("file");
    let destination = dir.join("file (1)");
    assert!(copy_part_file(&part, destination.clone()).is_err());
    assert!(!destination.exists());
    std::fs::write(&existing, b"old").expect("existing file");
    std::fs::write(&part, b"new").expect("partial");
    assert!(
        copy_part_file(&part, existing.clone())
            .expect("collision")
            .is_none()
    );
    assert_eq!(std::fs::read(existing).expect("original"), b"old");
    let promoted = copy_part_file(&part, destination.clone())
        .expect("copy")
        .expect("new file");
    assert_eq!(promoted.path, destination);
    assert!(!part.exists());
    let saved = promoted.metadata.expect("captured metadata");
    let closed = std::fs::metadata(&destination).expect("closed file");
    assert_eq!(saved.len(), 3);
    assert_eq!(
        saved.modified().expect("saved time"),
        closed.modified().expect("closed time")
    );
    assert_eq!(std::fs::read(destination).expect("copy"), b"new");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn finalize_part_file_no_overwrite_never_replaces_existing_files() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("biotorrent_finalize_{nanos}"));
    std::fs::create_dir_all(&dir).expect("mkdir");

    let existing = dir.join("sample.bin");
    std::fs::write(&existing, b"EXISTING").expect("write existing");
    let part = dir.join("sample.bin.part");
    std::fs::write(&part, b"NEW_DATA").expect("write part");

    let final_path = finalize_part_file_no_overwrite(&part, &dir, "sample.bin")
        .expect("finalize without overwrite");
    assert_eq!(final_path, dir.join("sample (1).bin"));
    assert_eq!(
        std::fs::read(&existing).expect("read existing"),
        b"EXISTING"
    );
    assert_eq!(std::fs::read(&final_path).expect("read final"), b"NEW_DATA");
    assert!(!part.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fallback_candidate_name_is_distinct_from_static_copy_name() {
    let a = fallback_candidate_name("sample", Some("bin"), 1);
    let b = fallback_candidate_name("sample", Some("bin"), 2);
    assert_ne!(a, "sample-copy.bin");
    assert_ne!(a, b);
    assert!(a.ends_with(".bin"));
}

#[test]
fn cannot_stop_download_while_checking() {
    let mut dl = Download::with_url(DownloadId::new(10), "https://example.com/a.bin", None)
        .expect("valid url");
    dl.start().expect("start");
    dl.set_checking(true);
    assert_eq!(dl.status(), DownloadStatus::Checking);

    let err = dl.stop().expect_err("stop must fail while checking");
    assert_eq!(
        err,
        DomainError::InvalidTransition {
            from: DownloadStatus::Checking,
            to: DownloadStatus::Stopped,
        }
    );
    assert_eq!(dl.status(), DownloadStatus::Checking);

    dl.set_checking(false);
    assert_eq!(dl.status(), DownloadStatus::Downloading);
    dl.stop().expect("stop allowed once checking finishes");
    assert_eq!(dl.status(), DownloadStatus::Stopped);
}

#[test]
fn download_update_name_sanitizes_and_rejects_empty_default_or_unchanged() {
    let mut dl = Download::new(DownloadId::new(42), "Initial", DownloadKind::Torrent)
        .expect("valid download");
    assert!(!dl.update_name("   "));
    assert_eq!(dl.name(), "Initial");
    assert!(!dl.update_name("download"));
    assert_eq!(dl.name(), "Initial");
    assert!(!dl.update_name("///"));
    assert_eq!(dl.name(), "Initial");
    assert!(dl.update_name("  My/Show: S01  "));
    let sanitized = dl.name().to_owned();
    assert_ne!(sanitized, "Initial");
    assert!(!dl.update_name(&sanitized));
}
