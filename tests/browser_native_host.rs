//! Integration tests for the browser Native Messaging adapter and SQLite persistence.

use std::io::{Cursor, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustorrent::adapters::browser::{
    MAX_FRAME_BYTES, NativeRequest, NativeResponse, handle_request, is_browser_host_launch,
    read_frame, render_chromium_host_manifest, render_firefox_host_manifest, write_frame,
};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, DownloadStore};
use rustorrent::domain::DownloadKind;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);
const ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop/";
const BINARY: &str = env!("CARGO_BIN_EXE_biotorrent");

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, std::io::Error> {
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "rustorrent-browser-{}-{nanos}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn encode_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(payload);
    out
}

fn generate_manifest(dir: &TempDir, flag: &str, id: &str) -> serde_json::Value {
    let output = Command::new(BINARY)
        .args([flag, id])
        .env("XDG_DATA_HOME", dir.path())
        .env("LOCALAPPDATA", dir.path())
        .output()
        .expect("generate host manifest");
    assert!(output.status.success());
    let manifest: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("manifest JSON");
    assert_eq!(manifest["name"], "com.rustorrent.host");
    assert_eq!(manifest["type"], "stdio");
    std::fs::write(dir.path().join("com.rustorrent.host.json"), output.stdout)
        .expect("save manifest");
    manifest
}

fn assert_host_launch(executable: &str, args: &[&str]) {
    let dir = TempDir::new().expect("tempdir");
    let mut child = Command::new(executable)
        .args(args)
        .current_dir(dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .env("LOCALAPPDATA", dir.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start native host");
    let request = br#"{"version":1,"action":"add","url":"https://example.com/fixture.iso"}"#;
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(&encode_frame(request))
        .expect("send frame");

    // A regression could open the desktop window and wait indefinitely for user input.
    let start = Instant::now();
    while child.try_wait().expect("check host exit").is_none() {
        if start.elapsed() > Duration::from_secs(15) {
            child.kill().expect("stop unresponsive process");
            child.wait().expect("reap child");
            panic!("host did not exit on EOF for {args:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().expect("collect host output");
    assert!(output.status.success(), "{args:?} exited {}", output.status);
    let (prefix, payload) = output.stdout.split_at(4);
    assert_eq!(prefix, (payload.len() as u32).to_le_bytes());
    let response: NativeResponse = serde_json::from_slice(payload).expect("one response frame");
    assert!(response.ok);
    assert_eq!(response.id, Some(1));
    let db =
        SqliteStore::open(&dir.path().join("rustorrent/rustorrent.db")).expect("reopen sqlite");
    assert_eq!(db.list().len(), 1);
    assert_eq!(db.list()[0].name(), "fixture.iso");
}

#[test]
fn firefox_launch_reads_frames_without_a_cli_flag() {
    let dir = TempDir::new().expect("tempdir");
    let manifest = generate_manifest(&dir, "--print-firefox-manifest", "rustorrent@example.org");
    assert_eq!(manifest["allowed_extensions"][0], "rustorrent@example.org");
    let path = dir.path().join("com.rustorrent.host.json");
    assert_host_launch(
        manifest["path"].as_str().expect("executable path"),
        &[
            path.to_str().expect("manifest path"),
            "rustorrent@example.org",
        ],
    );
}

#[test]
fn chromium_launch_reads_frames_without_a_cli_flag() {
    let dir = TempDir::new().expect("tempdir");
    let manifest = generate_manifest(&dir, "--print-chromium-manifest", ORIGIN);
    assert_eq!(manifest["allowed_origins"][0], ORIGIN);
    let executable = manifest["path"].as_str().expect("executable path");
    assert_host_launch(executable, &[ORIGIN]);
    assert_host_launch(executable, &[ORIGIN, "--parent-window=0"]);
}

#[test]
fn explicit_native_host_launch_still_reads_frames() {
    assert_host_launch(BINARY, &["--native-host"]);
}

#[test]
fn ordinary_desktop_and_cli_arguments_do_not_select_browser_stdio() {
    assert!(!is_browser_host_launch(&[]));
    for arg in [
        "--summary",
        "https://example.com",
        "magnet:?xt=urn:btih:123",
        "file.torrent",
    ] {
        assert!(!is_browser_host_launch(&[arg.into()]));
    }
    assert!(!is_browser_host_launch(&[
        "--print-chromium-manifest".into(),
        ORIGIN.into()
    ]));
    assert!(!is_browser_host_launch(&[
        "--print-firefox-manifest".into(),
        "rustorrent@example.org".into()
    ]));
}

#[test]
fn chromium_requires_an_exact_origin_and_optional_decimal_parent_window() {
    for origin in [
        "chrome-extension://abcdefghijklmnop/",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnoq/",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop",
        "chrome-extension://abcdefghijklmnopabcdefghijklmnop/extra/",
    ] {
        assert!(!is_browser_host_launch(&[origin.into()]));
        assert!(render_chromium_host_manifest("biotorrent", origin).is_err());
    }
    assert!(is_browser_host_launch(&[
        ORIGIN.into(),
        "--parent-window=12345".into()
    ]));
    for extra in ["--parent-window=", "--parent-window=0xA", "other.torrent"] {
        assert!(!is_browser_host_launch(&[ORIGIN.into(), extra.into()]));
    }
    assert!(!is_browser_host_launch(&[
        ORIGIN.into(),
        "--parent-window=0".into(),
        "extra".into()
    ]));
}

#[test]
fn firefox_requires_an_absolute_host_manifest_and_valid_add_on_id() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir
        .path()
        .join("com.rustorrent.host.json")
        .display()
        .to_string();
    for id in ["@extension", "{12345678-1234-ABCD-1234-123456789abc}"] {
        assert!(is_browser_host_launch(&[path.clone(), id.into()]));
        assert!(render_firefox_host_manifest("biotorrent", id).is_ok());
    }
    for id in [
        "",
        "guest@",
        "a@@b",
        "*.torrent",
        "{12345678-1234-ABCD-1234-123456789abz}",
    ] {
        assert!(!is_browser_host_launch(&[path.clone(), id.into()]));
        assert!(render_firefox_host_manifest("biotorrent", id).is_err());
    }
    assert!(!is_browser_host_launch(&[path]));
    assert!(!is_browser_host_launch(&[
        "com.rustorrent.host.json".into(),
        "rustorrent@example.org".into()
    ]));
    assert!(!is_browser_host_launch(&[
        dir.path().join("other.json").display().to_string(),
        "rustorrent@example.org".into()
    ]));
}

#[test]
fn native_host_frames_persist_http_and_magnet_into_sqlite() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("rustorrent.db");

    {
        let store = SqliteStore::open(&db_path).expect("open sqlite");
        let mut service = AppService::new(store);

        let http_req = NativeRequest {
            version: 1,
            action: "add".to_string(),
            url: "https://example.com/releases/linux.iso".to_string(),
            filename: Some("linux.iso".to_string()),
        };
        let magnet_req = NativeRequest {
            version: 1,
            action: "add".to_string(),
            url: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=sample-bundle"
                .to_string(),
            filename: None,
        };

        let mut wire_in = Vec::new();
        wire_in.extend_from_slice(&encode_frame(
            &serde_json::to_vec(&http_req).expect("serialize http req"),
        ));
        wire_in.extend_from_slice(&encode_frame(
            &serde_json::to_vec(&magnet_req).expect("serialize magnet req"),
        ));

        let mut reader = Cursor::new(wire_in);
        let mut wire_out = Vec::new();
        while let Some(req) = read_frame(&mut reader).expect("read frame") {
            let resp = handle_request(&mut service, req);
            write_frame(&mut wire_out, &resp).expect("write frame");
        }

        // Decode two response frames from stdout buffer.
        let mut resp_cursor = Cursor::new(wire_out);
        for expected_id in [1u64, 2u64] {
            let mut len_buf = [0u8; 4];
            std::io::Read::read_exact(&mut resp_cursor, &mut len_buf).expect("resp len");
            let len = u32::from_le_bytes(len_buf) as usize;
            let mut body = vec![0u8; len];
            std::io::Read::read_exact(&mut resp_cursor, &mut body).expect("resp body");
            let resp: NativeResponse = serde_json::from_slice(&body).expect("parse response");
            assert!(resp.ok);
            assert_eq!(resp.id, Some(expected_id));
        }
    }

    // Reopen SQLite and verify both downloads survived across process restart.
    let reopened = SqliteStore::open(&db_path).expect("reopen sqlite");
    let saved = reopened.list();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].kind(), DownloadKind::Http);
    assert_eq!(saved[0].name(), "linux.iso");
    assert_eq!(saved[1].kind(), DownloadKind::Torrent);
    assert_eq!(saved[1].name(), "sample-bundle");
}

#[test]
fn native_host_rejects_oversized_frame_and_unsafe_schemes() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("rustorrent.db");
    let store = SqliteStore::open(&db_path).expect("open sqlite");
    let mut service = AppService::new(store);

    // Oversized length prefix (> MAX_FRAME_BYTES) must fail before allocating.
    let oversized_len = ((MAX_FRAME_BYTES as u32) + 1).to_le_bytes();
    let mut cursor = Cursor::new(oversized_len);
    assert!(read_frame(&mut cursor).is_err());

    // Unsafe URL schemes, wrong protocol versions, and unknown actions must fail cleanly.
    for bad in [
        NativeRequest {
            version: 2,
            action: "add".to_string(),
            url: "https://example.com/a.zip".to_string(),
            filename: None,
        },
        NativeRequest {
            version: 1,
            action: "delete_all".to_string(),
            url: "https://example.com/a.zip".to_string(),
            filename: None,
        },
        NativeRequest {
            version: 1,
            action: "add".to_string(),
            url: "file:///etc/shadow".to_string(),
            filename: None,
        },
    ] {
        let resp = handle_request(&mut service, bad);
        assert!(!resp.ok);
        assert_eq!(resp.id, None);
    }

    assert!(service.list_downloads().is_empty());
}

