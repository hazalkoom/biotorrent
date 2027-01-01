//! A live torrent survives native messaging and resumes verified payload in a new process.

use std::fs;
use std::mem::ManuallyDrop;
use std::path::Path;
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::thread;
use std::time::Instant;

use rustorrent::adapters::handoff::DesktopOwner;
use rustorrent::adapters::os::AppPaths;
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, DownloadStore, UiPreferences};
use rustorrent::domain::DownloadStatus;
use rustorrent::domain::network::{ConnectionConfig, NetworkPolicy};
use rustorrent::ui::gui::{DesktopApp, DesktopSnapshot};

use super::{
    IsolatedProfile, POLL_INTERVAL, PROCESS_TIMEOUT, assert_success, native_request_frame,
    single_native_response,
};

const HELPER_INPUT: &str = "desktop-torrent-resume-helper.json";
const PIECE_LENGTH: u64 = 16 * 1024;
const SELECTED_LENGTH: u64 = 2 * PIECE_LENGTH;
const LOOPBACK_PROXY: &str = "socks5://127.0.0.1:9";
const ZERO_PIECE_SHA1: [u8; 20] = [
    0x89, 0x72, 0x56, 0xb6, 0x70, 0x9e, 0x1a, 0x4d, 0xa9, 0xda, 0xba, 0x92, 0xb6, 0xbd, 0xe3, 0x9c,
    0xcf, 0xcc, 0xd8, 0xc1,
];

fn synthetic_torrent() -> Vec<u8> {
    // File boundaries coincide with pieces, keeping the selected file independent of skipped data.
    let mut bytes = format!(
        "d4:infod5:filesld6:lengthi{PIECE_LENGTH}e4:pathl11:skipped.bineed6:lengthi{SELECTED_LENGTH}e4:pathl12:selected.bineee4:name11:resume-pack12:piece lengthi{PIECE_LENGTH}e6:pieces60:"
    )
    .into_bytes();
    for _ in 0..3 {
        bytes.extend_from_slice(&ZERO_PIECE_SHA1);
    }
    bytes.extend_from_slice(b"ee");
    bytes
}

fn partial_payload() -> Vec<u8> {
    let mut bytes = vec![0; SELECTED_LENGTH as usize];
    bytes[PIECE_LENGTH as usize..].fill(1);
    bytes
}

fn run_helper(profile: &IsolatedProfile, phase: &str, expected_verified: u64) {
    fs::write(
        profile.root.join(HELPER_INPUT),
        serde_json::to_vec(&serde_json::json!({
            "phase": phase,
            "expected_verified": expected_verified,
        }))
        .expect("helper input JSON"),
    )
    .expect("write private helper input");
    let executable = std::env::current_exe().expect("CLI smoke executable");
    let child = profile.spawn_executable(
        executable.as_os_str(),
        &[
            "--ignored",
            "--exact",
            "torrent_resume::desktop_torrent_resume_process_helper",
            "--nocapture",
            "--test-threads=1",
        ],
    );
    assert_success(&child.finish());
}

