#![cfg(test)]

use super::{Path, SelectiveFilesystemStorage, TorrentAdapter, TorrentStorage};

#[test]
fn unchanged_selection_requires_agreement_with_both_engine_and_storage() {
    use super::{HashSet, selection_unchanged};

    let first = HashSet::from([0]);
    let all = HashSet::from([0, 1]);
    assert!(selection_unchanged(&all, Some(vec![1, 0]), None, 2));
    assert!(!selection_unchanged(&first, None, Some(&first), 2));
    assert!(!selection_unchanged(&first, Some(vec![0]), Some(&all), 2));
    assert!(!selection_unchanged(&HashSet::from([0, 2]), None, None, 2));
}

#[test]
fn selective_cleanup_removes_only_empty_subdirectories() {
    let root =
        std::env::temp_dir().join(format!("rustorrent-storage-cleanup-{}", std::process::id()));
    std::fs::create_dir(&root).expect("create test directory");
    let storage = SelectiveFilesystemStorage {
        output_folder: root.clone(),
        selected_files: Default::default(),
        file_paths: Default::default(),
        slots: Default::default(),
    };
    let season = Path::new("season");
    let sibling = season.join("other.txt");
    std::fs::create_dir(root.join(season)).expect("create season directory");
    std::fs::write(root.join(&sibling), b"keep").expect("write sibling");

    storage.remove_directory_if_empty(season).expect("nonempty");
    assert!(storage.remove_directory_if_empty(&sibling).is_err());
    assert_eq!(
        std::fs::read(root.join(&sibling)).expect("read sibling"),
        b"keep"
    );

    std::fs::remove_file(root.join(sibling)).expect("remove sibling");
    storage.remove_directory_if_empty(season).expect("empty");
    assert!(!root.join(season).exists());
    storage.remove_directory_if_empty(season).expect("missing");
    std::fs::remove_dir(root).expect("clean up fixture");
}

#[tokio::test]
async fn cancelling_a_retired_session_signals_its_children_across_clones() {
    let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
        .await
        .expect("create session");
    let child = adapter.session.cancellation_token().child_token();
    assert!(!child.is_cancelled());

    adapter.clone().cancel_session();
    assert!(child.is_cancelled());
    adapter.cancel_session();
    assert!(adapter.session.cancellation_token().is_cancelled());

    let replacement = TorrentAdapter::new(std::env::temp_dir(), true)
        .await
        .expect("create replacement");
    assert!(!replacement.session.cancellation_token().is_cancelled());
    assert_eq!(replacement.session_payload_bytes(), (0, 0));
}