#[test]
fn browser_manifests_allowlist_exact_extension_ids_only() {
    assert!(render_firefox_host_manifest("/usr/bin/rustorrent", "*").is_err());
    assert!(render_firefox_host_manifest("", "rustorrent@example.org").is_err());
    assert!(render_chromium_host_manifest("/usr/bin/rustorrent", "chrome-extension://*/").is_err());
    assert!(render_chromium_host_manifest("/usr/bin/rustorrent", "https://evil.example/").is_err());

    let ff = render_firefox_host_manifest("/usr/local/bin/rustorrent", "rustorrent@example.org")
        .expect("firefox manifest");
    let ff_json: serde_json::Value = serde_json::from_str(&ff).expect("valid firefox json");
    assert_eq!(ff_json["name"], "com.rustorrent.host");
    assert_eq!(ff_json["type"], "stdio");
    assert_eq!(
        ff_json["allowed_extensions"][0],
        serde_json::json!("rustorrent@example.org")
    );

    let cr = render_chromium_host_manifest("/usr/local/bin/rustorrent", ORIGIN)
        .expect("chromium manifest");
    let cr_json: serde_json::Value = serde_json::from_str(&cr).expect("valid chromium json");
    assert_eq!(cr_json["name"], "com.rustorrent.host");
    assert_eq!(cr_json["type"], "stdio");
    assert_eq!(cr_json["allowed_origins"][0], serde_json::json!(ORIGIN));
}