fn exercise_payload_restart(payload_change: &str) {
    let profile = IsolatedProfile::new();
    let external = profile.root.join("external resume.torrent");
    let payload = profile.root.join("downloads/selected.bin");
    fs::create_dir(payload.parent().expect("payload directory")).expect("create payload directory");
    fs::write(&external, synthetic_torrent()).expect("write synthetic metainfo");
    fs::write(&payload, partial_payload()).expect("write partial synthetic payload");
    run_helper(&profile, "import", PIECE_LENGTH);

    let persisted = SqliteStore::open_auxiliary(&profile.db_path()).expect("inspect desktop state");
    let rows = persisted.list();
    assert_eq!(rows.len(), 2);
    let id = rows[0].id();
    let browser_id = rows[1].id();
    let managed = fs::canonicalize(rows[0].source_url().expect("managed metainfo source"))
        .expect("resolve managed metainfo");
    assert!(managed.starts_with(
        fs::canonicalize(profile.profile.join("rustorrent")).expect("application data directory")
    ));
    assert_ne!(
        managed,
        fs::canonicalize(&external).expect("external source")
    );
    assert_eq!(
        fs::read(&managed).expect("managed metainfo"),
        synthetic_torrent()
    );
    assert_eq!(rows[0].status(), DownloadStatus::Paused);
    assert_eq!(rows[0].bytes_done(), PIECE_LENGTH);
    assert_eq!(rows[1].status(), DownloadStatus::Paused);
    assert_eq!(
        persisted
            .load_torrent_selection(id)
            .expect("saved selection"),
        Some(vec![1])
    );
    assert_eq!(
        persisted.event_count("recovered").expect("recovery count"),
        0
    );
    let checkpoint = profile
        .profile
        .join("rustorrent/torrent-resume")
        .join(format!("{}.json", id.as_u64()));
    assert!(
        fs::metadata(&checkpoint)
            .expect("clean resume checkpoint")
            .len()
            > 0
    );
    drop(persisted);

    fs::remove_file(&external).expect("delete original metainfo between desktop processes");
    let expected_verified = match payload_change {
        "unchanged" => PIECE_LENGTH,
        "modified" => {
            fs::write(&payload, vec![1; SELECTED_LENGTH as usize]).expect("modify verified piece");
            0
        }
        "truncated" => {
            fs::OpenOptions::new()
                .write(true)
                .open(&payload)
                .expect("open partial payload")
                .set_len(1)
                .expect("truncate verified piece");
            0
        }
        _ => panic!("unexpected payload mutation"),
    };
    run_helper(&profile, "restart", expected_verified);

    assert!(!external.exists());
    assert!(!profile.root.join("downloads/skipped.bin").exists());
    assert_eq!(
        fs::read(&managed).expect("retained metainfo"),
        synthetic_torrent()
    );
    let restarted = SqliteStore::open_auxiliary(&profile.db_path()).expect("inspect resumed state");
    let rows = restarted.list();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id(), id);
    assert_eq!(rows[1].id(), browser_id);
    assert_eq!(rows[0].status(), DownloadStatus::Paused);
    assert_eq!(rows[0].bytes_done(), expected_verified);
    assert_eq!(rows[1].status(), DownloadStatus::Paused);
    assert_eq!(
        restarted
            .load_torrent_selection(id)
            .expect("restored selection"),
        Some(vec![1])
    );
    assert_eq!(
        restarted.event_count("recovered").expect("recovery count"),
        0
    );
    assert!(
        fs::metadata(checkpoint)
            .expect("refreshed clean checkpoint")
            .len()
            > 0
    );
    if payload_change == "unchanged" {
        assert_eq!(
            fs::read(payload).expect("resumed payload"),
            partial_payload()
        );
    }
}

#[test]
fn partial_torrent_resumes_after_native_host_handoff_and_source_deletion() {
    exercise_payload_restart("unchanged");
}

#[test]
fn modified_torrent_payload_is_reverified_after_process_restart() {
    exercise_payload_restart("modified");
}

#[test]
fn truncated_torrent_payload_is_reverified_after_process_restart() {
    exercise_payload_restart("truncated");
}

fn tick_until(
    app: &mut DesktopApp<SqliteStore>,
    phase: &str,
    ready: impl Fn(&DesktopApp<SqliteStore>, &DesktopSnapshot) -> bool,
) -> DesktopSnapshot {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        app.tick_background();
        let snapshot = app.snapshot();
        assert!(
            snapshot.last_error.is_none(),
            "{phase}: {:?}",
            snapshot.last_error
        );
        if ready(app, &snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "{phase} timed out: {snapshot:?}");
        thread::sleep(POLL_INTERVAL);
    }
}