#[tokio::test]
async fn duplicate_owner_retry_keeps_the_storage_selection() {
    use std::sync::Arc;

    use crate::domain::DownloadId;

    let dir = std::env::temp_dir().join(format!("rustorrent-retry-{}", std::process::id()));
    let adapter = TorrentAdapter::new(dir.clone(), true)
        .await
        .expect("session");
    let path = dir.join("test.torrent");
    std::fs::write(
        &path,
        b"d4:infod6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces20:01234567890123456789ee",
    )
    .expect("write torrent");
    let id = DownloadId::new(10);
    adapter
        .add_torrent_file(id, &path, Some(vec![0]))
        .await
        .expect("add");
    let selection = || Arc::clone(&adapter.selected_sets.lock().expect("selections")[&id]);
    let original = selection();
    adapter.pause(id).await.expect("pause");
    adapter
        .add_torrent_file(id, &path, None)
        .await
        .expect("retry");
    assert!(Arc::ptr_eq(&original, &selection()));
    let handle = adapter
        .session
        .get(adapter.lookup_id(id).expect("id").into())
        .expect("handle");
    assert!(!handle.is_paused());
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn duplicate_owner_retry_restarts_a_failed_torrent() {
    use crate::domain::DownloadId;
    use std::time::Duration;
    use tokio::time::timeout;

    let dir = std::env::temp_dir().join(format!("rustorrent-error-retry-{}", std::process::id()));
    let adapter = TorrentAdapter::new(dir.clone(), true)
        .await
        .expect("session");
    let path = dir.join("test.torrent");
    let payload = dir.join("x");
    // The missing piece hash fails verification only when the piece is present.
    std::fs::write(&payload, b"x").expect("write piece");
    std::fs::write(
        &path,
        b"d4:infod6:lengthi1e4:name1:x12:piece lengthi16384e6:pieces0:ee",
    )
    .expect("write torrent");
    let id = DownloadId::new(11);
    let meta = adapter
        .add_torrent_file(id, &path, Some(vec![0]))
        .await
        .expect("add");
    let handle = adapter
        .session
        .get(adapter.lookup_id(id).expect("id").into())
        .expect("handle");
    let deadline = Duration::from_secs(5);
    timeout(deadline, handle.wait_until_initialized())
        .await
        .expect("verification timed out")
        .expect_err("missing piece hash");
    assert!(!handle.is_paused());

    std::fs::remove_file(&payload).expect("remove piece");
    std::fs::create_dir(&payload).expect("block file creation");
    let err = adapter
        .add_torrent_file(id, &path, None)
        .await
        .expect_err("storage is blocked");
    assert!(err.contains("failed to resume torrent"), "{err}");

    std::fs::remove_dir(&payload).expect("unblock file creation");
    let magnet = format!("magnet:?xt=urn:btih:{}", meta.info_hash);
    let other = DownloadId::new(12);
    adapter
        .add_magnet(other, &magnet, None)
        .await
        .expect_err("another task cannot restart the failed owner");
    assert!(!adapter.is_managed(other));
    assert!(!payload.exists());
    adapter.add_magnet(id, &magnet, None).await.expect("retry");
    timeout(deadline, handle.wait_until_initialized())
        .await
        .expect("retry timed out")
        .expect("original handle restarted");
    assert!(handle.live().is_some());
    assert_eq!(handle.only_files(), Some(vec![0]));
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn remove_preserves_tracking_when_session_delete_fails() {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use crate::domain::DownloadId;

    let adapter = TorrentAdapter::new(std::env::temp_dir(), true)
        .await
        .expect("create session");
    let id = DownloadId::new(77);
    adapter
        .handles
        .lock()
        .expect("handles lock")
        .insert(id, 999_999);
    adapter
        .selected_sets
        .lock()
        .expect("selected lock")
        .insert(id, Arc::new(Mutex::new(Some(HashSet::from([0usize])))));

    let err = adapter
        .remove(id, false)
        .await
        .expect_err("unknown rqbit_id must fail");
    assert!(err.contains("failed to remove torrent"));
    assert!(adapter.has_handle(id));
    assert!(adapter.is_managed(id));
}

#[test]
fn skipped_boundary_cache_enforces_byte_and_entry_limits() {
    use super::{FileSlot, MAX_SKIPPED_BOUNDARY_BYTES, MAX_SKIPPED_BOUNDARY_ENTRIES};

    let storage = SelectiveFilesystemStorage {
        output_folder: std::env::temp_dir(),
        selected_files: Default::default(),
        file_paths: Default::default(),
        slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
            boundary: std::collections::HashMap::new(),
            cached_bytes: 0,
        }]),
    };

    // Writing more than MAX_SKIPPED_BOUNDARY_ENTRIES evicts older entries.
    for i in 0..80u64 {
        storage
            .pwrite_all(0, i * 16, &[0xAAu8; 16])
            .expect("write small chunk");
    }
    // Writing an oversized chunk (> MAX_SKIPPED_BOUNDARY_BYTES) is dropped without panic.
    let oversized = vec![0xBBu8; MAX_SKIPPED_BOUNDARY_BYTES + 1];
    storage
        .pwrite_all(0, 999_999, &oversized)
        .expect("drop oversized chunk");

    let guard = storage.slots.lock().expect("slots lock");
    match &guard[0] {
        FileSlot::Skipped {
            boundary,
            cached_bytes,
        } => {
            assert!(boundary.len() <= MAX_SKIPPED_BOUNDARY_ENTRIES);
            assert!(*cached_bytes <= MAX_SKIPPED_BOUNDARY_BYTES);
            assert!(!boundary.contains_key(&999_999));
        }
        FileSlot::Disk { .. } => panic!("expected skipped slot"),
    }
}

