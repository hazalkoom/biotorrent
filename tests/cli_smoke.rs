//! Smoke tests for the compiled application with isolated user directories.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustorrent::adapters::browser::{MAX_FRAME_BYTES, NativeResponse};
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::DownloadRepository;
use rustorrent::domain::{Download, DownloadKind, DownloadStatus, Priority};

#[path = "cli_smoke/desktop_drop.rs"]
mod desktop_drop;
#[path = "cli_smoke/handoff.rs"]
mod handoff;

const BINARY: &str = env!("CARGO_BIN_EXE_biotorrent");
const PROCESS_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_OUTPUT_BYTES: u64 = 64 * 1024;
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct IsolatedProfile {
    root: PathBuf,
    profile: PathBuf,
}

impl IsolatedProfile {
    fn new() -> Self {
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after Unix epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "biotorrent-cli-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&root).expect("create isolated CLI directory");
        let profile = root.join("profile");
        Self { root, profile }
    }

    fn db_path(&self) -> PathBuf {
        self.profile.join("rustorrent").join("rustorrent.db")
    }

    #[cfg(target_os = "linux")]
    fn command(&self) -> Command {
        self.command_for(OsStr::new(BINARY))
    }

    fn command_for(&self, executable: &OsStr) -> Command {
        let mut command = Command::new(executable);
        command.current_dir(&self.root).stdin(Stdio::null());
        for variable in [
            "HOME",
            "USERPROFILE",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "APPDATA",
            "LOCALAPPDATA",
        ] {
            command.env(variable, &self.profile);
        }
        command
    }

    fn run(&self, arguments: &[&str], input: &[u8]) -> Output {
        let mut cli = self.spawn(arguments);
        cli.write_input(input);
        cli.finish()
    }

    fn spawn(&self, arguments: &[&str]) -> CliProcess {
        self.spawn_executable(OsStr::new(BINARY), arguments)
    }

    fn spawn_executable(&self, executable: &OsStr, arguments: &[&str]) -> CliProcess {
        let sequence = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let stdout_path = self.root.join(format!("stdout-{pid}-{sequence}"));
        let stderr_path = self.root.join(format!("stderr-{pid}-{sequence}"));
        let mut command = self.command_for(executable);
        command
            .args(arguments)
            .stdin(Stdio::piped())
            // Files avoid pipe backpressure while the parent enforces the process deadline.
            .stdout(File::create(&stdout_path).expect("create stdout capture"))
            .stderr(File::create(&stderr_path).expect("create stderr capture"));

        CliProcess {
            deadline: Instant::now() + PROCESS_TIMEOUT,
            child: command.spawn().expect("spawn CLI fixture executable"),
            stdout_path,
            stderr_path,
            consumed: 0,
        }
    }

    fn assert_no_profile_writes(&self) {
        assert!(
            !self.profile.exists(),
            "headless output mode created the isolated user profile"
        );
    }
}

impl Drop for IsolatedProfile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

struct CliProcess {
    child: Child,
    deadline: Instant,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    consumed: usize,
}

impl CliProcess {
    fn write_input(&mut self, input: &[u8]) {
        // Send one small frame at a time so a stalled child cannot block this write.
        assert!(input.len() <= 1024, "CLI fixture must stay small");
        self.child
            .stdin
            .as_mut()
            .expect("piped child stdin")
            .write_all(input)
            .expect("write synthetic CLI input");
    }

    fn poll(&mut self) -> Option<ExitStatus> {
        assert!(Instant::now() < self.deadline, "CLI timed out");
        for path in [&self.stdout_path, &self.stderr_path] {
            let size = fs::metadata(path).expect("capture metadata").len();
            assert!(size <= MAX_OUTPUT_BYTES, "CLI output limit");
        }
        self.child.try_wait().expect("poll CLI process")
    }

