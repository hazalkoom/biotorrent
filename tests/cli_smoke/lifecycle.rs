//! Exercise real HTTP workers against a loopback peer that controls when each body ends.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::application::{AppService, UiPreferences};
use rustorrent::domain::network::ConnectionConfig;
use rustorrent::ui::gui::DesktopApp;

use super::{IsolatedProfile, PROCESS_TIMEOUT, assert_success};

struct Loopback(TcpListener);

impl Loopback {
    fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind HTTP fixture");
        listener.set_nonblocking(true).expect("bound accept time");
        Self(listener)
    }

    fn url(&self) -> String {
        format!(
            "http://{}/fixture.bin",
            self.0.local_addr().expect("address")
        )
    }

    fn request(&self) -> (TcpStream, String) {
        self.request_with_poll(PROCESS_TIMEOUT, || {})
    }

    fn request_with_poll(&self, timeout: Duration, mut poll: impl FnMut()) -> (TcpStream, String) {
        let deadline = Instant::now() + timeout;
        let mut socket = loop {
            match self.0.accept() {
                Ok((socket, _)) => break socket,
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "no HTTP request arrived");
                    poll();
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("accept failed: {err}"),
            }
        };
        socket.set_nonblocking(false).expect("blocking stream");
        socket
            .set_write_timeout(Some(PROCESS_TIMEOUT))
            .expect("write timeout");
        let mut buffer = [0; 8192];
        let mut len = 0;
        while !buffer[..len].windows(4).any(|end| end == b"\r\n\r\n") {
            socket
                .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                .expect("request deadline");
            let n = socket.read(&mut buffer[len..]).expect("request headers");
            assert_ne!(n, 0, "truncated or oversized request");
            len += n;
        }
        let request = std::str::from_utf8(&buffer[..len]).expect("request");
        assert!(request.starts_with("GET /fixture.bin HTTP/1.1\r\n"));
        (socket, request.to_ascii_lowercase())
    }
}

#[test]
fn compiled_download_preserves_previous_output_across_invocations() {
    let profile = IsolatedProfile::new();
    let server = Loopback::bind();
    for (name, body) in [("fixture.bin", "first"), ("fixture (1).bin", "second")] {
        let output = thread::scope(|scope| {
            let cli = scope.spawn(|| profile.run(&["--download", &server.url(), "files"], &[]));
            let (mut socket, _) = server.request();
            // A full 200 also satisfies clients that probe for range support first.
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("send body");
            drop(socket);
            cli.join().expect("CLI thread")
        });
        assert_success(&output);
        let stdout = String::from_utf8(output.stdout).expect("download report");
        assert!(
            stdout
                .lines()
                .any(|line| line.starts_with("completed: ") && line.contains(name))
        );
        let files = profile.root.join("files");
        assert_eq!(
            fs::read(files.join(name)).expect("new output"),
            body.as_bytes()
        );
        assert_eq!(
            fs::read(files.join("fixture.bin")).expect("original"),
            b"first"
        );
        assert!(!files.join("fixture.bin.part").exists());
    }
    profile.assert_no_profile_writes();
}

fn open_service(profile: &IsolatedProfile) -> AppService<SqliteStore> {
    let service = AppService::new(SqliteStore::open(&profile.db_path()).expect("open profile"));
    assert_eq!(service.last_storage_error(), None);
    service
}