fn assert_selection(snapshot: &DesktopSnapshot) {
    let torrent = &snapshot.downloads[0];
    assert_eq!(torrent.name, "resume-pack");
    assert_eq!(torrent.kind, "Torrent");
    assert_eq!(torrent.bytes_total, Some(SELECTED_LENGTH));
    assert_eq!(torrent.files.len(), 2);
    assert_eq!(torrent.files[0].relative_path, "skipped.bin");
    assert!(!torrent.files[0].selected);
    assert_eq!(torrent.files[0].done_bytes, 0);
    assert_eq!(torrent.files[1].relative_path, "selected.bin");
    assert!(torrent.files[1].selected);
    assert_eq!(snapshot.month_downloaded_bytes, 0);
    assert_eq!(snapshot.connection_config.listen_port, 0);
    assert_eq!(snapshot.connection_config.active_listen_port, None);
    assert_eq!(
        snapshot.network_policy.proxy_url_redacted.as_deref(),
        Some(LOOPBACK_PROXY)
    );
    assert!(snapshot.network_policy.disable_dht_on_proxy);
}

fn pause_and_shutdown(app: &mut DesktopApp<SqliteStore>, expected_verified: u64) {
    app.pause_all_active();
    let snapshot = tick_until(app, "pause torrent", |app, snapshot| {
        !app.has_active_transfers()
            && snapshot.downloads[0].status == "Paused"
            && snapshot.downloads[0].bytes_done == expected_verified
    });
    assert_selection(&snapshot);
    assert_eq!(snapshot.downloads[1].status, "Paused");
    app.shutdown();
    assert!(!app.has_active_transfers());
    assert!(app.snapshot().last_error.is_none());
}

