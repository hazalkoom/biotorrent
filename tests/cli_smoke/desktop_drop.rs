//! Dropped metadata survives native-host coexistence and a desktop process restart.

use std::fs;
use std::mem::ManuallyDrop;
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::thread;
use std::time::Instant;

use rustorrent::adapters::handoff::DesktopOwner;
use rustorrent::adapters::os::AppPaths;
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, DownloadStore, UiPreferences};
use rustorrent::domain::Download;
use rustorrent::ui::gui::DesktopApp;

use super::{
    IsolatedProfile, POLL_INTERVAL, PROCESS_TIMEOUT, assert_success, native_request_frame,
    single_native_response, store_with_active_transfers,
};

const HELPER_INPUT: &str = "desktop-drop-helper.json";

fn synthetic_torrent() -> &'static [u8] {
    b"d4:infod5:filesld6:lengthi8e4:pathl7:one.bineed6:lengthi8e4:pathl7:two.bineee4:name4:pack12:piece lengthi16384e6:pieces20:01234567890123456789ee"
}

fn run_helper(profile: &IsolatedProfile, phase: &str, drop_kind: &str) {
    fs::write(
        profile.root.join(HELPER_INPUT),
        serde_json::to_vec(&serde_json::json!({ "phase": phase, "drop_kind": drop_kind }))
            .expect("helper input"),
    )
    .expect("write private helper input");
    let executable = std::env::current_exe().expect("CLI smoke executable");
    let child = profile.spawn_executable(
        executable.as_os_str(),
        &[
            "--ignored",
            "--exact",
            "desktop_drop::desktop_drop_process_helper",
            "--nocapture",
            "--test-threads=1",
        ],
    );
    assert_success(&child.finish());
}

fn exercise_drop_restart(drop_kind: &str) {
    let profile = IsolatedProfile::new();
    let external = profile.root.join("external file.torrent");
    fs::write(&external, synthetic_torrent()).expect("external synthetic metainfo");
    run_helper(&profile, "import", drop_kind);

    let database = profile.db_path();
    let persisted = SqliteStore::open_auxiliary(&database).expect("inspect finished desktop");
    let original_ids: Vec<_> = persisted.list().iter().map(Download::id).collect();
    let imported = persisted
        .list()
        .iter()
        .find(|download| download.name() == "pack")
        .expect("imported torrent");
    let managed = fs::canonicalize(imported.source_url().expect("managed source"))
        .expect("resolve managed source");
    let imports = fs::canonicalize(profile.profile.join("rustorrent/torrents"))
        .expect("resolve managed directory");
    assert!(managed.starts_with(imports));
    assert!(
        fs::read_dir(profile.profile.join("rustorrent/torrent-imports"))
            .expect("inspect staging directory")
            .next()
            .is_none(),
        "confirmed imports must release staged metadata"
    );
    assert_ne!(
        managed,
        fs::canonicalize(&external).expect("resolve external source")
    );
    assert_eq!(
        fs::read(&managed).expect("managed metainfo"),
        synthetic_torrent()
    );
    drop(persisted);

    fs::remove_file(&external).expect("delete original metainfo before process restart");
    run_helper(&profile, "restart", drop_kind);
    assert!(!external.exists());
    assert_eq!(
        fs::read(&managed).expect("retained metainfo"),
        synthetic_torrent()
    );
    let restarted = SqliteStore::open_auxiliary(&database).expect("inspect restarted desktop");
    assert_eq!(
        restarted
            .list()
            .iter()
            .map(Download::id)
            .collect::<Vec<_>>(),
        original_ids,
        "restart preserves every task ID"
    );
    assert_eq!(
        fs::canonicalize(restarted.list()[2].source_url().expect("restored source"))
            .expect("resolve restored source"),
        managed
    );
}

#[test]
fn dropped_file_uri_survives_native_host_coexistence_and_process_restart() {
    exercise_drop_restart("file_uri");
}

#[test]
fn dropped_bytes_survive_native_host_coexistence_and_process_restart() {
    exercise_drop_restart("bytes");
}