    fn next_native_id(&mut self) -> u64 {
        loop {
            assert!(self.poll().is_none(), "native host exited before EOF");
            let bytes = read_bounded_output(&self.stdout_path);
            if let Some(response) = decode_native_response(&bytes[self.consumed..]) {
                self.consumed = bytes.len();
                assert!(response.ok, "{}", response.message);
                return response.id.expect("native host task ID");
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }

    fn finish(mut self) -> Output {
        drop(self.child.stdin.take());
        let status = loop {
            if let Some(status) = self.poll() {
                break status;
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        Output {
            status,
            stdout: read_bounded_output(&self.stdout_path).split_off(self.consumed),
            stderr: read_bounded_output(&self.stderr_path),
        }
    }
}

impl Drop for CliProcess {
    fn drop(&mut self) {
        // Also reap the process when an assertion or an I/O operation panics.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_bounded_output(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    File::open(path)
        .expect("open CLI capture")
        .take(MAX_OUTPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .expect("read CLI capture");
    assert!(bytes.len() as u64 <= MAX_OUTPUT_BYTES, "CLI output limit");
    bytes
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "CLI failed with {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty(), "unexpected stderr: {output:?}");
}

fn assert_cli_error(output: &Output, expected_message: &str) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "errors must leave stdout empty");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.starts_with("biotorrent error: "), "{stderr}");
    assert!(stderr.contains(expected_message), "{stderr}");
    assert!(!stderr.contains("panicked at"), "{stderr}");
}

fn native_request_frame(filename: &str) -> Vec<u8> {
    let payload = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "action": "add",
        "url": format!("http://127.0.0.1:9/{filename}"),
        "filename": filename,
    }))
    .expect("serialize synthetic request");
    let length = u32::try_from(payload.len()).expect("small request length");
    let mut frame = length.to_le_bytes().to_vec();
    frame.extend_from_slice(&payload);
    frame
}

fn single_native_response(output: &Output) -> NativeResponse {
    assert_success(output);
    decode_native_response(&output.stdout).expect("complete native response")
}

// The capture can end partway through a frame while the host is still running.
fn decode_native_response(bytes: &[u8]) -> Option<NativeResponse> {
    let header = bytes
        .get(..4)?
        .try_into()
        .expect("four-byte response header");
    let length = u32::from_le_bytes(header) as usize;
    assert!((1..=MAX_FRAME_BYTES).contains(&length));
    let payload = bytes.get(4..4 + length)?;
    assert_eq!(bytes.len(), 4 + length, "exactly one frame");
    Some(serde_json::from_slice(payload).expect("valid native response JSON"))
}

fn store_with_active_transfers(profile: &IsolatedProfile) -> SqliteStore {
    let mut store = SqliteStore::open(&profile.db_path()).expect("create desktop database");
    for status in [DownloadStatus::Checking, DownloadStatus::Downloading] {
        let id = store.next_id().expect("active ID");
        store
            .save(Download::from_persisted(
                id,
                format!("active-{status:?}.bin"),
                DownloadKind::Http,
                status,
                Priority::Normal,
                None,
                1,
                Some(64),
                None,
            ))
            .expect("save active transfer");
    }
    store
}

#[test]
fn browser_host_preserves_active_transfers_until_desktop_recovery() {
    let profile = IsolatedProfile::new();
    let store = store_with_active_transfers(&profile);
    let response =
        single_native_response(&profile.run(&["--native-host"], &native_request_frame("new.bin")));
    assert!(response.ok);
    assert_eq!(store.event_count("recovered").expect("recovery count"), 0);
    drop(store);
    let reopened = SqliteStore::open(&profile.db_path()).expect("restart desktop");
    assert_eq!(
        reopened.event_count("recovered").expect("recovery count"),
        2
    );
}

#[cfg(target_os = "linux")]
#[test]
fn desktop_entry_install_matches_printed_entry_without_opening_sqlite() {
    let profile = IsolatedProfile::new();
    let printed = profile.run(&["--print-desktop-entry"], &[]);
    assert_success(&printed);
    profile.assert_no_profile_writes();

    let installed = profile.run(&["--install-desktop-entry"], &[]);
    assert_success(&installed);
    let entry = profile
        .profile
        .join("applications")
        .join("biotorrent.desktop");
    assert_eq!(fs::read(entry).expect("installed launcher"), printed.stdout);
    assert!(!profile.db_path().exists(), "installation opened SQLite");
}

#[test]
fn summary_prints_domain_queue_without_profile_writes() {
    let profile = IsolatedProfile::new();
    let output = profile.run(&["--summary"], &[]);
    assert_success(&output);
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 summary");
    assert!(stdout.starts_with("BioTorrent downloads:\n"));
    assert!(stdout.contains("fedora-workstation.iso"));
    assert!(stdout.contains("rustorrent-sample.torrent"));
    assert_eq!(stdout.lines().count(), 3);
    profile.assert_no_profile_writes();
}