// Environment isolation requires a fresh process for each desktop controller.
#[test]
#[ignore = "subprocess entry point for torrent payload resume tests"]
fn desktop_torrent_resume_process_helper() {
    let root = std::env::current_dir().expect("helper directory");
    let input = root.join(HELPER_INPUT);
    if !input.exists() {
        return;
    }
    let input: serde_json::Value =
        serde_json::from_slice(&fs::read(input).expect("read helper input"))
            .expect("helper input JSON");
    let restarting = match input["phase"].as_str().expect("helper phase") {
        "import" => false,
        "restart" => true,
        _ => panic!("unexpected helper phase"),
    };
    let expected_verified = input["expected_verified"]
        .as_u64()
        .expect("verified byte count");
    // The parent retains both the profile and payload until every helper has exited.
    let profile = ManuallyDrop::new(IsolatedProfile {
        profile: root.join("profile"),
        root,
    });
    let paths = AppPaths::resolve();
    let owner = DesktopOwner::try_acquire(&paths.data_dir)
        .expect("acquire desktop ownership")
        .expect("previous desktop released ownership");
    assert_eq!(
        fs::canonicalize(&paths.data_dir).expect("application data directory"),
        fs::canonicalize(profile.profile.join("rustorrent")).expect("fixture data directory")
    );
    let (requests_tx, requests) = sync_channel(1);
    let listener = owner
        .listen(move |request| {
            requests_tx
                .try_send(request)
                .expect("bounded desktop handoff queue");
        })
        .expect("listen for native host");
    let store = SqliteStore::open(&paths.db_path).expect("open desktop database");
    let mut service = AppService::new(store);
    if !restarting {
        assert!(service.set_max_concurrent(1));
        service
            .set_network_policy(NetworkPolicy {
                proxy_url: Some(LOOPBACK_PROXY.to_owned()),
                disable_dht_on_proxy: true,
                ..NetworkPolicy::default()
            })
            .expect("save offline torrent network policy");
        service
            .set_connection_config(ConnectionConfig {
                listen_port: 0,
                ..ConnectionConfig::default()
            })
            .expect("disable torrent listener");
        assert!(
            service.set_ui_preferences(UiPreferences {
                auto_fetch_artwork: false,
                save_dir: Some(
                    profile
                        .root
                        .join("downloads")
                        .to_string_lossy()
                        .into_owned()
                ),
                ..UiPreferences::default()
            })
        );
    }
    let mut app = DesktopApp::new(service);
    let id = if restarting {
        assert!(!profile.root.join("external resume.torrent").exists());
        let snapshot = app.snapshot();
        assert!(snapshot.last_error.is_none(), "{:?}", snapshot.last_error);
        assert_eq!(snapshot.downloads.len(), 2);
        assert_selection(&snapshot);
        assert_eq!(snapshot.downloads[0].status, "Paused");
        assert_eq!(snapshot.downloads[0].bytes_done, PIECE_LENGTH);
        assert_eq!(snapshot.downloads[0].files[1].done_bytes, 0);
        assert_eq!(snapshot.downloads[1].name, "browser.bin");
        assert_eq!(snapshot.downloads[1].status, "Paused");
        assert!(
            !app.has_active_transfers(),
            "opening a desktop must stay idle"
        );
        let id = snapshot.downloads[0].id;
        app.handle_ipc_json(&serde_json::json!({ "cmd": "start", "id": id }).to_string());
        id
    } else {
        let source = profile.root.join("external resume.torrent");
        app.submit_download(source.to_str().expect("UTF-8 fixture path"), "torrent");
        let preview = tick_until(&mut app, "local torrent preview", |_, snapshot| {
            snapshot.pending_torrent.is_some()
        });
        assert!(preview.downloads.is_empty());
        assert_eq!(preview.pending_torrent.expect("preview").files.len(), 2);
        app.confirm_pending_torrent(&[1]);
        let imported = tick_until(&mut app, "confirm torrent import", |_, snapshot| {
            snapshot.pending_torrent.is_none() && snapshot.downloads.len() == 1
        });
        imported.downloads[0].id
    };

    let snapshot = tick_until(&mut app, "verify selected payload", |app, snapshot| {
        let torrent = &snapshot.downloads[0];
        app.has_active_transfers()
            && torrent.status == "Downloading"
            && torrent.bytes_done == expected_verified
            && torrent.files[1].done_bytes == expected_verified
    });
    assert_selection(&snapshot);
    assert_eq!(snapshot.downloads[0].id, id);
    assert!(!Path::new(&snapshot.save_dir).join("skipped.bin").exists());
    if restarting {
        let checkpoint = paths
            .data_dir
            .join("torrent-resume")
            .join(format!("{id}.json"));
        assert_eq!(
            fs::metadata(checkpoint).expect("consumed checkpoint").len(),
            0
        );
    } else {
        let mut host = profile.spawn(&["--native-host"]);
        host.write_input(&native_request_frame("browser.bin"));
        let request = loop {
            app.tick_background();
            assert!(host.poll().is_none(), "native host exited before handoff");
            match requests.recv_timeout(POLL_INTERVAL) {
                Ok(request) => break request,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => panic!("desktop listener exited"),
            }
        };
        let response = app.handle_handoff(request.command);
        assert!(response.ok, "{}", response.message);
        let browser_id = response.id.expect("browser task ID");
        request.reply.send(response).expect("reply to native host");
        assert_eq!(single_native_response(&host.finish()).id, Some(browser_id));
        let snapshot = app.snapshot();
        assert_eq!(snapshot.downloads.len(), 2);
        assert_eq!(snapshot.downloads[0].id, id);
        assert_eq!(snapshot.downloads[0].status, "Downloading");
        assert_eq!(snapshot.downloads[0].bytes_done, PIECE_LENGTH);
        assert_eq!(snapshot.downloads[1].id, browser_id);
        assert_eq!(snapshot.downloads[1].status, "Queued");
        assert!(app.has_active_transfers());
        let persisted = SqliteStore::open_auxiliary(&paths.db_path).expect("inspect live desktop");
        assert_eq!(
            persisted.event_count("recovered").expect("recovery count"),
            0
        );
        assert_eq!(persisted.list()[0].status(), DownloadStatus::Downloading);
        assert_eq!(persisted.list()[1].id().as_u64(), browser_id);
    }
    pause_and_shutdown(&mut app, expected_verified);
    drop(app);
    drop(listener);
}
