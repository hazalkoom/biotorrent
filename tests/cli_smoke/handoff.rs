//! A headless desktop handles live requests from compiled secondary processes.

use std::fs;
use std::path::Path;
use std::process::Output;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use rustorrent::adapters::handoff::{DesktopListener, DesktopOwner, HandoffRequest};
use rustorrent::adapters::os::AppPaths;
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, DownloadStore, UiPreferences};
use rustorrent::domain::DownloadStatus;
use rustorrent::ui::gui::{DesktopApp, DesktopSnapshot};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use super::{
    CliProcess, IsolatedProfile, POLL_INTERVAL, PROCESS_TIMEOUT, assert_success,
    native_request_frame, single_native_response, store_with_active_transfers,
};

fn desktop_app(
    profile: &IsolatedProfile,
    store: SqliteStore,
    max_concurrent: usize,
) -> DesktopApp<SqliteStore> {
    let mut service = AppService::new(store);
    assert!(service.set_max_concurrent(max_concurrent));
    assert!(service.set_ui_preferences(UiPreferences {
        auto_fetch_artwork: false,
        save_dir: Some(profile.root.to_string_lossy().into_owned()),
        ..UiPreferences::default()
    }));
    DesktopApp::with_paths(
        service,
        AppPaths {
            data_dir: profile
                .db_path()
                .parent()
                .expect("profile directory")
                .to_owned(),
            config_dir: profile.profile.join("config"),
            db_path: profile.db_path(),
            default_downloads_dir: profile.root.clone(),
        },
    )
}

fn wait_for_import(
    app: &mut DesktopApp<SqliteStore>,
    ready: impl Fn(&DesktopSnapshot) -> bool,
) -> DesktopSnapshot {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        app.tick_background();
        let snapshot = app.snapshot();
        if ready(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "import timed out with {:?}",
            snapshot.last_error
        );
        thread::sleep(POLL_INTERVAL);
    }
}

struct SecondaryProcesses<'a> {
    profile: &'a IsolatedProfile,
    _listener: DesktopListener,
    requests: Receiver<HandoffRequest>,
}

impl<'a> SecondaryProcesses<'a> {
    fn listen(profile: &'a IsolatedProfile) -> Self {
        let db = profile.db_path();
        let owner = DesktopOwner::try_acquire(db.parent().expect("data directory"))
            .expect("acquire desktop lock")
            .expect("isolated profile has no desktop");
        let (tx, requests) = sync_channel(1);
        let listener = owner
            .listen(move |request| {
                tx.try_send(request).expect("deliver desktop request");
            })
            .expect("listen for secondary processes");
        Self {
            profile,
            _listener: listener,
            requests,
        }
    }

    // Keep the desktop on this thread, just as the GUI event loop would.
    fn launch(&self, app: &mut DesktopApp<SqliteStore>, args: &[&str], input: &[u8]) -> Output {
        let mut child = self.profile.spawn(args);
        child.write_input(input);
        self.dispatch(app, &mut child);
        child.finish()
    }

    fn dispatch(&self, app: &mut DesktopApp<SqliteStore>, child: &mut CliProcess) {
        let request = loop {
            assert!(child.poll().is_none(), "CLI exited before desktop handoff");
            match self.requests.recv_timeout(POLL_INTERVAL) {
                Ok(request) => break request,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => panic!("desktop listener exited"),
            }
        };
        request
            .reply
            .send(app.handle_handoff(request.command))
            .expect("reply to caller");
    }
}