#[test]
fn browser_manifest_modes_print_exact_allowlists_without_profile_writes() {
    for (flag, key, allowed) in [
        (
            "--print-firefox-manifest",
            "allowed_extensions",
            "cli-smoke@example.invalid",
        ),
        (
            "--print-chromium-manifest",
            "allowed_origins",
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/",
        ),
    ] {
        let profile = IsolatedProfile::new();
        let output = profile.run(&[flag, allowed], &[]);
        assert_success(&output);
        let manifest: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("manifest is one JSON value");
        assert_eq!(manifest["name"], "com.rustorrent.host");
        assert_eq!(manifest["description"], "Rustorrent Native Messaging host");
        assert_eq!(manifest["type"], "stdio");
        assert_eq!(manifest[key], serde_json::json!([allowed]));
        assert_eq!(manifest.as_object().expect("manifest object").len(), 5);
        let executable = manifest["path"].as_str().expect("manifest executable");
        assert_eq!(
            fs::canonicalize(executable).expect("manifest path exists"),
            fs::canonicalize(BINARY).expect("compiled executable exists")
        );
        profile.assert_no_profile_writes();
    }
}

#[test]
fn missing_required_cli_arguments_fail_cleanly() {
    for (binary_name, flag) in [
        ("rustorrent", "--download"),
        ("rustorrent", "--inspect-torrent"),
        ("biotorrent", "--print-firefox-manifest"),
        ("biotorrent", "--print-chromium-manifest"),
    ] {
        let profile = IsolatedProfile::new();
        let output = profile.run(&[flag], &[]);
        assert_cli_error(&output, &format!("usage: {binary_name} {flag}"));
        assert!(!profile.db_path().exists(), "usage failure opened SQLite");
    }
}

#[test]
fn invalid_torrent_inspection_fails_cleanly() {
    let profile = IsolatedProfile::new();
    fs::write(
        profile.root.join("invalid.torrent"),
        b"synthetic invalid bencode",
    )
    .expect("write invalid torrent fixture");
    let output = profile.run(&["--inspect-torrent", "invalid.torrent"], &[]);
    assert_cli_error(&output, "failed to parse .torrent metadata");
    assert!(
        !profile.db_path().exists(),
        "inspection failure opened SQLite"
    );
}

#[test]
fn native_host_accepts_empty_eof_without_protocol_output() {
    let profile = IsolatedProfile::new();
    let output = profile.run(&["--native-host"], &[]);
    assert_success(&output);
    assert!(output.stdout.is_empty());
    assert!(!profile.db_path().exists(), "empty input opened SQLite");
}

#[test]
fn native_host_frames_one_response_and_preserves_queue_across_invocations() {
    let profile = IsolatedProfile::new();
    for (expected_id, filename) in [(1_u64, "first.bin"), (2, "second.bin")] {
        let output = profile.run(&["--native-host"], &native_request_frame(filename));
        let response = single_native_response(&output);
        assert!(response.ok, "{}", response.message);
        assert_eq!(response.id, Some(expected_id));
        assert_eq!(response.message, "queued http download");

        let reopened = SqliteStore::open(&profile.db_path()).expect("reopen persisted queue");
        let downloads = reopened.list();
        assert_eq!(downloads.len(), expected_id as usize);
        for (download, expected_name) in downloads.iter().zip(["first.bin", "second.bin"]) {
            assert_eq!(download.name(), expected_name);
            assert_eq!(download.kind(), DownloadKind::Http);
            assert_eq!(download.status(), DownloadStatus::Queued);
            assert_eq!(download.bytes_done(), 0);
            assert_eq!(
                download.source_url(),
                Some(format!("http://127.0.0.1:9/{expected_name}").as_str())
            );
        }
    }
}

#[test]
fn malformed_native_frames_fail_without_protocol_output_or_queued_tasks() {
    let oversized = u32::try_from(MAX_FRAME_BYTES + 1)
        .expect("frame limit fits u32")
        .to_le_bytes()
        .to_vec();
    let mut truncated_payload = 8_u32.to_le_bytes().to_vec();
    truncated_payload.extend_from_slice(b"{}");
    for (frame, expected_message) in [
        (oversized, "native messaging frame exceeds"),
        (vec![1, 0], "truncated native messaging frame header"),
        (truncated_payload, "failed to read native messaging payload"),
    ] {
        let profile = IsolatedProfile::new();
        let output = profile.run(&["--native-host"], &frame);
        assert_cli_error(&output, expected_message);
        assert!(!profile.db_path().exists(), "malformed frame opened SQLite");
    }
}

#[path = "cli_smoke/lifecycle.rs"]
mod lifecycle;
