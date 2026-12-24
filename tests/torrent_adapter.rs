//! Deterministic local BitTorrent adapter tests using a synthetic bencode `.torrent`.
//!
//! Zero public trackers, zero copyrighted payloads, and DHT disabled.

use std::path::PathBuf;

use rustorrent::adapters::torrent::{TorrentAdapter, inspect_torrent_bytes};
use rustorrent::domain::DownloadId;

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

fn temp_torrent_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    std::env::temp_dir().join(format!("rustorrent_torrent_{label}_{nanos}"))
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

    let dir = std::env::temp_dir().join(format!(
        "biotorrent-occupied-port-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let out_dir = dir.join("out");
    let cfg = ConnectionConfig {
        listen_port: occupied_port,
        enable_utp: true,
        enable_upnp: false,
        ..ConnectionConfig::default()
    };
    let err = match TorrentAdapter::with_policies(
        out_dir,
        false,
        &NetworkPolicy::default(),
        &cfg,
    )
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