// A separate process lets AppPaths use isolated environment variables safely.
#[test]
#[ignore = "subprocess entry point for desktop drop lifecycle tests"]
fn desktop_drop_process_helper() {
    let root = std::env::current_dir().expect("helper directory");
    let input = root.join(HELPER_INPUT);
    if !input.exists() {
        return;
    }
    let request: serde_json::Value =
        serde_json::from_slice(&fs::read(input).expect("read helper input"))
            .expect("helper input JSON");
    // The outer test owns cleanup after both desktop processes have exited.
    let profile = ManuallyDrop::new(IsolatedProfile {
        profile: root.join("profile"),
        root,
    });
    let paths = AppPaths::resolve();
    let owner = DesktopOwner::try_acquire(&paths.data_dir)
        .expect("acquire desktop profile")
        .expect("previous desktop process released ownership");
    // macOS can expose the same temporary directory through /var and /private/var.
    assert_eq!(
        fs::canonicalize(&paths.data_dir).expect("resolve application data directory"),
        fs::canonicalize(profile.profile.join("rustorrent"))
            .expect("resolve fixture data directory")
    );
    let (requests_tx, requests) = sync_channel(1);
    let listener = owner
        .listen(move |request| {
            requests_tx
                .try_send(request)
                .expect("bounded desktop queue")
        })
        .expect("desktop listener");
    let restarting = request["phase"] == "restart";
    let store = if restarting {
        SqliteStore::open(&paths.db_path).expect("restart desktop profile")
    } else {
        store_with_active_transfers(&profile)
    };
    let mut service = AppService::new(store);
    assert!(service.set_max_concurrent(2));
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
    let mut app = DesktopApp::new(service);
    if !restarting {
        let external = profile.root.join("external file.torrent");
        let command = match request["drop_kind"].as_str().expect("drop kind") {
            "file_uri" => serde_json::json!({
                "cmd": "drop_input",
                "input": url::Url::from_file_path(&external).expect("fixture file URI").as_str(),
            }),
            "bytes" => serde_json::json!({
                "cmd": "drop_torrent",
                "name": "external file.torrent",
                "bytes": fs::read(&external).expect("browser File bytes"),
            }),
            _ => panic!("unexpected drop kind"),
        };
        app.handle_ipc_json(&command.to_string());
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        let staged = loop {
            app.tick_background();
            let snapshot = app.snapshot();
            if let Some(preview) = snapshot.pending_torrent {
                assert_eq!(preview.name, "pack");
                assert_eq!(preview.files.len(), 2);
                assert_eq!(snapshot.downloads.len(), 2, "confirmation still required");
                break std::path::PathBuf::from(preview.path);
            }
            assert!(snapshot.last_error.is_none(), "{:?}", snapshot.last_error);
            assert!(Instant::now() < deadline, "drop preview timed out");
            thread::sleep(POLL_INTERVAL);
        };
        assert!(staged.exists());
        // Existing active rows fill both slots, preventing any transfer from starting.
        app.confirm_pending_torrent(&[1]);
        let deadline = Instant::now() + PROCESS_TIMEOUT;
        let snapshot = loop {
            app.tick_background();
            let snapshot = app.snapshot();
            assert!(snapshot.last_error.is_none(), "{:?}", snapshot.last_error);
            if snapshot.pending_torrent.is_none()
                && !snapshot.drop_import_pending
                && snapshot.downloads.len() == 3
            {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "torrent confirmation timed out");
            thread::sleep(POLL_INTERVAL);
        };
        assert!(!staged.exists(), "confirmed staging copy remains on disk");
        assert_eq!(snapshot.downloads[2].status, "Queued");
        assert_eq!(snapshot.selected_id, Some(snapshot.downloads[2].id));
        assert!(!app.has_active_transfers());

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
        let response = single_native_response(&host.finish());
        assert!(response.ok);
        assert_eq!(response.id, Some(browser_id));
    } else {
        assert!(!profile.root.join("external file.torrent").exists());
    }

    app.tick_background();
    let snapshot = app.snapshot();
    assert!(snapshot.last_error.is_none(), "{:?}", snapshot.last_error);
    assert_eq!(snapshot.downloads.len(), 4);
    for (existing, active_status) in snapshot.downloads[..2]
        .iter()
        .zip(["Checking", "Downloading"])
    {
        assert_eq!(existing.name, format!("active-{active_status}.bin"));
        assert_eq!(existing.bytes_done, 1);
        assert_eq!(
            existing.status,
            if restarting { "Paused" } else { active_status }
        );
    }
    let imported = &snapshot.downloads[2];
    assert_eq!(imported.name, "pack");
    assert_eq!(imported.status, "Queued");
    assert_eq!(imported.bytes_total, Some(8));
    assert_eq!(imported.files.len(), 2);
    assert!(!imported.files[0].selected);
    assert!(imported.files[1].selected);
    assert_eq!(snapshot.downloads[3].name, "browser.bin");
    assert_eq!(snapshot.downloads[3].status, "Queued");
    assert!(!app.has_active_transfers());
    let persisted = SqliteStore::open_auxiliary(&paths.db_path).expect("inspect live desktop");
    assert_eq!(persisted.list().len(), 4);
    assert_eq!(
        persisted.event_count("recovered").expect("recovery count"),
        if restarting { 2 } else { 0 }
    );
    let torrent = &persisted.list()[2];
    assert_eq!(
        persisted
            .load_torrent_selection(torrent.id())
            .expect("persisted selection"),
        Some(vec![1])
    );
    assert_eq!(
        fs::read(torrent.source_url().expect("saved managed source"))
            .expect("read managed metainfo"),
        synthetic_torrent()
    );
    drop(persisted);
    app.shutdown();
    drop(app);
    drop(listener);
}
