//! Deterministic local BitTorrent adapter tests using a synthetic bencode `.torrent`.
//!
//! Zero public trackers, zero copyrighted payloads, and DHT disabled.

use std::path::PathBuf;

use rustorrent::adapters::torrent::{TorrentAdapter, inspect_torrent_bytes};
use rustorrent::domain::DownloadId;

async fn wait_for_initial_check(
    adapter: &TorrentAdapter,
    id: DownloadId,
) -> rustorrent::adapters::torrent::TorrentStatsSnapshot {
    for _ in 0..200 {
        if let Some(snapshot) = adapter.stats_snapshot(id)
            && !snapshot.is_checking
        {
            return snapshot;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("initial torrent verification timed out");
}

async fn paused_checkpoint_fixture(label: &str) -> (PathBuf, PathBuf, DownloadId) {
    let dir = temp_torrent_dir(label);
    let out = dir.join("out");
    std::fs::create_dir_all(&out).expect("create output");
    let source = dir.join("zeros.torrent");
    std::fs::write(
        &source,
        synthetic_zero_torrent_bytes(SYNTHETIC_PIECE_LENGTH),
    )
    .expect("metainfo");
    std::fs::write(
        out.join("zeros.bin"),
        vec![0; SYNTHETIC_PIECE_LENGTH as usize],
    )
    .expect("payload");
    let adapter = TorrentAdapter::new(out, true)
        .await
        .expect("session")
        .with_resume_cache(dir.join("resume"));
    let id = DownloadId::new(63);
    adapter
        .add_torrent_file(id, &source, Some(vec![0]))
        .await
        .expect("add");
    assert!(wait_for_initial_check(&adapter, id).await.finished);
    adapter.pause(id).await.expect("pause with checkpoint");
    adapter.cancel_session();
    drop(adapter);
    (dir, source, id)
}

#[tokio::test]
async fn pause_saves_verified_checkpoint_and_restart_consumes_it() {
    let (dir, source, id) = paused_checkpoint_fixture("checkpoint-restart").await;
    let cache = dir.join("resume/63.json");
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&cache).expect("checkpoint")).expect("JSON");
    assert_eq!(saved["task_id"], 63);
    assert_eq!(saved["piece_count"], 1);
    assert_eq!(saved["verified_pieces"], serde_json::json!([128]));
    let adapter = TorrentAdapter::new(dir.join("out"), true)
        .await
        .expect("restarted session")
        .with_resume_cache(dir.join("resume"));
    adapter
        .add_torrent_file(id, &source, Some(vec![0]))
        .await
        .expect("restore");
    assert!(wait_for_initial_check(&adapter, id).await.finished);
    assert_eq!(
        std::fs::metadata(&cache)
            .expect("consumed checkpoint")
            .len(),
        0
    );
    assert_eq!(adapter.session_payload_bytes(), (0, 0));
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn corrupted_sample_is_rechecked_even_when_payload_identity_and_timestamp_match() {
    let (dir, source, id) = paused_checkpoint_fixture("checkpoint-sampled-corruption").await;
    let payload = dir.join("out/zeros.bin");
    let modified = std::fs::metadata(&payload)
        .expect("payload metadata")
        .modified()
        .unwrap();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&payload)
        .unwrap();
    std::io::Write::write_all(&mut file, &vec![1; SYNTHETIC_PIECE_LENGTH as usize]).unwrap();
    file.set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert_eq!(
        std::fs::metadata(&payload).unwrap().modified().unwrap(),
        modified
    );

    let adapter = TorrentAdapter::new(dir.join("out"), true)
        .await
        .expect("restarted session")
        .with_resume_cache(dir.join("resume"));
    adapter
        .add_torrent_file(id, &source, Some(vec![0]))
        .await
        .expect("sample fallback");
    let snapshot = wait_for_initial_check(&adapter, id).await;
    assert!(
        !snapshot.finished,
        "a corrupt verified sample must be rejected"
    );
    assert_eq!(snapshot.bytes_done, 0);
    assert_eq!(adapter.session_payload_bytes(), (0, 0));
    assert_eq!(
        std::fs::metadata(dir.join("resume/63.json")).unwrap().len(),
        0
    );
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn checkpoint_rejects_missing_changed_truncated_and_enlarged_payloads_before_init() {
    for case in ["missing", "changed", "truncated", "enlarged"] {
        let (dir, source, id) = paused_checkpoint_fixture(case).await;
        let payload = dir.join("out/zeros.bin");
        match case {
            "missing" => std::fs::remove_file(&payload).expect("remove payload"),
            "changed" => std::fs::write(&payload, vec![1; SYNTHETIC_PIECE_LENGTH as usize])
                .expect("change payload"),
            "truncated" => std::fs::File::options()
                .write(true)
                .open(&payload)
                .expect("open")
                .set_len(1)
                .expect("truncate"),
            "enlarged" => std::fs::File::options()
                .write(true)
                .open(&payload)
                .expect("open")
                .set_len(SYNTHETIC_PIECE_LENGTH + 1)
                .expect("enlarge"),
            _ => unreachable!(),
        }
        let adapter = TorrentAdapter::new(dir.join("out"), true)
            .await
            .expect("session")
            .with_resume_cache(dir.join("resume"));
        adapter
            .add_torrent_file(id, &source, Some(vec![0]))
            .await
            .expect("restore");
        let snapshot = wait_for_initial_check(&adapter, id).await;
        if case != "enlarged" {
            assert!(!snapshot.finished, "{case} payload trusted");
            assert_eq!(snapshot.bytes_done, 0, "{case} payload trusted");
        }
        assert_eq!(
            std::fs::metadata(dir.join("resume/63.json"))
                .expect("invalidated cache")
                .len(),
            0
        );
        adapter.remove(id, false).await.expect("remove");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[tokio::test]
async fn invalid_checkpoint_falls_back_and_removal_invalidates_a_clean_checkpoint() {
    let (dir, source, id) = paused_checkpoint_fixture("checkpoint-invalid").await;
    let cache = dir.join("resume/63.json");
    std::fs::write(&cache, b"{broken").expect("corrupt cache");
    let adapter = TorrentAdapter::new(dir.join("out"), true)
        .await
        .expect("session")
        .with_resume_cache(dir.join("resume"));
    adapter
        .add_torrent_file(id, &source, Some(vec![0]))
        .await
        .expect("fallback");
    assert!(wait_for_initial_check(&adapter, id).await.finished);
    adapter.pause(id).await.expect("save clean checkpoint");
    assert!(std::fs::metadata(&cache).expect("cache").len() > 0);
    adapter.remove(id, false).await.expect("remove");
    assert!(
        !cache.exists(),
        "removed tasks release the checkpoint inode"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn failed_checkpoint_invalidation_prevents_payload_initialization() {
    let dir = temp_torrent_dir("checkpoint-dirty-failure");
    std::fs::create_dir_all(dir.join("resume/63.json")).expect("invalid checkpoint directory");
    let source = dir.join("hello.torrent");
    std::fs::write(&source, synthetic_torrent_bytes()).expect("metainfo");
    let adapter = TorrentAdapter::new(dir.join("out"), true)
        .await
        .expect("session")
        .with_resume_cache(dir.join("resume"));
    let error = adapter
        .add_torrent_file(DownloadId::new(63), &source, None)
        .await
        .expect_err("unsafe startup must stop");
    assert!(error.contains("checkpoint"), "{error}");
    assert!(!dir.join("out/hello.txt").exists());
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn failed_payload_initialization_leaves_no_reusable_checkpoint() {
    let (dir, source, id) = paused_checkpoint_fixture("checkpoint-prior-error").await;
    let payload = dir.join("out/zeros.bin");
    std::fs::remove_file(&payload).expect("remove old file");
    std::fs::create_dir(&payload).expect("force storage error");
    let adapter = TorrentAdapter::new(dir.join("out"), true)
        .await
        .expect("session")
        .with_resume_cache(dir.join("resume"));
    adapter
        .add_torrent_file(id, &source, Some(vec![0]))
        .await
        .expect_err("directory is not writable payload storage");
    assert_eq!(
        std::fs::metadata(dir.join("resume/63.json"))
            .expect("invalidated checkpoint")
            .len(),
        0
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// Builds a tiny valid v1 `.torrent` byte buffer for `hello.txt` (11 bytes: `"hello world"`).
///
/// SHA-1("hello world") = 2aae6c35c94fcfb415dbe95f408b9ce91ee846ed.
fn synthetic_torrent_bytes() -> Vec<u8> {
    let sha1_hello_world: [u8; 20] = [
        0x2a, 0xae, 0x6c, 0x35, 0xc9, 0x4f, 0xcf, 0xb4, 0x15, 0xdb, 0xe9, 0x5f, 0x40, 0x8b, 0x9c,
        0xe9, 0x1e, 0xe8, 0x46, 0xed,
    ];

    let mut out = Vec::new();
    // d4:infod6:lengthi11e4:name9:hello.txt12:piece lengthi16384e6:pieces20:<20 bytes>ee
    out.extend_from_slice(
        b"d4:infod6:lengthi11e4:name9:hello.txt12:piece lengthi16384e6:pieces20:",
    );
    out.extend_from_slice(&sha1_hello_world);
    out.extend_from_slice(b"ee");
    out
}

const SYNTHETIC_PIECE_LENGTH: u64 = 16 * 1024;
const SHA1_OF_ZERO_PIECE: [u8; 20] = [
    0x89, 0x72, 0x56, 0xb6, 0x70, 0x9e, 0x1a, 0x4d, 0xa9, 0xda, 0xba, 0x92, 0xb6, 0xbd, 0xe3, 0x9c,
    0xcf, 0xcc, 0xd8, 0xc1,
];

/// Builds a synthetic single-file torrent containing only zero bytes. The length must be an exact
/// number of pieces so every piece uses the same known SHA-1 digest.
fn synthetic_zero_torrent_bytes(length: u64) -> Vec<u8> {
    assert!(length > 0 && length.is_multiple_of(SYNTHETIC_PIECE_LENGTH));
    let hash_bytes_length = length / SYNTHETIC_PIECE_LENGTH * SHA1_OF_ZERO_PIECE.len() as u64;
    let mut out = format!(
        "d4:infod6:lengthi{length}e4:name9:zeros.bin12:piece lengthi{SYNTHETIC_PIECE_LENGTH}e6:pieces{hash_bytes_length}:",
    )
    .into_bytes();
    for _ in 0..length / SYNTHETIC_PIECE_LENGTH {
        out.extend_from_slice(&SHA1_OF_ZERO_PIECE);
    }
    out.extend_from_slice(b"ee");
    out
}

fn temp_torrent_dir(label: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!(
        "rustorrent_torrent_{label}_{}_{nanos}_{seq}",
        std::process::id()
    ))
}

#[test]
fn inspect_torrent_bytes_extracts_metadata_and_files() {
    let bytes = synthetic_torrent_bytes();
    let meta = inspect_torrent_bytes(&bytes).expect("valid synthetic torrent");

    assert_eq!(meta.name, "hello.txt");
    assert_eq!(meta.total_bytes, 11);
    assert_eq!(meta.files.len(), 1);
    assert_eq!(meta.files[0].relative_path, "hello.txt");
    assert_eq!(meta.files[0].length_bytes, 11);
    assert!(!meta.info_hash.is_empty());
}

#[tokio::test]
async fn local_session_adds_pauses_resumes_and_removes_synthetic_torrent() {
    let dir = temp_torrent_dir("lifecycle");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("hello.torrent");
    std::fs::write(&torrent_path, synthetic_torrent_bytes()).expect("write torrent");

    let out_dir = dir.join("out");
    let adapter = TorrentAdapter::new(out_dir, true)
        .await
        .expect("create local session");
    assert_eq!(adapter.session_payload_bytes(), (0, 0));

    let id = DownloadId::new(1);
    let meta = adapter
        .add_torrent_file(id, &torrent_path, None)
        .await
        .expect("add synthetic torrent");
    assert_eq!(meta.name, "hello.txt");
    assert_eq!(meta.total_bytes, 11);

    let snap = adapter.stats_snapshot(id).expect("stats snapshot");
    assert_eq!(snap.download_id, id);
    assert_eq!(snap.bytes_total, 11);

    adapter.pause(id).await.expect("pause");
    adapter.resume(id).await.expect("resume");
    assert_eq!(adapter.session_payload_bytes(), (0, 0));
    adapter.remove(id, false).await.expect("remove");

    assert!(adapter.stats_snapshot(id).is_none());
    assert_eq!(adapter.session_payload_bytes(), (0, 0));
    let _ = std::fs::remove_dir_all(&dir);
}

fn bencode_str(s: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", s.len()).into_bytes();
    out.extend_from_slice(s);
    out
}

fn synthetic_two_file_torrent_bytes() -> Vec<u8> {
    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bencode_str(b"files"));
    info.push(b'l');
    for (name, len) in [("episode1.mkv", 8u64), ("episode2.mkv", 8u64)] {
        info.push(b'd');
        info.extend_from_slice(&bencode_str(b"length"));
        info.extend_from_slice(format!("i{len}e").as_bytes());
        info.extend_from_slice(&bencode_str(b"path"));
        info.push(b'l');
        info.extend_from_slice(&bencode_str(name.as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend_from_slice(&bencode_str(b"name"));
    info.extend_from_slice(&bencode_str(b"ShowSeason1"));
    info.extend_from_slice(&bencode_str(b"piece length"));
    info.extend_from_slice(b"i16384e");
    info.extend_from_slice(&bencode_str(b"pieces"));
    info.extend_from_slice(&bencode_str(&[0x22u8; 20]));
    info.push(b'e');

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bencode_str(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

#[tokio::test]
async fn duplicate_torrent_cannot_control_or_delete_the_original() {
    let dir = temp_torrent_dir("duplicate");
    let out = dir.join("out");
    let adapter = TorrentAdapter::new(out.clone(), true)
        .await
        .expect("session");
    let path = dir.join("season.torrent");
    let copy = dir.join("copy.torrent");
    std::fs::write(&path, synthetic_two_file_torrent_bytes()).expect("write torrent");
    std::fs::copy(&path, &copy).expect("copy torrent");
    let owner = DownloadId::new(10);
    let duplicate = DownloadId::new(11);
    let meta = adapter
        .add_torrent_file(owner, &path, Some(vec![0]))
        .await
        .expect("add owner");
    adapter.pause(owner).await.expect("pause owner");

    let err = adapter
        .clone()
        .add_torrent_file(duplicate, &copy, Some(vec![1]))
        .await
        .expect_err("same info hash");
    assert!(err.contains("already managed"), "{err}");
    assert!(!adapter.has_handle(duplicate));
    assert!(
        adapter
            .update_selected_files(duplicate, &[1])
            .await
            .is_err()
    );
    adapter
        .remove(duplicate, true)
        .await
        .expect("remove rejected task");
    assert!(out.join("episode1.mkv").exists());
    assert!(!out.join("episode2.mkv").exists());
    let files = adapter.file_entries(owner).expect("owner still registered");
    assert!(files[0].selected && !files[1].selected);

    let magnet = format!("magnet:?xt=urn:btih:{}", meta.info_hash);
    let err = adapter
        .add_magnet(duplicate, &magnet, None)
        .await
        .expect_err("magnet duplicate");
    assert!(err.contains("already managed"), "{err}");
    assert!(!adapter.is_managed(duplicate));
    adapter.resume(owner).await.expect("owner remained paused");
    let retry = adapter
        .add_magnet(owner, &magnet, None)
        .await
        .expect("reuse local metadata");
    assert_eq!(retry.info_hash, meta.info_hash);
    assert_eq!(adapter.file_entries(owner).expect("same selection"), files);
    adapter.remove(owner, false).await.expect("remove owner");
    adapter
        .add_torrent_file(duplicate, &copy, Some(vec![1]))
        .await
        .expect("hash released");
    adapter
        .remove(duplicate, false)
        .await
        .expect("remove new owner");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn duplicate_task_id_cannot_replace_an_existing_torrent() {
    let dir = temp_torrent_dir("duplicate-id");
    let out = dir.join("out");
    let adapter = TorrentAdapter::new(out.clone(), true)
        .await
        .expect("session");
    let path = dir.join("original.torrent");
    std::fs::write(&path, synthetic_two_file_torrent_bytes()).expect("write original");
    let id = DownloadId::new(12);
    adapter
        .add_torrent_file(id, &path, Some(vec![0]))
        .await
        .expect("add original");
    std::fs::write(&path, synthetic_torrent_bytes()).expect("replace metadata");
    adapter
        .add_torrent_file(id, &path, None)
        .await
        .expect_err("different info hash");
    assert!(!out.join("hello.txt").exists());
    assert_eq!(adapter.file_entries(id).expect("original").len(), 2);
    adapter.remove(id, false).await.expect("remove original");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_concurrent_adds_have_one_owner_across_clones() {
    let dir = temp_torrent_dir("duplicate-race");
    let adapter = TorrentAdapter::new(dir.join("out"), true)
        .await
        .expect("session");
    let path = dir.join("season.torrent");
    std::fs::write(&path, synthetic_two_file_torrent_bytes()).expect("write torrent");
    let first = DownloadId::new(13);
    let second = DownloadId::new(14);
    let other = adapter.clone();
    let other_path = path.clone();
    let competing = tokio::spawn(async move {
        other
            .add_torrent_file(second, &other_path, Some(vec![1]))
            .await
    });
    let a = adapter.add_torrent_file(first, &path, Some(vec![0])).await;
    let b = competing.await.expect("join");
    let (owner, loser, selected) = match (a, b) {
        (Ok(_), Err(_)) => (first, second, 0),
        (Err(_), Ok(_)) => (second, first, 1),
        _ => panic!("exactly one add must succeed"),
    };
    assert!(!adapter.is_managed(loser));
    assert!(adapter.file_entries(owner).expect("owner")[selected].selected);
    adapter.remove(owner, false).await.expect("remove owner");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn only_files_does_not_create_unselected_files_on_disk() {
    let dir = temp_torrent_dir("selective");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("show.torrent");
    std::fs::write(&torrent_path, synthetic_two_file_torrent_bytes()).expect("write torrent");

    let out_dir = dir.join("out");
    let adapter = TorrentAdapter::new(out_dir.clone(), true)
        .await
        .expect("create local session");

    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add selective torrent");

    assert!(out_dir.join("episode1.mkv").exists());
    assert!(!out_dir.join("episode2.mkv").exists());

    adapter.remove(id, false).await.expect("remove");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deleting_last_selected_file_keeps_the_shared_output_directory() {
    let dir = temp_torrent_dir("delete-selective");
    let out_dir = dir.join("out");
    let adapter = TorrentAdapter::new(out_dir.clone(), true)
        .await
        .expect("create session");
    let torrent_path = dir.join("season.torrent");
    std::fs::write(&torrent_path, synthetic_two_file_torrent_bytes()).expect("write torrent");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add selective torrent");
    assert!(out_dir.join("episode1.mkv").exists());

    adapter.remove(id, true).await.expect("delete files");

    assert!(
        out_dir.is_dir(),
        "the shared download directory must survive"
    );
    assert_eq!(std::fs::read_dir(&out_dir).expect("list output").count(), 0);
    std::fs::remove_dir_all(dir).expect("clean up fixture");
}

#[tokio::test]
async fn pause_and_resume_keeps_torrent_managed_without_creating_unselected_files() {
    let dir = temp_torrent_dir("pause-resume");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("show.torrent");
    std::fs::write(&torrent_path, synthetic_two_file_torrent_bytes()).expect("write torrent");

    let out_dir = dir.join("out");
    let adapter = TorrentAdapter::new(out_dir.clone(), true)
        .await
        .expect("create session");

    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add selective torrent");
    assert!(adapter.is_managed(id));

    adapter.pause(id).await.expect("pause");
    adapter.resume(id).await.expect("resume");

    // Calling add_torrent_file again hits AlreadyManaged and unpauses cleanly.
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("re-add AlreadyManaged");

    assert!(out_dir.join("episode1.mkv").exists());
    assert!(!out_dir.join("episode2.mkv").exists());

    adapter.remove(id, false).await.expect("remove");
    let _ = std::fs::remove_dir_all(&dir);
}

// These tests use the current-thread runtime so the initial check cannot finish
// between adding the torrent and requesting a pause in the same poll.
async fn paused_check(selection: Option<Vec<usize>>) -> (TorrentAdapter, DownloadId, PathBuf) {
    let dir = temp_torrent_dir("paused-check");
    let adapter = TorrentAdapter::new(dir.clone(), true)
        .await
        .expect("offline session");
    let source = dir.join("show.torrent");
    std::fs::write(&source, synthetic_two_file_torrent_bytes()).expect("write fixture");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &source, selection)
        .await
        .expect("add torrent");
    adapter.pause(id).await.expect("pause check");
    assert!(adapter.stats_snapshot(id).expect("managed").is_checking);
    (adapter, id, dir)
}

async fn resume_check(adapter: &TorrentAdapter, id: DownloadId) {
    adapter.resume(id).await.expect("resume check");
    for _ in 0..100 {
        if !adapter.stats_snapshot(id).expect("managed").is_checking {
            assert_eq!(adapter.session_payload_bytes(), (0, 0));
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("verification did not finish after resume");
}

#[tokio::test]
async fn paused_check_accepts_reapplying_the_same_selection_before_resume() {
    let (adapter, id, dir) = paused_check(Some(vec![0])).await;
    adapter
        .update_selected_files(id, &[0])
        .await
        .expect("reapply selection");
    resume_check(&adapter, id).await;
    assert!(!dir.join("episode2.mkv").exists());
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn paused_check_treats_all_indices_as_the_implicit_all_selection() {
    let (adapter, id, dir) = paused_check(None).await;
    assert!(adapter.update_selected_files(id, &[0, 2]).await.is_err());
    adapter
        .update_selected_files(id, &[1, 0, 1])
        .await
        .expect("reapply all files");
    resume_check(&adapter, id).await;
    assert!(
        adapter
            .file_entries(id)
            .expect("files")
            .iter()
            .all(|file| file.selected)
    );
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn paused_check_rejects_changes_without_promoting_skipped_files_on_resume() {
    let (adapter, id, dir) = paused_check(Some(vec![0])).await;
    assert!(adapter.update_selected_files(id, &[0, 1]).await.is_err());
    // Resume directly so another selection update cannot mask a storage mutation.
    resume_check(&adapter, id).await;
    assert!(!adapter.file_entries(id).expect("files")[1].selected);
    assert!(!dir.join("episode2.mkv").exists());
    adapter.remove(id, false).await.expect("remove");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn reopening_session_resumes_existing_bytes_on_disk_without_redownloading() {
    let dir = temp_torrent_dir("restart-resume");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("hello.torrent");
    std::fs::write(&torrent_path, synthetic_torrent_bytes()).expect("write torrent");

    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");
    // Simulate a payload that was already downloaded on disk before closing the app.
    std::fs::write(out_dir.join("hello.txt"), b"hello world").expect("write existing payload");

    let adapter = TorrentAdapter::new(out_dir, true)
        .await
        .expect("create new session after restart");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("re-add torrent");

    let mut finished = false;
    for _ in 0..40 {
        if let Some(snap) = adapter.stats_snapshot(id)
            && snap.finished
        {
            assert_eq!(snap.bytes_done, 11);
            finished = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(finished, "librqbit should verify existing bytes on disk");
    assert_eq!(adapter.session_payload_bytes(), (0, 0));

    adapter.remove(id, false).await.expect("remove");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_or_truncated_zero_data_is_not_accepted_as_verified() {
    for (case, existing_length) in [("missing", None), ("truncated", Some(1u64))] {
        let dir = temp_torrent_dir(case);
        std::fs::create_dir_all(&dir).expect("create test directory");
        let torrent_path = dir.join("zeros.torrent");
        std::fs::write(
            &torrent_path,
            synthetic_zero_torrent_bytes(SYNTHETIC_PIECE_LENGTH),
        )
        .expect("write torrent metadata");

        let out_dir = dir.join("out");
        std::fs::create_dir_all(&out_dir).expect("create output directory");
        if let Some(length) = existing_length {
            std::fs::write(out_dir.join("zeros.bin"), vec![0; length as usize])
                .expect("write truncated payload");
        }

        let adapter = TorrentAdapter::new(out_dir.clone(), true)
            .await
            .expect("create local session");
        let id = DownloadId::new(1);
        adapter
            .add_torrent_file(id, &torrent_path, Some(vec![0]))
            .await
            .expect("add synthetic torrent");

        let mut checked = None;
        for _ in 0..80 {
            if let Some(snapshot) = adapter.stats_snapshot(id)
                && !snapshot.is_checking
            {
                checked = Some(snapshot);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let snapshot = checked.expect("initial verification should finish");
        assert!(
            !snapshot.finished,
            "{case} zero bytes must not pass the piece checksum as if the payload existed"
        );
        assert_eq!(snapshot.bytes_done, 0);

        adapter.remove(id, false).await.expect("remove torrent");
        std::fs::remove_dir_all(&dir).expect("remove test directory");
    }
}

#[tokio::test]
async fn complete_zero_data_passes_torrent_piece_verification() {
    let dir = temp_torrent_dir("valid-zero-payload");
    std::fs::create_dir_all(&dir).expect("create test directory");
    let torrent_path = dir.join("zeros.torrent");
    std::fs::write(
        &torrent_path,
        synthetic_zero_torrent_bytes(SYNTHETIC_PIECE_LENGTH),
    )
    .expect("write torrent metadata");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("create output directory");
    std::fs::write(
        out_dir.join("zeros.bin"),
        vec![0; SYNTHETIC_PIECE_LENGTH as usize],
    )
    .expect("write complete payload");

    let adapter = TorrentAdapter::new(out_dir, true)
        .await
        .expect("create local session");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add synthetic torrent");

    let mut snapshot = None;
    for _ in 0..80 {
        if let Some(current) = adapter.stats_snapshot(id)
            && !current.is_checking
        {
            snapshot = Some(current);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let snapshot = snapshot.expect("initial verification should finish");
    assert!(snapshot.finished);
    assert_eq!(snapshot.bytes_done, SYNTHETIC_PIECE_LENGTH);

    adapter.remove(id, false).await.expect("remove torrent");
    std::fs::remove_dir_all(&dir).expect("remove test directory");
}

/// Measures engine initialization on a sparse synthetic payload; this is a repeatable local probe,
/// not a substitute for cold-cache benchmarks on real storage devices.
#[tokio::test]
#[ignore = "manual strict torrent verification benchmark; run with --ignored --nocapture"]
async fn benchmark_strict_torrent_verification_of_256_mib_existing_payload() {
    const PAYLOAD_LENGTH: u64 = 256 * 1024 * 1024;
    let dir = temp_torrent_dir("verification-benchmark");
    std::fs::create_dir_all(&dir).expect("create benchmark directory");
    let torrent_path = dir.join("zeros.torrent");
    std::fs::write(&torrent_path, synthetic_zero_torrent_bytes(PAYLOAD_LENGTH))
        .expect("write torrent metadata");
    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("create output directory");
    std::fs::File::create(out_dir.join("zeros.bin"))
        .expect("create sparse payload")
        .set_len(PAYLOAD_LENGTH)
        .expect("set sparse payload length");

    let adapter = TorrentAdapter::new(out_dir, true)
        .await
        .expect("create local session");
    let started = std::time::Instant::now();
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add synthetic torrent");

    let mut snapshot = None;
    for _ in 0..400 {
        if let Some(current) = adapter.stats_snapshot(id)
            && !current.is_checking
        {
            snapshot = Some(current);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let snapshot = snapshot.expect("benchmark verification should finish within 10 seconds");
    assert!(snapshot.finished, "sparse zero payload should verify");
    eprintln!(
        "strictly verified {PAYLOAD_LENGTH} bytes in {:?}",
        started.elapsed()
    );

    adapter.remove(id, false).await.expect("remove torrent");
    std::fs::remove_dir_all(&dir).expect("remove benchmark directory");
}

#[tokio::test]
async fn update_selected_files_toggles_files_live_without_creating_unselected_stubs() {
    let dir = temp_torrent_dir("live-select");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("season.torrent");
    std::fs::write(&torrent_path, synthetic_two_file_torrent_bytes()).expect("write torrent");

    let out_dir = dir.join("out");
    let adapter = TorrentAdapter::new(out_dir.clone(), true)
        .await
        .expect("create session");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add torrent");

    assert!(out_dir.join("episode1.mkv").exists());
    assert!(!out_dir.join("episode2.mkv").exists());

    // Wait for librqbit's background initialization/checking to transition to Live/Paused.
    for _ in 0..40 {
        if let Some(snap) = adapter.stats_snapshot(id)
            && !snap.is_checking
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    adapter
        .update_selected_files(id, &[0, 1])
        .await
        .expect("select second file live");
    let entries = adapter.file_entries(id).expect("file entries");
    assert!(entries[0].selected && entries[1].selected);

    adapter
        .update_selected_files(id, &[0])
        .await
        .expect("skip second file live");
    let entries = adapter.file_entries(id).expect("file entries");
    assert!(entries[0].selected && !entries[1].selected);

    adapter.remove(id, false).await.expect("remove");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Builds a valid 2-file, 2-piece synthetic `.torrent` where each file is exactly one 16 KiB piece.
fn synthetic_two_piece_torrent_bytes() -> Vec<u8> {
    // SHA-1(b'a' * 16384)
    let sha1_ep1: [u8; 20] = [
        0x12, 0xff, 0x34, 0x7b, 0x4f, 0x27, 0xd6, 0x9e, 0x1f, 0x32, 0x8e, 0x6f, 0x4b, 0x55, 0x73,
        0xe3, 0x66, 0x6e, 0x12, 0x2f,
    ];
    // SHA-1(b'b' * 16384)
    let sha1_ep2: [u8; 20] = [
        0x76, 0x02, 0x42, 0x43, 0x18, 0x7a, 0x14, 0xd9, 0xcf, 0xa7, 0xed, 0x6f, 0x21, 0x2c, 0x81,
        0x51, 0xb7, 0x2f, 0x7b, 0x92,
    ];
    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bencode_str(b"files"));
    info.push(b'l');
    for name in ["episode1.mkv", "episode2.mkv"] {
        info.push(b'd');
        info.extend_from_slice(&bencode_str(b"length"));
        info.extend_from_slice(b"i16384e");
        info.extend_from_slice(&bencode_str(b"path"));
        info.push(b'l');
        info.extend_from_slice(&bencode_str(name.as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend_from_slice(&bencode_str(b"name"));
    info.extend_from_slice(&bencode_str(b"ShowSeason1"));
    info.extend_from_slice(&bencode_str(b"piece length"));
    info.extend_from_slice(b"i16384e");
    info.extend_from_slice(&bencode_str(b"pieces"));
    info.extend_from_slice(b"40:");
    info.extend_from_slice(&sha1_ep1);
    info.extend_from_slice(&sha1_ep2);
    info.push(b'e');

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bencode_str(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

#[tokio::test]
async fn unskipping_file_after_partial_completion_clears_finished_and_increases_total() {
    let dir = temp_torrent_dir("unskip-after-complete");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("season.torrent");
    std::fs::write(&torrent_path, synthetic_two_piece_torrent_bytes()).expect("write torrent");

    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");
    // Pre-write episode1.mkv (16 KiB of 'a') so selecting only index 0 completes immediately.
    std::fs::write(out_dir.join("episode1.mkv"), vec![b'a'; 16384]).expect("write episode1");

    let adapter = TorrentAdapter::new(out_dir.clone(), true)
        .await
        .expect("create session");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add torrent");

    let mut initial_total = 0u64;
    let mut completed = false;
    for _ in 0..60 {
        if let Some(snap) = adapter.stats_snapshot(id)
            && snap.finished
            && !snap.is_checking
        {
            initial_total = snap.bytes_total;
            completed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(completed, "first selected file should finish");

    adapter.pause(id).await.expect("pause after completion");
    adapter
        .update_selected_files(id, &[0, 1])
        .await
        .expect("unskip second file");
    adapter.resume(id).await.expect("resume after unskip");

    let mut reopened = false;
    for _ in 0..40 {
        if let Some(snap) = adapter.stats_snapshot(id)
            && !snap.finished
            && snap.bytes_total > initial_total
        {
            reopened = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        reopened,
        "unskipping episode2.mkv should clear finished and raise bytes_total above {initial_total}"
    );

    adapter.remove(id, false).await.expect("remove");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn default_policy_disables_upload_and_proxy_disables_listener() {
    use rustorrent::domain::network::{ConnectionConfig, NetworkPolicy};

    let dir = temp_torrent_dir("no-upload-default");
    let out_dir = dir.join("out");
    let adapter = TorrentAdapter::with_policies(
        out_dir.clone(),
        true,
        &NetworkPolicy::default(),
        &ConnectionConfig::default(),
    )
    .await
    .expect("default session");
    assert!(adapter.is_upload_disabled());
    assert!(adapter.listen_port().is_none());

    let seeding_cfg = ConnectionConfig {
        allow_upload_and_seeding: true,
        ..ConnectionConfig::default()
    };
    let proxied = NetworkPolicy {
        proxy_url: Some(String::from("socks5://127.0.0.1:1080")),
        ..NetworkPolicy::default()
    };
    let adapter_seed = TorrentAdapter::with_policies(out_dir, true, &proxied, &seeding_cfg)
        .await
        .expect("proxied seeding session");
    assert!(!adapter_seed.is_upload_disabled());
    assert!(adapter_seed.listen_port().is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn with_policies_fails_explicitly_when_requested_listen_port_is_occupied() {
    use rustorrent::domain::network::{ConnectionConfig, NetworkPolicy};

    let listener = std::net::TcpListener::bind("0.0.0.0:0").expect("bind occupied port");
    let occupied_port = listener.local_addr().expect("local addr").port();

    let dir = std::env::temp_dir().join(format!("biotorrent-occupied-port-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let out_dir = dir.join("out");
    let cfg = ConnectionConfig {
        listen_port: occupied_port,
        enable_utp: true,
        enable_upnp: false,
        ..ConnectionConfig::default()
    };
    let err = match TorrentAdapter::with_policies(out_dir, false, &NetworkPolicy::default(), &cfg)
        .await
    {
        Ok(_) => panic!("occupied listen_port must fail instead of silently downgrading"),
        Err(err) => err,
    };
    assert!(
        err.contains(&occupied_port.to_string()),
        "expected occupied port {occupied_port} in error: {err}"
    );
    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn skipped_zero_file_is_not_verified_as_present_during_initial_check() {
    let dir = temp_torrent_dir("skipped-zero-check");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let torrent_path = dir.join("show_zero.torrent");

    // Two files (both 16 KiB) where piece 0 spans file 0 and piece 1 spans file 1 (all zeroes).
    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bencode_str(b"files"));
    info.push(b'l');
    for name in ["ep1.mkv", "ep2.mkv"] {
        info.push(b'd');
        info.extend_from_slice(&bencode_str(b"length"));
        info.extend_from_slice(format!("i{SYNTHETIC_PIECE_LENGTH}e").as_bytes());
        info.extend_from_slice(&bencode_str(b"path"));
        info.push(b'l');
        info.extend_from_slice(&bencode_str(name.as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend_from_slice(&bencode_str(b"name"));
    info.extend_from_slice(&bencode_str(b"ShowZero"));
    info.extend_from_slice(&bencode_str(b"piece length"));
    info.extend_from_slice(format!("i{SYNTHETIC_PIECE_LENGTH}e").as_bytes());
    info.extend_from_slice(&bencode_str(b"pieces"));
    let mut hashes = Vec::with_capacity(40);
    hashes.extend_from_slice(&SHA1_OF_ZERO_PIECE);
    hashes.extend_from_slice(&SHA1_OF_ZERO_PIECE);
    info.extend_from_slice(&bencode_str(&hashes));
    info.push(b'e');

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bencode_str(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    std::fs::write(&torrent_path, &root).expect("write torrent");

    let out_dir = dir.join("out");
    std::fs::create_dir_all(&out_dir).expect("mkdir out");
    std::fs::write(
        out_dir.join("ep1.mkv"),
        vec![0u8; SYNTHETIC_PIECE_LENGTH as usize],
    )
    .expect("write ep1");

    let adapter = TorrentAdapter::new(out_dir.clone(), true)
        .await
        .expect("create session");
    let id = DownloadId::new(1);
    adapter
        .add_torrent_file(id, &torrent_path, Some(vec![0]))
        .await
        .expect("add selective torrent");

    let mut checked = None;
    for _ in 0..80 {
        if let Some(snap) = adapter.stats_snapshot(id)
            && !snap.is_checking
        {
            checked = Some(snap);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let snap = checked.expect("initial check should complete");
    assert!(snap.finished, "selected ep1.mkv exists and is verified");
    assert!(!out_dir.join("ep2.mkv").exists());
    assert_eq!(
        snap.file_progress.first().copied(),
        Some(SYNTHETIC_PIECE_LENGTH)
    );
    assert_eq!(snap.file_progress.get(1).copied(), Some(0));

    adapter.remove(id, false).await.expect("remove");
    let _ = std::fs::remove_dir_all(&dir);
}