#[test]
fn secondary_launches_update_the_running_desktop_without_recovering_active_rows() {
    let profile = IsolatedProfile::new();
    let db = profile.db_path();
    let secondary = SecondaryProcesses::listen(&profile);
    // Both slots are occupied by synthetic active rows, so no transfer worker can start.
    let mut app = desktop_app(&profile, store_with_active_transfers(&profile), 2);

    assert_success(&secondary.launch(&mut app, &[], &[]));
    assert_eq!(app.snapshot().downloads.len(), 2, "focus only");

    let links = [
        ("http://127.0.0.1:9/direct.bin", "direct.bin", "HTTP"),
        (
            "https://127.0.0.1:9/remote.torrent",
            "remote.torrent",
            "HTTP",
        ),
        (
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=sample",
            "sample",
            "Torrent",
        ),
    ];
    let mut cli = profile.spawn(&links.map(|(argument, _, _)| argument));
    for (_, name, kind) in links {
        let before = app.snapshot().downloads.len();
        secondary.dispatch(&mut app, &mut cli);
        let snapshot = app.snapshot();
        assert_eq!(snapshot.downloads.len(), before + 1);
        let added = &snapshot.downloads[before];
        assert_eq!(added.name, name);
        assert_eq!(added.kind, kind);
        assert_eq!(added.status, "Queued");
        assert!(snapshot.pending_torrent.is_none());
    }
    assert_success(&cli.finish());

    let output = secondary.launch(
        &mut app,
        &["--native-host"],
        &native_request_frame("browser.bin"),
    );
    let response = single_native_response(&output);
    assert!(response.ok, "{}", response.message);
    assert_eq!(response.message, "queued http download");
    let snapshot = app.snapshot();
    assert_eq!(snapshot.downloads.len(), 6);
    let browser = &snapshot.downloads[5];
    assert_eq!(browser.name, "browser.bin");
    assert_eq!(browser.status, "Queued");
    assert_eq!(response.id, Some(browser.id));

    fs::write(profile.root.join("invalid.torrent"), b"invalid").expect("write invalid fixture");
    let failed = secondary.launch(&mut app, &["invalid.torrent"], &[]);
    assert_success(&failed);
    let failed = wait_for_import(&mut app, |snapshot| !snapshot.drop_import_pending);
    assert!(failed.last_error.is_some());
    assert!(failed.pending_torrent.is_none());

    let filename = "local file.torrent";
    let file = profile.root.join(filename);
    fs::write(
        &file,
        b"d4:infod6:lengthi1e4:name8:demo.txt12:piece lengthi16384e6:pieces20:01234567890123456789ee",
    )
    .expect("write local torrent");
    assert_success(&secondary.launch(&mut app, &[filename], &[]));
    let snapshot = wait_for_import(&mut app, |snapshot| snapshot.pending_torrent.is_some());
    let preview = snapshot.pending_torrent.expect("file-selection preview");
    assert!(Path::new(&preview.path).is_absolute());
    assert_eq!(
        fs::read(preview.path).expect("staged preview bytes"),
        fs::read(file).expect("original fixture bytes")
    );
    assert_eq!(preview.name, "demo.txt");
    assert_eq!(
        snapshot.downloads.len(),
        6,
        "preview must wait for confirmation"
    );
    assert_eq!(snapshot.downloads[0].status, "Checking");
    assert_eq!(snapshot.downloads[1].status, "Downloading");
    assert!(!app.has_active_transfers(), "unexpected worker");

    // A secondary process could otherwise pause SQLite rows behind the live desktop's back.
    let persisted = SqliteStore::open_auxiliary(&db).expect("inspect live database");
    assert_eq!(
        persisted.event_count("recovered").expect("recovery count"),
        0
    );
    assert_eq!(persisted.list().len(), 6);
    assert_eq!(persisted.list()[0].status(), DownloadStatus::Checking);
    assert_eq!(persisted.list()[1].status(), DownloadStatus::Downloading);
    assert_eq!(Some(persisted.list()[5].id().as_u64()), response.id);
}