fn drain_workers(app: &mut DesktopApp<SqliteStore>) {
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    while app.has_active_transfers() {
        app.tick_background();
        assert!(
            Instant::now() < deadline,
            "worker stalled: {:?}",
            app.snapshot().last_error
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn desktop_quota_pause_survives_restart_and_resumes_only_the_missing_range() {
    let profile = IsolatedProfile::new();
    let server = Loopback::bind();
    let files = profile.root.join("files");
    let body = [vec![b'a'; 512], vec![b'b'; 512]].concat();
    let mut service = open_service(&profile);
    assert!(service.set_ui_preferences(UiPreferences {
        save_dir: Some(files.to_string_lossy().into_owned()),
        auto_fetch_artwork: false,
        // Pacing guarantees a progress report before we release the response.
        download_limit_bps: Some(1024),
        ..UiPreferences::default()
    }));
    service
        .set_connection_config(ConnectionConfig {
            http_connections: 1,
            ..ConnectionConfig::default()
        })
        .expect("single stream");
    let mut app = DesktopApp::new(service);
    app.handle_ipc_json(
        r#"{"cmd":"set_quota_policy","monthly_limit_bytes":1,"auto_pause_on_limit":true}"#,
    );
    app.submit_download(&server.url(), "http");
    assert_eq!(app.snapshot().counts.active, 1);
    let (mut first, headers) = server.request();
    assert!(!headers.contains("range:"));
    first
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nETag: \"v1\"\r\n\r\n")
        .expect("headers");
    first.write_all(&body[..512]).expect("partial body");
    // Keep the response open. Only the desktop policy can end this transfer.
    drain_workers(&mut app);
    let paused = app.snapshot();
    assert_eq!(paused.counts.paused, 1);
    assert!(
        paused
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("quota"))
    );
    let offset = paused.downloads[0].bytes_done;
    assert!((1..=512).contains(&offset));
    assert_eq!(paused.month_downloaded_bytes, offset);
    app.shutdown();
    drop(app);
    drop(first);

    let service = open_service(&profile);
    let task = &service.list_downloads()[0];
    assert_eq!(task.bytes_done(), offset);
    assert_eq!(task.status(), super::DownloadStatus::Paused);
    let mut entries = fs::read_dir(&files).expect("partial directory");
    let part = entries.next().expect("one partial").expect("entry").path();
    assert!(entries.next().is_none());
    assert_eq!(part.extension().and_then(|ext| ext.to_str()), Some("part"));
    drop(entries);
    assert_eq!(
        fs::read(&part).expect("checkpoint"),
        &body[..offset as usize]
    );
    let mut app = DesktopApp::new(service);
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    let blocked = app.snapshot();
    assert!(!app.has_active_transfers());
    assert_eq!(blocked.counts.paused, 1);
    assert_eq!(blocked.month_downloaded_bytes, offset);
    assert!(
        blocked
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("quota"))
    );

    app.handle_ipc_json(r#"{"cmd":"reset_quota"}"#);
    assert_eq!(app.snapshot().month_downloaded_bytes, 0);
    app.handle_ipc_json(
        r#"{"cmd":"set_quota_policy","monthly_limit_bytes":2048,"auto_pause_on_limit":true}"#,
    );
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    let (mut second, headers) = server.request();
    let expected_range = format!("range: bytes={offset}-");
    assert!(headers.lines().any(|line| line == expected_range));
    assert!(headers.lines().any(|line| line == "if-range: \"v1\""));
    let remaining = 1024 - offset;
    write!(second, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {offset}-1023/1024\r\nContent-Length: {remaining}\r\nETag: \"v1\"\r\n\r\n").expect("range headers");
    second
        .write_all(&body[offset as usize..])
        .expect("remaining body");
    drop(second);
    drain_workers(&mut app);
    assert_eq!(app.snapshot().last_error, None);
    assert_eq!(app.snapshot().counts.completed, 1);
    assert!(!part.exists());
    app.shutdown();
    drop(app);
    let service = open_service(&profile);
    assert_eq!(service.quota().http_down_bytes, remaining);
    let task = &service.list_downloads()[0];
    assert_eq!(task.status(), super::DownloadStatus::Completed);
    assert_eq!(task.bytes_done(), 1024);
    assert_eq!(
        fs::read(files.join("fixture.bin")).expect("full file"),
        body
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a private Xvfb display and xdotool"]
fn linux_webview_resumes_a_paused_download() {
    use rusqlite::{Connection, OpenFlags};
    use std::process::Command;

    assert_eq!(
        std::env::var("BIOTORRENT_TEST_XVFB").as_deref(),
        Ok("1"),
        "run inside a private Xvfb session as described in docs/TESTING_STRATEGY.md"
    );
    let profile = IsolatedProfile::new();
    let server = Loopback::bind();
    let files = profile.root.join("files");
    let mut service = open_service(&profile);
    assert!(service.set_ui_preferences(UiPreferences {
        save_dir: Some(files.to_string_lossy().into_owned()),
        auto_fetch_artwork: false,
        ..UiPreferences::default()
    }));
    let id = service
        .add_http_download(&server.url(), None)
        .expect("queue");
    service.pause_download(id).expect("seed paused task");
    drop(service);

    // Opening a second SqliteStore would run crash recovery against the live worker.
    let observer = Connection::open_with_flags(profile.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open read-only observer");
    let read_task = || -> (String, u64, Option<u64>) {
        observer
            .query_row(
                "SELECT status, bytes_done, bytes_total FROM downloads WHERE id = ?1",
                [id.as_u64() as i64],
                |row| {
                    let status: String = row.get(0)?;
                    let done: i64 = row.get(1)?;
                    let total: Option<i64> = row.get(2)?;
                    Ok((status, done as u64, total.map(|n| n as u64)))
                },
            )
            .expect("read persisted task")
    };

    struct ChildCleanup(std::process::Child);
    impl Drop for ChildCleanup {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut desktop = ChildCleanup(
        profile
            .command()
            .env_remove("WAYLAND_DISPLAY")
            .env("GDK_BACKEND", "x11")
            .env("LIBGL_ALWAYS_SOFTWARE", "1")
            .env("WEBKIT_DISABLE_DMABUF_RENDERER", "1")
            .spawn()
            .expect("launch native WebView"),
    );
    let pid = desktop.0.id().to_string();
    let mut next_key = Instant::now();
    let mut sent_key = false;
    // GTK can be visible before the JavaScript receives its initial state. Space
    // toggles pause, so stop retrying once the start is persisted, before TCP connects.
    let (mut socket, _) = server.request_with_poll(Duration::from_secs(30), || {
        assert_eq!(desktop.0.try_wait().expect("poll desktop"), None);
        if Instant::now() < next_key {
            return;
        }
        next_key = Instant::now() + Duration::from_millis(750);
        let (status, ..) = read_task();
        if status == "Downloading" {
            assert!(sent_key, "the paused task started before a UI command");
            return;
        }
        assert_eq!(status, "Paused", "unexpected state before the request");
        let search = Command::new("xdotool")
            .args([
                "search",
                "--onlyvisible",
                "--all",
                "--pid",
                &pid,
                "--name",
                "^BioTorrent$",
            ])
            .output()
            .expect("find desktop window");
        if !search.status.success() {
            return;
        }
        let windows = String::from_utf8(search.stdout).expect("window IDs");
        assert_eq!(windows.lines().count(), 1, "one visible desktop window");
        // Use XSetInputFocus directly because Xvfb has no window manager.
        for args in [["windowfocus", windows.trim()], ["key", "space"]] {
            assert!(
                Command::new("xdotool")
                    .args(args)
                    .status()
                    .expect("send shortcut")
                    .success()
            );
        }
        sent_key = true;
    });
    assert!(sent_key, "the paused task started before a UI command");
    assert_eq!(read_task().0, "Downloading");
    socket
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nweb")
        .expect("body");
    drop(socket);
    // File promotion precedes the controller's terminal event and SQLite commit.
    let deadline = Instant::now() + PROCESS_TIMEOUT;
    loop {
        assert_eq!(desktop.0.try_wait().expect("poll desktop"), None);
        let (status, done, total) = read_task();
        if status == "Completed" {
            assert_eq!((done, total), (3, Some(3)));
            break;
        }
        assert_eq!(status, "Downloading", "unexpected state after response");
        assert!(
            Instant::now() < deadline,
            "desktop did not persist completion"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read(files.join("fixture.bin")).expect("desktop output"),
        b"web"
    );
}
