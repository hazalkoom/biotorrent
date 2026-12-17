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
    adapter.remove(id, false).await.expect("remove");

    assert!(adapter.stats_snapshot(id).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