#[test]
fn one_native_host_tracks_desktop_startup_and_shutdown_between_frames() {
    let profile = IsolatedProfile::new();
    let db = profile.db_path();
    let mut host = profile.spawn(&["--native-host"]);
    host.write_input(&native_request_frame("before.bin"));
    let before = host.next_native_id();

    let live = {
        // The host is waiting for the next frame. The desktop must be able to take ownership.
        let secondary = SecondaryProcesses::listen(&profile);
        let store = store_with_active_transfers(&profile);
        assert_eq!(store.list()[0].id().as_u64(), before);
        assert_eq!(store.list()[0].name(), "before.bin");
        // The two synthetic transfers fill both slots, keeping every browser link queued.
        let mut app = desktop_app(&profile, store, 2);
        host.write_input(&native_request_frame("live.bin"));
        secondary.dispatch(&mut app, &mut host);
        let live = host.next_native_id();
        let snapshot = app.snapshot();
        assert_eq!(snapshot.downloads.len(), 4);
        assert_eq!(snapshot.selected_id, Some(live));
        assert_eq!(snapshot.downloads[3].id, live);
        assert_eq!(snapshot.downloads[3].name, "live.bin");
        assert_eq!(snapshot.downloads[3].status, "Queued");
        assert!(!app.has_active_transfers());
        app.shutdown();
        live
    };

    host.write_input(&native_request_frame("after.bin"));
    let after = host.next_native_id();
    let _desktop = SecondaryProcesses::listen(&profile);
    let persisted = SqliteStore::open_auxiliary(&db).expect("inspect before desktop recovery");
    assert_eq!(
        persisted.event_count("recovered").expect("recovery count"),
        0
    );
    assert_eq!(persisted.list().len(), 5);
    assert_eq!(persisted.list()[1].status(), DownloadStatus::Checking);
    assert_eq!(persisted.list()[2].status(), DownloadStatus::Downloading);
    drop(persisted);

    let restarted = SqliteStore::open(&db).expect("restart desktop with idle host");
    assert_eq!(
        restarted.event_count("recovered").expect("recovery count"),
        2
    );
    let rows = restarted.list();
    assert_eq!(rows.len(), 5);
    for active in &rows[1..=2] {
        assert_eq!(active.status(), DownloadStatus::Paused);
        assert_eq!(active.bytes_done(), 1);
    }
    for (index, id, name) in [
        (0, before, "before.bin"),
        (3, live, "live.bin"),
        (4, after, "after.bin"),
    ] {
        assert_eq!(rows[index].id().as_u64(), id);
        assert_eq!(rows[index].name(), name);
        assert_eq!(rows[index].status(), DownloadStatus::Queued);
    }
    let output = host.finish();
    assert_success(&output);
    assert!(output.stdout.is_empty(), "unexpected extra native frames");
}

async fn serve_split_response(
    listener: TcpListener,
    started: SyncSender<()>,
    release: oneshot::Receiver<()>,
) {
    let (mut socket, _) = listener.accept().await.expect("accept transfer");
    let mut request = [0; 4096];
    let mut len = 0;
    while !request[..len].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
        assert!(len < request.len(), "HTTP headers exceeded fixture limit");
        let read = socket
            .read(&mut request[len..])
            .await
            .expect("read request");
        assert!(read > 0, "request ended before headers");
        len += read;
    }
    assert!(request[..len].starts_with(b"GET /active.bin "));
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabc")
        .await
        .expect("begin response");
    started.send(()).expect("signal active transfer");
    release.await.expect("wait for native host handoff");
    socket.write_all(b"def").await.expect("finish response");
}