#[test]
fn skipped_slot_pread_fails_when_uncovered_and_succeeds_when_covered() {
    use super::FileSlot;

    let mut boundary = std::collections::HashMap::new();
    boundary.insert(0u64, b"hello ".to_vec());
    boundary.insert(6u64, b"world".to_vec());

    let empty_storage = SelectiveFilesystemStorage {
        output_folder: std::env::temp_dir(),
        selected_files: Default::default(),
        file_paths: Default::default(),
        slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
            boundary: std::collections::HashMap::new(),
            cached_bytes: 0,
        }]),
    };
    let mut buf = [0u8; 11];
    assert!(
        empty_storage.pread_exact(0, 0, &mut buf).is_err(),
        "uncovered skipped range must fail rather than returning zero bytes"
    );

    let partial_storage = SelectiveFilesystemStorage {
        output_folder: std::env::temp_dir(),
        selected_files: Default::default(),
        file_paths: Default::default(),
        slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
            boundary: std::collections::HashMap::from([(0u64, b"hello".to_vec())]),
            cached_bytes: 5,
        }]),
    };
    assert!(partial_storage.pread_exact(0, 0, &mut buf).is_err());

    let covered_storage = SelectiveFilesystemStorage {
        output_folder: std::env::temp_dir(),
        selected_files: Default::default(),
        file_paths: Default::default(),
        slots: std::sync::Mutex::new(vec![FileSlot::Skipped {
            boundary,
            cached_bytes: 11,
        }]),
    };
    covered_storage
        .pread_exact(0, 0, &mut buf)
        .expect("fully covered boundary range should succeed");
    assert_eq!(&buf, b"hello world");
}

#[test]
fn selective_storage_benchmark_fixture_replaces_blocks_and_reports_write_failure() {
    use super::selective_storage_benchmark_fixture;
    use std::fs::File;

    let dir = std::env::temp_dir().join(format!("biotorrent-bench-test-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fresh scratch directory");
    let path = dir.join("selected.bin");
    let mut disk = [0; 16_384];
    let mut skipped = [0; 16_384];
    {
        let roundtrip = selective_storage_benchmark_fixture(
            &dir,
            File::create_new(&path).expect("create file"),
        );
        for byte in [1, 2] {
            let block = [byte; 16_384];
            roundtrip(&block, &mut disk, &mut skipped).expect("covered and uncovered reads");
            assert_eq!(disk, block);
            assert_eq!(skipped, block);
        }
    }
    let bytes = std::fs::read(&path).expect("selected bytes");
    assert_eq!(&bytes[..16_384], &[0; 16_384]);
    assert_eq!(&bytes[16_384..], &[2; 16_384]);
    assert!(!dir.join("skipped.bin").try_exists().expect("check skipped"));
    let readonly = File::open(&path).expect("open read-only");
    selective_storage_benchmark_fixture(&dir, readonly)(&[3; 16_384], &mut disk, &mut skipped)
        .expect_err("cannot write a read-only handle");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn disk_slot_positional_read_and_write_roundtrip() {
    use super::FileSlot;

    let dir = std::env::temp_dir().join(format!(
        "biotorrent-positional-io-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let file_path = dir.join("data.bin");
    let file =
        std::sync::Arc::new(SelectiveFilesystemStorage::open_disk_file(&file_path).expect("open"));

    let storage = SelectiveFilesystemStorage {
        output_folder: dir.clone(),
        selected_files: Default::default(),
        file_paths: std::sync::Mutex::new(vec![Some(file_path)]),
        slots: std::sync::Mutex::new(vec![FileSlot::Disk { file }]),
    };

    storage.pwrite_all(0, 4, b"RUST").expect("positional write");
    let mut buf = [0u8; 4];
    storage
        .pread_exact(0, 4, &mut buf)
        .expect("positional read");
    assert_eq!(&buf, b"RUST");
    assert!(storage.pread_exact(0, 100, &mut buf).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