#[test]
fn native_host_handoff_preserves_a_running_http_transfer_through_completion() {
    let profile = IsolatedProfile::new();
    let db = profile.db_path();
    let secondary = SecondaryProcesses::listen(&profile);
    let store = SqliteStore::open(&db).expect("create desktop database");
    let mut app = desktop_app(&profile, store, 1);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime");
    let listener = runtime
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind loopback fixture");
    let addr = listener.local_addr().expect("fixture address");
    let (started_tx, started_rx) = sync_channel(1);
    let (release_tx, release_rx) = oneshot::channel();
    thread::scope(|scope| {
        let server = scope.spawn(move || {
            runtime.block_on(async {
                let response = serve_split_response(listener, started_tx, release_rx);
                tokio::time::timeout(PROCESS_TIMEOUT * 2, response)
                    .await
                    .expect("loopback fixture timed out");
            });
        });
        app.submit_download(&format!("http://{addr}/active.bin"), "http");
        started_rx
            .recv_timeout(PROCESS_TIMEOUT)
            .expect("response started");
        assert!(app.has_active_transfers());
        let active_id = app.snapshot().downloads[0].id;

        let output = secondary.launch(
            &mut app,
            &["--native-host"],
            &native_request_frame("browser.bin"),
        );
        let response = single_native_response(&output);
        assert!(response.ok, "{}", response.message);
        let browser_id = response.id.expect("browser task ID");
        app.tick_background();
        let snapshot = app.snapshot();
        assert!(app.has_active_transfers());
        assert_eq!(snapshot.downloads.len(), 2);
        assert_eq!(snapshot.downloads[0].id, active_id);
        assert_eq!(snapshot.downloads[0].status, "Downloading");
        assert_eq!(snapshot.downloads[1].id, browser_id);
        assert_eq!(snapshot.downloads[1].name, "browser.bin");
        assert_eq!(snapshot.downloads[1].status, "Queued");
        let persisted = SqliteStore::open_auxiliary(&db).expect("inspect live database");
        assert_eq!(
            persisted.event_count("recovered").expect("recovery count"),
            0
        );
        assert_eq!(persisted.list().len(), 2);
        assert_eq!(persisted.list()[0].id().as_u64(), active_id);
        assert_eq!(persisted.list()[0].status(), DownloadStatus::Downloading);
        assert_eq!(persisted.list()[1].id().as_u64(), browser_id);
        assert_eq!(persisted.list()[1].status(), DownloadStatus::Queued);
        drop(persisted);

        // Keep the placeholder browser URL from starting when the sole slot opens.
        app.handle_ipc_json(&format!(r#"{{"cmd":"pause","id":{browser_id}}}"#));
        assert_eq!(app.snapshot().downloads[1].status, "Paused");
        release_tx.send(()).expect("release response");
        server.join().expect("loopback fixture");
    });

    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while app.has_active_transfers() {
        assert!(Instant::now() < deadline, "transfer completion timed out");
        app.tick_background();
        thread::sleep(Duration::from_millis(5));
    }
    let snapshot = app.snapshot();
    assert_eq!(snapshot.downloads[0].status, "Completed");
    assert_eq!(snapshot.downloads[0].bytes_done, 6);
    assert_eq!(
        fs::read(profile.root.join("active.bin")).expect("saved file"),
        b"abcdef"
    );
    app.shutdown();
    let persisted = SqliteStore::open_auxiliary(&db).expect("inspect completed transfer");
    assert_eq!(persisted.list()[0].status(), DownloadStatus::Completed);
    assert_eq!(persisted.list()[0].bytes_done(), 6);
}

#[test]
fn confirmed_local_handoff_survives_source_deletion_and_desktop_restart() {
    let profile = IsolatedProfile::new();
    let database = profile.db_path();
    let secondary = SecondaryProcesses::listen(&profile);
    let source = profile.root.join("demo.torrent");
    fs::write(
        &source,
        b"d4:infod6:lengthi1e4:name8:demo.txt12:piece lengthi16384e6:pieces20:01234567890123456789ee",
    )
    .expect("synthetic torrent");
    // Synthetic active rows occupy both slots, so confirmation cannot start a worker.
    let mut app = desktop_app(&profile, store_with_active_transfers(&profile), 2);
    assert_success(&secondary.launch(&mut app, &["demo.torrent"], &[]));
    wait_for_import(&mut app, |snapshot| snapshot.pending_torrent.is_some());
    assert_eq!(app.snapshot().downloads.len(), 2);
    assert_eq!(
        app.snapshot().pending_torrent.expect("preview").name,
        "demo.txt"
    );
    app.confirm_pending_torrent(&[0]);
    let snapshot = wait_for_import(&mut app, |snapshot| {
        snapshot.pending_torrent.is_none() && !snapshot.drop_import_pending
    });
    assert!(snapshot.pending_torrent.is_none());
    assert_eq!(snapshot.downloads.len(), 3);
    let added = &snapshot.downloads[2];
    let id = added.id;
    assert_eq!(added.name, "demo.txt");
    assert_eq!(added.status, "Queued");
    assert_eq!(snapshot.selected_id, Some(id));
    assert!(!app.has_active_transfers());
    app.shutdown();
    drop(app);
    drop(secondary);
    fs::remove_file(&source).expect("delete original torrent");

    let _desktop = SecondaryProcesses::listen(&profile);
    let store = SqliteStore::open(&database).expect("restart same profile");
    assert_eq!(store.event_count("recovered").expect("recovery count"), 2);
    assert_eq!(store.list()[2].id().as_u64(), id);
    assert_eq!(
        store
            .load_torrent_selection(store.list()[2].id())
            .expect("selection"),
        Some(vec![0])
    );
    let mut restarted = desktop_app(&profile, store, 2);
    let snapshot = restarted.snapshot();
    assert_eq!(snapshot.downloads.len(), 3);
    assert_eq!(snapshot.downloads[2].id, id);
    assert_eq!(snapshot.downloads[2].name, "demo.txt");
    assert_eq!(snapshot.downloads[2].status, "Queued");
    assert_eq!(snapshot.downloads[2].bytes_done, 0);
    assert!(!restarted.has_active_transfers());
    assert_eq!(snapshot.downloads[2].files.len(), 1);
    assert!(snapshot.downloads[2].files[0].selected);
    restarted.shutdown();
}
