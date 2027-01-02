#![cfg(test)]

use wry::http::StatusCode;

use super::*;
use crate::adapters::InMemoryStore;
use crate::adapters::artwork::ArtworkCandidate;
use crate::domain::TransferProgress;
use crate::domain::network::NetworkPolicy;
use crate::domain::schedule::{ALL_WEEKDAYS, LocalTime, ScheduleRule, Weekday};

fn bencode_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", raw.len()).into_bytes();
    out.extend_from_slice(raw);
    out
}

pub(super) fn make_synthetic_multifile_torrent(name: &str, files: &[(&str, u64)]) -> Vec<u8> {
    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bencode_bytes(b"files"));
    info.push(b'l');
    for (file_name, len) in files {
        info.push(b'd');
        info.extend_from_slice(&bencode_bytes(b"length"));
        info.extend_from_slice(format!("i{len}e").as_bytes());
        info.extend_from_slice(&bencode_bytes(b"path"));
        info.push(b'l');
        info.extend_from_slice(&bencode_bytes(file_name.as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend_from_slice(&bencode_bytes(b"name"));
    info.extend_from_slice(&bencode_bytes(name.as_bytes()));
    info.extend_from_slice(&bencode_bytes(b"piece length"));
    info.extend_from_slice(b"i16384e");
    info.extend_from_slice(&bencode_bytes(b"pieces"));
    info.extend_from_slice(&bencode_bytes(&[0x11u8; 20]));
    info.push(b'e');

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bencode_bytes(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

#[test]
fn snapshot_benchmark_fixture_only_seeds_active_torrents() {
    let mut service = AppService::new(InMemoryStore::new());
    let active = service
        .add_download("Active", DownloadKind::Torrent)
        .expect("torrent");
    service.start_download(active).expect("activate torrent");
    service
        .add_download("Queued", DownloadKind::Torrent)
        .expect("queue torrent");
    let http = service
        .add_download("Package", DownloadKind::Http)
        .expect("HTTP");
    service.start_download(http).expect("activate HTTP");
    let files = [TorrentFileEntry {
        index: 0,
        relative_path: "part.bin".into(),
        length_bytes: 8,
        selected: true,
    }];
    let app = DesktopApp::snapshot_benchmark_fixture(service, &files, &[4]);
    let snapshot = app.snapshot();
    assert_eq!(snapshot.total_peers, 8);
    assert_eq!(snapshot.downloads[0].files[0].done_bytes, 4);
    assert!(snapshot.downloads[1].files.is_empty());
    assert!(snapshot.downloads[2].files.is_empty());
    assert!(!app.has_active_transfers());
}

#[test]
fn desktop_app_adds_pauses_resumes_and_handles_invalid_ipc() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.save_dir = std::env::temp_dir().to_string_lossy().into_owned();
    app.handle_ipc_json(
        r#"{"cmd":"add_download","input":"http://127.0.0.1:1/ubuntu.iso","kind":"http"}"#,
    );
    assert_eq!(app.snapshot().counts.all, 1);

    app.handle_ipc_json(r#"{"cmd":"pause_all"}"#);
    assert_eq!(app.snapshot().counts.paused, 1);

    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    assert_eq!(app.snapshot().counts.queued, 1);
    assert!(app.has_active_transfers());

    app.handle_ipc_json("{bad-json");
    assert!(app.snapshot().last_error.is_some());
    app.shutdown();
    assert!(!app.has_active_transfers());
}

// Drive spawned torrent work explicitly so tiny fixtures cannot finish checking
// between UI commands on a background thread.
pub(super) fn manual_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

#[test]
fn dropped_http_metadata_url_uses_the_http_queue() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.runtime = Some(manual_runtime());
    app.handle_ipc_json(
        r#"{"cmd":"drop_input","input":"https://example.invalid/archive.torrent"}"#,
    );
    assert!(app.last_error.is_none(), "{:?}", app.last_error);
    assert_eq!(app.service.list_downloads().len(), 1);
    assert_eq!(app.service.list_downloads()[0].kind(), DownloadKind::Http);
    assert!(app.pending_torrent.is_none());
}

#[test]
fn invalid_drop_ipc_does_not_echo_untrusted_input() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.handle_ipc_json(r#"{"cmd":"drop_error","reason":"secret-passkey"}"#);
    assert!(app.last_error.is_some());
    assert!(!app.last_error.unwrap().contains("secret-passkey"));
    assert!(app.service.list_downloads().is_empty());
}

#[test]
fn handoff_starts_cold_links_and_queues_browser_overflow_in_the_live_view() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    // Register workers without polling either transfer or contacting any peers.
    app.runtime = Some(manual_runtime());
    assert!(app.service.set_max_concurrent(2));
    app.handle_launch_intents(vec![
        LaunchIntent::OpenHttpUrl("https://example.invalid/archive.torrent".into()),
        LaunchIntent::OpenMagnet(format!("magnet:?xt=urn:btih:{}", "ab".repeat(20))),
    ]);
    assert!(app.pending_torrent.is_none());
    assert_eq!(app.service.list_downloads()[0].kind(), DownloadKind::Http);
    assert!(app.active_cancels.contains_key(&DownloadId::new(1)));
    assert!(app.torrent_workers.contains_key(&DownloadId::new(2)));

    app.active_section = "completed".into();
    app.search_query = "old filter".into();
    let response = app.handle_handoff(HandoffCommand::Browser(NativeRequest {
        version: PROTOCOL_VERSION,
        action: "add".into(),
        url: "https://example.invalid/new?private=value".into(),
        filename: Some("browser.bin".into()),
    }));
    assert!(response.ok);
    assert_eq!(response.id, Some(3));
    let state = app.snapshot();
    assert_eq!(state.selected_id, response.id);
    assert_eq!(state.downloads[2].name, "browser.bin");
    assert_eq!(state.downloads[2].status, "Queued");
    assert_eq!(state.counts.active, 2);
    assert!(!app.snapshot_json().contains("private=value"));
}

#[test]
fn handoff_skips_expired_requests_and_replies_to_live_callers() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.runtime = Some(manual_runtime());
    app.auto_fetch_artwork = false;
    let submit = |reply| {
        HandoffRequest::new(
            HandoffCommand::Open(LaunchIntent::OpenHttpUrl(
                "https://example.invalid/retry.bin".into(),
            )),
            reply,
        )
    };

    let (reply, receiver) = tokio::sync::oneshot::channel();
    drop(receiver);
    assert!(!app.handle_live_handoff(submit(reply)));
    assert!(app.service.list_downloads().is_empty());
    assert!(!app.has_active_transfers());

    let (reply, mut receiver) = tokio::sync::oneshot::channel();
    assert!(app.handle_live_handoff(submit(reply)));
    let response = receiver.try_recv().expect("live reply");
    assert!(response.ok);
    assert_eq!(response.id, Some(1));
    assert_eq!(response.message, "queued http download");
    assert!(app.has_active_transfers());

    app.shutting_down = true;
    let (reply, mut receiver) = tokio::sync::oneshot::channel();
    assert!(!app.handle_live_handoff(submit(reply)));
    assert!(!receiver.try_recv().expect("shutdown reply").ok);
    assert_eq!(app.service.list_downloads().len(), 1);
}

#[test]
fn handoff_focus_and_rejected_browser_requests_leave_the_queue_alone() {
    let mut app = artwork_app();
    app.auto_fetch_artwork = false;
    app.search_query = "one".into();
    app.last_error = Some("Earlier queue error".into());
    let (reply, mut receiver) = tokio::sync::oneshot::channel();
    assert!(app.handle_live_handoff(HandoffRequest::new(HandoffCommand::Focus, reply,)));
    let response = receiver.try_recv().expect("focus reply");
    assert!(response.ok);
    assert_eq!(response.id, None);
    assert_eq!(app.search_query, "one");
    let response = app.handle_handoff(HandoffCommand::Browser(NativeRequest {
        version: PROTOCOL_VERSION + 1,
        action: "add".into(),
        url: "https://example.invalid/new".into(),
        filename: None,
    }));
    assert!(!response.ok);
    assert_eq!(response.id, None);
    let (reply, mut receiver) = tokio::sync::oneshot::channel();
    let request = HandoffRequest::new(
        HandoffCommand::Browser(NativeRequest {
            version: PROTOCOL_VERSION,
            action: "untrusted-action".into(),
            url: "https://example.invalid/new".into(),
            filename: None,
        }),
        reply,
    );
    assert!(!app.handle_live_handoff(request));
    assert!(!receiver.try_recv().expect("browser rejection").ok);
    assert_eq!(app.last_error.as_deref(), Some("Earlier queue error"));
    assert_eq!(app.snapshot().counts.all, 2);
    assert_eq!(app.snapshot().selected_id, Some(1));
    assert_eq!(app.search_query, "one");
    assert!(!app.has_active_transfers());
}

#[test]
fn startup_feedback_survives_only_the_initial_state_request() {
    let mut app = artwork_app();
    app.handle_launch_intents(vec![LaunchIntent::OpenTorrentFile(PathBuf::from(
        "/missing/startup.torrent",
    ))]);
    let error = app.last_error.clone().expect("startup rejection");
    app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
    assert_eq!(app.last_error.as_deref(), Some(error.as_str()));
    app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
    assert!(app.last_error.is_none());
}

#[test]
fn empty_launch_and_user_commands_keep_normal_error_acknowledgement() {
    let mut app = artwork_app();
    app.last_error = Some("earlier error".into());
    app.handle_launch_intents(Vec::new());
    app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
    assert!(app.last_error.is_none());

    app.handle_launch_intents(vec![LaunchIntent::OpenTorrentFile(PathBuf::from(
        "/missing/startup.torrent",
    ))]);
    app.handle_ipc_json(r#"{"cmd":"set_search","query":"user input"}"#);
    assert_eq!(app.search_query, "user input");
    app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
    assert!(app.last_error.is_none());
}

#[test]
fn handoff_previews_local_files_and_preserves_an_unconfirmed_selection() {
    let path =
        std::env::temp_dir().join(format!("biotorrent-handoff-{}.torrent", std::process::id()));
    let other = path.with_extension("other.torrent");
    std::fs::write(
        &path,
        make_synthetic_multifile_torrent("sample", &[("data.bin", 64)]),
    )
    .expect("fixture");
    std::fs::write(
        &other,
        make_synthetic_multifile_torrent("another", &[("other.bin", 128)]),
    )
    .expect("second fixture");
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let open = |path| HandoffCommand::Open(LaunchIntent::OpenTorrentFile(path));
    let response = app.handle_handoff(open(path.clone()));
    assert!(response.ok);
    assert_eq!(response.id, None);
    let original = app.snapshot().pending_torrent.expect("first preview");
    assert_eq!(original.name, "sample");
    std::fs::remove_file(&path).expect("remove fixture");

    // Browse results and native drops can arrive after the handoff opened a preview.
    app.open_torrent_preview(&other);
    assert_eq!(app.pending_torrent.as_ref(), Some(&original));
    let rejected = app.handle_handoff(open(other.clone()));
    assert!(!rejected.ok);
    assert!(rejected.message.contains("preview"));
    assert_eq!(app.pending_torrent.as_ref(), Some(&original));
    app.apply_command(DesktopCommand::CancelPendingTorrent);
    app.open_torrent_preview(&other);
    assert_eq!(app.snapshot().pending_torrent.unwrap().name, "another");
    app.apply_command(DesktopCommand::CancelPendingTorrent);
    app.handle_launch_intents(vec![LaunchIntent::OpenTorrentFile(path)]);
    app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|s| s.contains("read"))
    );
    std::fs::write(&other, b"invalid").expect("invalid fixture");
    let invalid = app.handle_handoff(open(other.clone()));
    assert!(!invalid.ok);
    assert!(invalid.message.contains("torrent"));
    std::fs::remove_file(other).expect("remove second fixture");
    assert!(app.pending_torrent.is_none());
    assert!(app.service.list_downloads().is_empty());
    assert!(!app.has_active_transfers());
}

#[test]
fn torrent_preview_and_per_file_selection_work_end_to_end() {
    let dir = std::env::temp_dir().join(format!("biotorrent-webview-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("preview.torrent");
    std::fs::write(
        &path,
        make_synthetic_multifile_torrent(
            "ResidentEvil4",
            &[("bin1.pak", 2048), ("bonus.mp4", 4096)],
        ),
    )
    .expect("write torrent");

    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.os_paths.data_dir = dir.join("profile");
    app.runtime = Some(manual_runtime());
    app.open_torrent_preview(&path);
    assert!(app.pending_torrent.is_some());

    app.confirm_pending_torrent(&[0]);
    let id = app.service.list_downloads()[0].id();
    app.pause_one(id);
    app.finish_torrent_worker(id);
    assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(2048));
    assert_eq!(app.snapshot().downloads[0].full_bytes, Some(6144));

    app.toggle_torrent_file(id, 1, true);
    assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(6144));

    app.set_all_torrent_files(id, false);
    assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(0));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn torrent_file_edits_wait_for_a_starting_worker_to_register_its_handle() {
    use crate::adapters::persistence::SqliteStore;

    let dir = std::env::temp_dir().join(format!("biotorrent-start-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fixture directory");
    let path = dir.join("season.torrent");
    std::fs::write(
        &path,
        make_synthetic_multifile_torrent("Season", &[("one", 8), ("two", 8)]),
    )
    .expect("fixture");
    let store = SqliteStore::open(&dir.join("downloads.db")).expect("database");
    let mut app = DesktopApp::new(AppService::new(store));
    app.auto_fetch_artwork = false;
    app.os_paths.data_dir = dir.join("profile");
    let runtime = manual_runtime();
    let adapter = runtime
        .block_on(TorrentAdapter::new(dir.clone(), true))
        .expect("offline session");
    app.runtime = Some(runtime);
    app.open_torrent_preview(&path);
    app.confirm_pending_torrent(&[0]);
    let id = app.service.list_downloads()[0].id();
    assert!(app.torrent_workers.contains_key(&id));

    // The worker has captured [0] but has not run yet.
    app.toggle_torrent_file(id, 1, true);
    assert_eq!(app.snapshot().downloads[0].selected_bytes, Some(8));
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("verification"))
    );
    assert!(app.torrent_adapter.set(adapter).is_ok());
    app.set_all_torrent_files(id, false);
    assert_eq!(app.service.list_downloads()[0].bytes_total(), Some(8));
    assert_eq!(
        app.service.load_torrent_selection(id).expect("selection"),
        Some(vec![0])
    );

    app.pause_one(id);
    app.finish_torrent_worker(id);
    app.toggle_torrent_file(id, 1, true);
    assert_eq!(
        app.service.load_torrent_selection(id).expect("selection"),
        Some(vec![0, 1])
    );
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_file_edits_during_verification_preserve_the_desktop_and_saved_selection() {
    use crate::adapters::persistence::SqliteStore;

    let dir = std::env::temp_dir().join(format!("biotorrent-check-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fixture directory");
    let path = dir.join("season.torrent");
    std::fs::write(
        &path,
        make_synthetic_multifile_torrent("Season", &[("one", 8), ("two", 8)]),
    )
    .expect("fixture");
    let store = SqliteStore::open(&dir.join("downloads.db")).expect("database");
    let mut service = AppService::new(store);
    let id = service.add_torrent_file_download(&path).expect("add");
    service.save_torrent_selection(id, &[0]);
    service.update_download_total(id, Some(8));
    service.start_download(id).expect("start");
    let mut app = DesktopApp::new(service);
    let runtime = manual_runtime();
    let adapter = runtime.block_on(async {
        let adapter = TorrentAdapter::new(dir.clone(), true)
            .await
            .expect("offline session");
        adapter
            .add_torrent_file(id, &path, Some(vec![0]))
            .await
            .expect("torrent");
        adapter
    });
    assert!(app.torrent_adapter.set(adapter.clone()).is_ok());
    assert!(adapter.stats_snapshot(id).expect("managed").is_checking);
    let check_selection = |app: &DesktopApp<SqliteStore>| {
        let snap = app.snapshot();
        assert_eq!(snap.downloads[0].selected_bytes, Some(8));
        assert_eq!(app.service.list_downloads()[0].bytes_total(), Some(8));
        assert_eq!(
            app.service.load_torrent_selection(id).expect("selection"),
            Some(vec![0])
        );
        assert!(
            snap.last_error
                .as_deref()
                .is_some_and(|e| e.contains("verification"))
        );
    };
    app.toggle_torrent_file(id, 1, true);
    check_selection(&app);
    runtime.block_on(adapter.pause(id)).expect("pause check");
    app.pause_one(id);
    assert_eq!(
        app.service.list_downloads()[0].status(),
        DownloadStatus::Paused
    );
    assert!(adapter.stats_snapshot(id).expect("managed").is_checking);
    app.set_all_torrent_files(id, false);
    check_selection(&app);
    app.last_error = None;
    app.toggle_torrent_file(id, 1, true);
    check_selection(&app);

    app.runtime = Some(runtime);
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    let runtime = app.runtime.take().expect("runtime");
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while adapter.stats_snapshot(id).expect("managed").is_checking {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("desktop worker resumed verification");
    });
    assert!(!dir.join("two").exists());
    app.pause_one(id);
    let worker = app.torrent_workers.remove(&id).expect("resumed worker");
    runtime
        .block_on(worker.task)
        .expect("worker joined")
        .expect("paused");
    runtime.block_on(adapter.remove(id, false)).expect("remove");
    drop(app);
    drop(runtime);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn network_policy_and_speed_history_enforce_invariants() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.apply_network_policy(
        true,
        String::from("wg0"),
        Some(String::from("http://127.0.0.1:8080")),
        true,
    );
    assert!(app.service.network_policy().kill_switch_enabled);
    app.enforce_kill_switch_with_interfaces(&[NetworkInterfaceInfo {
        name: String::from("eth0"),
        is_up: true,
        is_vpn_like: false,
    }]);
    assert!(app.last_error.as_deref().is_some_and(|e| e.contains("wg0")));

    for i in 1..=50_u64 {
        app.record_speed_sample(i * 100);
    }
    assert_eq!(app.speed_history.len(), MAX_SPEED_SAMPLES);
    assert_eq!(app.speed_history.front(), Some(&1100));
}

#[test]
fn lifecycle_vpn_loss_cancels_live_http_and_requires_explicit_resume_after_recovery() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let vpn_up = || {
        vec![NetworkInterfaceInfo {
            name: "wg-test".into(),
            is_up: true,
            is_vpn_like: true,
        }]
    };
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let dir = std::env::temp_dir().join(format!("biotorrent-vpn-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fresh fixture");
    app.save_dir = dir.to_string_lossy().into_owned();
    app.auto_fetch_artwork = false;
    app.interface_probe = vpn_up;
    app.apply_network_policy(true, "wg-test".into(), None, true);
    let runtime = app.runtime.as_ref().expect("runtime").handle().clone();
    let listener = runtime
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind");
    let url = format!("http://{}/vpn.bin", listener.local_addr().expect("address"));
    let receive_request = || {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let mut request = [0; 4096];
                let mut len = 0;
                while !request[..len].windows(4).any(|end| end == b"\r\n\r\n") {
                    let n = socket.read(&mut request[len..]).await.expect("headers");
                    assert_ne!(n, 0, "truncated or oversized request");
                    len += n;
                }
                assert!(request[..len].starts_with(b"GET /vpn.bin HTTP/1.1\r\n"));
                socket
            })
            .await
            .expect("HTTP worker should reach loopback")
        })
    };
    app.submit_download(&url, "http");
    let first = receive_request();
    assert_eq!(app.snapshot().counts.active, 1);
    // Keep the peer open to ensure the kill-switch is what interrupts the request.
    app.interface_probe = Vec::new;
    app.last_kill_switch_check = Instant::now() - Duration::from_secs(4);
    assert!(app.tick_background());
    tick_until(&mut app, |app| !app.has_active_transfers());
    drop(first);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("wg-test"))
    );
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    assert!(!app.has_active_transfers());
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("wg-test"))
    );

    app.interface_probe = vpn_up;
    app.tick_background();
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(app.service.network_policy().kill_switch_enabled);
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    let mut second = receive_request();
    runtime
        .block_on(
            second
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"),
        )
        .expect("send body");
    drop(second);
    tick_until(&mut app, |app| !app.has_active_transfers());
    assert_eq!(app.snapshot().counts.completed, 1);
    assert_eq!(
        std::fs::read(dir.join("vpn.bin")).expect("saved file"),
        b"ok"
    );
    app.shutdown();
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn toggle_theme_switches_snapshot_theme_label() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    assert_eq!(app.snapshot().theme, "dark");
    app.toggle_theme();
    assert_eq!(app.snapshot().theme, "light");
}

#[test]
fn serve_protocol_serves_embedded_assets_and_svg_fallback() {
    let shared = Arc::new(Mutex::new(ArtworkLookup {
        resolver: None,
        titles: HashMap::from([(DownloadId::new(1), String::from("Elden Ring"))]),
    }));
    let html = serve_protocol_request("/", &shared);
    assert_eq!(html.status(), StatusCode::OK);
    for route in [
        "/format.js",
        "/drop.js",
        "/views.js",
        "/modals.js",
        "/app.js",
    ] {
        let js = serve_protocol_request(route, &shared);
        assert_eq!(js.status(), StatusCode::OK, "route {route}");
        assert_eq!(
            js.headers()
                .get(wry::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/javascript; charset=utf-8"),
            "content-type for {route}"
        );
        assert!(!js.body().is_empty(), "empty body for {route}");
    }
    let art = serve_protocol_request("/artwork/1?v=2", &shared);
    assert_eq!(art.status(), StatusCode::OK);
    assert!(String::from_utf8_lossy(art.body()).contains("<svg"));
    let missing = serve_protocol_request("/nope", &shared);
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[test]
fn install_browser_hosts_command_deserializes() {
    let cmd: DesktopCommand =
        serde_json::from_str(r#"{"cmd":"install_browser_hosts"}"#).expect("deserialize command");
    assert!(matches!(cmd, DesktopCommand::InstallBrowserHosts));
}

#[test]
fn compute_smooth_torrent_bytes_advances_between_piece_boundaries() {
    // Mid-piece download: verified is still 2 MiB, fetched is 2.4 MiB -> display 2.4 MiB.
    assert_eq!(
        compute_smooth_torrent_bytes(0, 2_400_000, 2_097_152, 10_000_000, false, false),
        2_400_000
    );
    // Clamps strictly below bytes_total until finished.
    assert_eq!(
        compute_smooth_torrent_bytes(0, 10_500_000, 9_000_000, 10_000_000, false, false),
        9_999_999
    );
    // Checking always reports exact verified bytes.
    assert_eq!(
        compute_smooth_torrent_bytes(0, 5_000_000, 4_000_000, 10_000_000, true, false),
        4_000_000
    );
    // Finished reports exact total.
    assert_eq!(
        compute_smooth_torrent_bytes(0, 9_900_000, 10_000_000, 10_000_000, false, true),
        10_000_000
    );
}

#[test]
fn set_download_and_upload_limits_update_snapshot() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.handle_ipc_json(r#"{"cmd":"set_rate_limit","bytes_per_sec":1048576}"#);
    app.handle_ipc_json(r#"{"cmd":"set_upload_limit","bytes_per_sec":262144}"#);
    let snap = app.snapshot();
    assert_eq!(snap.rate_limit_bps, Some(1_048_576));
    assert_eq!(snap.upload_limit_bps, Some(262_144));

    app.handle_ipc_json(r#"{"cmd":"set_upload_limit","bytes_per_sec":null}"#);
    assert_eq!(app.snapshot().upload_limit_bps, None);
}

#[test]
fn save_tmdb_token_marks_configured_without_leaking_secret_in_snapshot() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    assert!(!app.snapshot().tmdb_configured);

    app.handle_ipc_json(r#"{"cmd":"save_tmdb_token","token":"synthetic-secret-value-123"}"#);
    assert!(app.snapshot().tmdb_configured);
    assert!(!app.snapshot_json().contains("synthetic-secret-value-123"));

    app.handle_ipc_json(r#"{"cmd":"save_tmdb_token","token":""}"#);
    assert!(!app.snapshot().tmdb_configured);
}

#[test]
fn unskipping_file_on_completed_torrent_reopens_and_recalculates_progress() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_torrent_file_download(Path::new("season.torrent"))
        .expect("add torrent");
    app.service.apply_transfer_event(&TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: PathBuf::from("/tmp/Lost"),
        bytes_total: 1000,
        downloaded_delta: 0,
    });
    app.torrent_files.insert(
        id,
        vec![
            TorrentFileEntry {
                index: 0,
                relative_path: String::from("ep1.mkv"),
                length_bytes: 1000,
                selected: true,
            },
            TorrentFileEntry {
                index: 1,
                relative_path: String::from("ep2.mkv"),
                length_bytes: 1000,
                selected: false,
            },
        ],
    );
    app.torrent_file_progress.insert(id, vec![1000, 0]);

    app.toggle_torrent_file(id, 1, true);

    let dl = app
        .service
        .list_downloads()
        .iter()
        .find(|d| d.id() == id)
        .expect("download exists");
    assert_ne!(dl.status(), DownloadStatus::Completed);
    assert_eq!(dl.bytes_done(), 1000);
    assert_eq!(dl.bytes_total(), Some(2000));
    let card = app.build_card_dto(dl);
    assert!((card.progress_percent - 50.0).abs() < 0.1);
}

#[test]
fn save_connection_config_updates_snapshot_with_safe_defaults() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let def = app.snapshot().connection_config;
    assert_eq!(def.http_connections, 4);
    assert!(!def.enable_upnp);
    assert!(!def.allow_upload_and_seeding);

    app.handle_ipc_json(
        r#"{"cmd":"save_connection_config","http_connections":6,"listen_port":55000,"enable_upnp":true,"enable_utp":true,"peer_limit":200,"allow_upload_and_seeding":true}"#,
    );
    let updated = app.snapshot().connection_config;
    assert_eq!(updated.http_connections, 6);
    assert_eq!(updated.listen_port, 55000);
    assert!(updated.enable_upnp);
    assert!(updated.allow_upload_and_seeding);
    assert_eq!(updated.peer_limit, 200);
}

#[test]
fn webview_data_dir_resolves_inside_writable_app_data_dir() {
    let paths = AppPaths::resolve();
    let dir = webview_data_dir(&paths);
    assert_eq!(dir.file_name().and_then(|s| s.to_str()), Some("webview"));
    assert_eq!(dir.parent(), Some(paths.data_dir.as_path()));
}

fn artwork_app() -> DesktopApp<InMemoryStore> {
    let mut service = AppService::new(InMemoryStore::new());
    for name in ["one", "two"] {
        service
            .add_download(name, DownloadKind::Http)
            .expect("download");
    }
    DesktopApp::new(service)
}

fn artwork_search(
    app: &mut DesktopApp<InMemoryStore>,
    id: u64,
    query: &str,
    title: &str,
) -> ArtworkSearchResult {
    let picker = app.artwork_picker.insert(ArtworkPicker::new(
        DownloadId::new(id),
        query.into(),
        "movie".into(),
    ));
    ArtworkSearchResult {
        request: Arc::clone(&picker.request),
        candidates: vec![ArtworkCandidate {
            title: title.into(),
            year: None,
            source: "fixture".into(),
            image_url: "https://example.invalid/cover.png".into(),
        }],
    }
}

fn app_with_proxy() -> DesktopApp<InMemoryStore> {
    let mut service = AppService::new(InMemoryStore::new());
    service
        .set_network_policy(NetworkPolicy {
            proxy_url: Some(String::from("http://127.0.0.1:8080")),
            ..NetworkPolicy::default()
        })
        .expect("valid proxy");
    DesktopApp::new(service)
}

#[test]
fn save_network_policy_preserves_proxy_when_omitted_or_null() {
    let mut app = app_with_proxy();
    for (command, interface) in [
        (
            r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"wg0","disable_dht_on_proxy":true}"#,
            "wg0",
        ),
        (
            r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"wg1","proxy_url":null,"disable_dht_on_proxy":true}"#,
            "wg1",
        ),
    ] {
        app.handle_ipc_json(command);
        assert_eq!(app.last_error, None);
        let policy = app.service.network_policy();
        assert_eq!(policy.required_interface.as_deref(), Some(interface));
        assert_eq!(policy.proxy_url.as_deref(), Some("http://127.0.0.1:8080"));
    }
}

#[test]
fn artwork_search_stays_closed_after_late_results() {
    let mut app = artwork_app();
    let late = artwork_search(&mut app, 1, "one", "late");
    app.handle_ipc_json(r#"{"cmd":"close_artwork_picker"}"#);
    assert!(!app.apply_artwork_candidates(late));
    assert!(app.snapshot().artwork_picker.is_none());
}

#[test]
fn artwork_search_rejects_an_earlier_identical_request_while_loading() {
    let mut app = artwork_app();
    let first = artwork_search(&mut app, 1, "one", "old");
    let second = artwork_search(&mut app, 1, "one", "new");
    assert!(!app.apply_artwork_candidates(first));
    assert!(app.snapshot().artwork_picker.unwrap().loading);
    assert!(app.apply_artwork_candidates(second));
    let picker = app.snapshot().artwork_picker.unwrap();
    assert!(!picker.loading);
    assert_eq!(picker.candidates[0].title, "new");
}

#[test]
fn artwork_search_preserves_newer_results_for_another_download() {
    let mut app = artwork_app();
    let first = artwork_search(&mut app, 1, "one", "old");
    let second = artwork_search(&mut app, 2, "two", "new");
    assert!(app.apply_artwork_candidates(second));
    assert!(!app.apply_artwork_candidates(first));
    let picker = app.snapshot().artwork_picker.unwrap();
    assert_eq!(picker.download_id, 2);
    assert_eq!(picker.query, "two");
    assert_eq!(picker.candidates[0].title, "new");
}

#[test]
fn artwork_search_expires_on_selection_change_even_if_the_user_switches_back() {
    let mut app = artwork_app();
    let late = artwork_search(&mut app, 1, "one", "late");
    app.handle_ipc_json(r#"{"cmd":"select","id":2}"#);
    assert_eq!(app.snapshot().selected_id, Some(2));
    assert!(app.snapshot().artwork_picker.is_none());

    app.handle_ipc_json(r#"{"cmd":"select","id":1}"#);
    assert!(!app.apply_local_artwork(&late.request, Path::new("")));
    assert!(!app.apply_artwork_candidates(late));
    assert!(app.snapshot().artwork_picker.is_none());
}

#[test]
fn artwork_search_keeps_input_when_selection_does_not_change() {
    let mut app = artwork_app();
    let current = artwork_search(&mut app, 1, "edited title", "match");
    app.handle_ipc_json(r#"{"cmd":"select","id":1}"#);
    app.handle_ipc_json(r#"{"cmd":"select","id":99}"#);
    assert!(app.last_error.is_some());
    app.submit_download("invalid URL", "http");
    assert_eq!(app.snapshot().selected_id, Some(1));
    assert!(app.apply_artwork_candidates(current));
    assert_eq!(app.snapshot().artwork_picker.unwrap().query, "edited title");
}

fn artwork_app_with_full_queue() -> DesktopApp<InMemoryStore> {
    let mut app = artwork_app();
    app.auto_fetch_artwork = false;
    // Occupy the only slot without a worker so newly added downloads stay offline.
    assert!(app.service.set_max_concurrent(1));
    let active = DownloadId::new(1);
    app.service.start_download(active).expect("start");
    app
}

#[test]
fn artwork_search_closes_when_an_added_download_becomes_selected() {
    let mut app = artwork_app_with_full_queue();
    let late = artwork_search(&mut app, 1, "one", "late");
    app.submit_download("https://example.invalid/three", "http");
    assert_eq!(app.snapshot().selected_id, Some(3));
    assert!(app.snapshot().artwork_picker.is_none());
    assert!(!app.apply_artwork_candidates(late));
}

#[test]
fn artwork_search_survives_rejected_torrent_selection_until_confirmation() {
    let dir = std::env::temp_dir().join(format!("biotorrent-artwork-sel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("three.torrent");
    std::fs::write(
        &path,
        make_synthetic_multifile_torrent("three", &[("sample", 1)]),
    )
    .expect("write torrent");
    let mut app = artwork_app_with_full_queue();
    app.os_paths.data_dir = dir.join("profile");
    let late = artwork_search(&mut app, 1, "edited title", "late");
    app.pending_torrent = Some(PendingTorrentDto {
        path: path.to_string_lossy().into_owned(),
        name: "three".into(),
        info_hash: "11".repeat(20),
        total_bytes: 1,
        files: vec![TorrentFileDto {
            index: 0,
            relative_path: "sample".into(),
            length_bytes: 1,
            done_bytes: 0,
            selected: true,
            progress_percent: 0.0,
            state: "selected".into(),
        }],
    });
    app.confirm_pending_torrent(&[]);
    assert_eq!(app.snapshot().selected_id, Some(1));
    assert_eq!(app.snapshot().artwork_picker.unwrap().query, "edited title");

    app.confirm_pending_torrent(&[0]);
    assert_eq!(app.snapshot().selected_id, Some(3));
    assert!(app.snapshot().artwork_picker.is_none());
    assert!(!app.apply_artwork_candidates(late));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn artwork_search_closes_only_when_its_download_is_removed() {
    let mut app = artwork_app();
    let result = artwork_search(&mut app, 1, "one", "late");
    app.remove_download(DownloadId::new(2), false);
    assert!(app.snapshot().artwork_picker.unwrap().loading);
    app.remove_download(DownloadId::new(1), false);
    assert!(app.snapshot().artwork_picker.is_none());
    assert!(!app.apply_artwork_candidates(result));
    app.handle_ipc_json(r#"{"cmd":"search_artwork","id":1,"query":"one","category":"movie"}"#);
    assert!(app.last_error.is_some());
    assert!(app.snapshot().artwork_picker.is_none());
}

#[test]
fn artwork_search_aborts_superseded_worker_even_if_new_search_is_unavailable() {
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};

    let mut app = artwork_app();
    let late = artwork_search(&mut app, 1, "one", "late");
    let (tx, rx) = sync_channel::<()>(1);
    let task = app.runtime.as_ref().unwrap().spawn(async move {
        let _guard = tx;
        std::future::pending().await
    });
    app.artwork_picker.as_mut().unwrap().search = Some(task);

    // No event loop is installed in a headless controller.
    app.handle_ipc_json(r#"{"cmd":"search_artwork","id":2,"query":"  two  ","category":"game"}"#);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(!app.apply_artwork_candidates(late));
    let picker = app.snapshot().artwork_picker.unwrap();
    assert_eq!(picker.download_id, 2);
    assert_eq!(picker.query, "two");
    assert_eq!(picker.category, "game");
    assert!(!picker.loading);
    assert!(app.last_error.is_some());
}

#[test]
fn artwork_search_ignores_local_selection_from_a_closed_picker() {
    let mut app = artwork_app();
    let old = artwork_search(&mut app, 1, "one", "old");
    app.handle_ipc_json(r#"{"cmd":"close_artwork_picker"}"#);
    let new = artwork_search(&mut app, 1, "one", "new");
    assert!(!app.apply_local_artwork(&old.request, Path::new("")));
    assert!(app.last_error.is_none());
    assert!(app.apply_artwork_candidates(new));
}

#[test]
fn artwork_search_accepts_empty_results_only_once() {
    let mut app = artwork_app();
    let duplicate = artwork_search(&mut app, 1, "one", "late");
    let empty = ArtworkSearchResult {
        request: Arc::clone(&duplicate.request),
        candidates: Vec::new(),
    };
    assert!(app.apply_artwork_candidates(empty));
    assert!(!app.apply_artwork_candidates(duplicate));
    let picker = app.snapshot().artwork_picker.unwrap();
    assert!(!picker.loading);
    assert!(picker.candidates.is_empty());
}

#[test]
fn save_network_policy_replaces_and_explicitly_clears_proxy() {
    let mut app = app_with_proxy();
    app.handle_ipc_json(
        r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"  http://127.0.0.1:9090  ","disable_dht_on_proxy":true}"#,
    );
    assert_eq!(app.last_error, None);
    assert_eq!(
        app.service.network_policy().proxy_url.as_deref(),
        Some("http://127.0.0.1:9090")
    );
    app.handle_ipc_json(
        r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"","disable_dht_on_proxy":true}"#,
    );
    assert_eq!(app.last_error, None);
    assert_eq!(app.service.network_policy().proxy_url, None);
}

#[test]
fn save_network_policy_rejects_invalid_proxy_replacements_atomically() {
    let mut app = app_with_proxy();
    let original = app.service.network_policy().clone();
    for proxy in [
        "ftp://127.0.0.1:21",
        "http://user:pass@127.0.0.1:8080",
        "socks5://***:***@127.0.0.1:1080",
    ] {
        app.handle_ipc_json(&format!(
            r#"{{"cmd":"save_network_policy","kill_switch_enabled":true,"required_interface":"wg0","proxy_url":"{proxy}","disable_dht_on_proxy":true}}"#
        ));
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("proxy"))
        );
        assert_eq!(app.service.network_policy(), &original);
    }
}

#[test]
fn save_network_policy_preserves_live_tmdb_token_on_artwork_resolver() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.handle_ipc_json(r#"{"cmd":"save_tmdb_token","token":"synthetic-tmdb-token"}"#);
    assert!(
        app.artwork_resolver
            .as_ref()
            .expect("resolver")
            .has_tmdb_token()
    );

    app.handle_ipc_json(
        r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"","disable_dht_on_proxy":true}"#,
    );
    assert!(
        app.artwork_resolver
            .as_ref()
            .expect("resolver after policy save")
            .has_tmdb_token(),
        "saving network policy must not drop the configured TMDB token from the live resolver"
    );
    assert!(
        app.artwork_shared
            .lock()
            .expect("lock")
            .resolver
            .as_ref()
            .expect("shared resolver")
            .has_tmdb_token(),
        "shared artwork lookup resolver must also retain the configured TMDB token"
    );

    app.handle_ipc_json(
        r#"{"cmd":"save_network_policy","kill_switch_enabled":false,"required_interface":"","proxy_url":"http://127.0.0.1:8080","disable_dht_on_proxy":true}"#,
    );
    assert!(
        app.artwork_resolver
            .as_ref()
            .expect("resolver after proxy save")
            .has_tmdb_token(),
        "saving network policy with a proxy must still retain the configured TMDB token"
    );
}

fn pending_http_output(tag: &str) -> (DesktopApp<InMemoryStore>, DownloadId, PathBuf) {
    let dir = std::env::temp_dir().join(format!("biotorrent-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp");
    let mut service = AppService::new(InMemoryStore::new());
    let id = service
        .add_http_download("http://127.0.0.1/test.bin", None)
        .expect("add");
    service.start_download_in_dir(id, &dir).expect("start");
    let part = service.list_downloads()[0]
        .http_output()
        .expect("part")
        .to_path_buf();
    let mut app = DesktopApp::new(service);
    // Keep any unexpected restart from touching the network during the race.
    app.runtime = Some(manual_runtime());
    app.active_cancels.insert(id, watch::channel(false).0);
    (app, id, part)
}

#[test]
fn http_output_delete_supersedes_pending_restart_and_can_be_cancelled_by_keep() {
    let (mut app, id, part) = pending_http_output("delete-keep");
    std::fs::write(&part, b"partial").expect("part");
    app.pause_one(id);
    app.start_task(id);
    app.remove_download(id, true);
    app.resume_all_paused();
    app.start_task(id);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(app.active_cancels.is_empty());
    assert!(!app.pending_manual_starts.contains(&id));
    app.remove_download(id, false);
    assert!(app.service.list_downloads().is_empty());
    app.event_tx
        .try_send(TransferEvent::Paused {
            id,
            bytes_done: 7,
            downloaded_delta: 7,
            resume_meta: HttpResumeMeta::default(),
        })
        .expect("worker paused after keep");
    app.tick_background();
    assert!(!app.has_active_transfers());
    assert!(app.last_error.is_none(), "{:?}", app.last_error);
    assert!(!app.resume_meta.contains_key(&id));
    assert_eq!(app.service.quota().total_bytes(), 7);
    assert_eq!(std::fs::read(&part).expect("kept"), b"partial");
    std::fs::remove_dir_all(part.parent().expect("dir")).expect("cleanup");
}

#[test]
fn http_output_removed_worker_progress_still_triggers_quota_enforcement() {
    let (mut app, id, part) = pending_http_output("keep-quota");
    app.update_quota_policy(Some(5), true);
    app.remove_download(id, false);
    let other = app
        .service
        .add_download("other", DownloadKind::Http)
        .expect("add");
    app.service.start_download(other).expect("start");
    app.event_tx
        .try_send(TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 7,
            bytes_total: Some(10),
            speed_bytes_per_sec: 1,
            downloaded_delta: 7,
            is_checking: false,
        }))
        .expect("in-flight progress");
    assert!(app.tick_background());
    assert_eq!(app.service.quota().total_bytes(), 7);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(app.has_active_transfers());
    std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
}

#[test]
fn http_output_failed_flush_reports_once_and_keeps_the_paused_checkpoint() {
    for quota_limit in [None, Some(4)] {
        let (mut app, id, part) = pending_http_output("pause-flush-failure");
        app.update_quota_policy(quota_limit, true);
        let progress = |bytes_done, downloaded_delta| {
            TransferEvent::Progress(TransferProgress {
                id,
                bytes_done,
                bytes_total: Some(80),
                speed_bytes_per_sec: 100,
                downloaded_delta,
                is_checking: false,
            })
        };
        assert!(app.service.apply_transfer_event(&progress(7, 0)));
        app.pause_one(id);
        let checkpoint = app.service.list_downloads()[0].clone();
        assert_eq!(checkpoint.status(), DownloadStatus::Paused);
        assert_eq!(checkpoint.bytes_done(), 7);

        app.event_tx
            .try_send(progress(11, 4))
            .expect("in-flight progress");
        let failure = TransferEvent::Failed {
            id,
            error: String::from("failed to flush HTTP partial"),
            downloaded_delta: 0,
        };
        app.event_tx
            .try_send(failure.clone())
            .expect("failed flush");
        assert!(app.tick_background());
        assert!(!app.has_active_transfers());
        assert_eq!(app.service.quota().total_bytes(), 4);
        assert_eq!(app.service.list_downloads()[0], checkpoint);
        let message = app.snapshot().last_error.expect("worker error");
        assert_eq!(message.matches("failed to flush HTTP partial").count(), 1);
        assert_eq!(
            message.contains("Monthly quota reached"),
            quota_limit.is_some()
        );

        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        app.event_tx.try_send(failure).expect("duplicate failure");
        assert!(!app.drain_transfer_events());
        assert_eq!(app.service.list_downloads()[0], checkpoint);
        assert!(app.last_error.is_none());
        std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
    }
}

#[test]
fn http_output_resume_waits_for_flush_and_consumes_cached_validators() {
    let (mut app, id, part) = pending_http_output("restart-flush");
    app.pause_one(id);
    app.resume_all_paused();
    app.start_task(id);
    assert!(app.active_cancels.is_empty());
    app.event_tx
        .try_send(TransferEvent::Paused {
            id,
            bytes_done: 7,
            downloaded_delta: 7,
            resume_meta: HttpResumeMeta {
                etag: Some(String::from("v1")),
                ..HttpResumeMeta::default()
            },
        })
        .expect("acknowledge");
    assert!(app.tick_background());
    assert!(app.active_cancels.contains_key(&id));
    assert_eq!(app.service.list_downloads()[0].bytes_done(), 7);
    assert!(!app.resume_meta.contains_key(&id));
    assert!(app.last_error.is_none());
    std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
}

#[test]
fn http_output_restore_only_caches_validators_for_owned_partials() {
    use crate::adapters::persistence::SqliteStore;
    let dir = std::env::temp_dir().join(format!("biotorrent-restore-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("directory");
    let db = dir.join("resume.db");
    let mut service = AppService::new(SqliteStore::open(&db).expect("open"));
    let meta = HttpResumeMeta {
        etag: Some(String::from("v1")),
        ..HttpResumeMeta::default()
    };
    let owned = service
        .add_http_download("http://127.0.0.1/file", None)
        .expect("owned");
    let legacy = service
        .add_http_download("http://127.0.0.1/file", None)
        .expect("legacy");
    service.start_download_in_dir(owned, &dir).expect("start");
    for id in [owned, legacy] {
        service.pause_download(id).expect("pause");
        service.save_resume_meta(id, &meta);
    }
    drop(service);
    let service = AppService::new(SqliteStore::open(&db).expect("restore"));
    let (_, restored, _, error) = restore_persisted_metadata(&service);
    assert!(error.is_none());
    assert_eq!(restored, HashMap::from([(owned, meta)]));
    drop(service);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn http_output_deferred_cleanup_failure_keeps_the_row_retryable() {
    let (mut app, id, part) = pending_http_output("delete-retry");
    std::fs::create_dir(&part).expect("directory blocks file deletion");
    app.remove_download(id, true);
    app.event_tx
        .try_send(TransferEvent::Paused {
            id,
            bytes_done: 0,
            downloaded_delta: 0,
            resume_meta: HttpResumeMeta {
                etag: Some(String::from("latest")),
                ..HttpResumeMeta::default()
            },
        })
        .expect("pause");
    app.tick_background();
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(app.last_error.is_some());
    assert!(!app.has_active_transfers());
    assert_eq!(
        app.resume_meta
            .get(&id)
            .and_then(|meta| meta.etag.as_deref()),
        Some("latest")
    );
    std::fs::remove_dir(&part).expect("clear obstruction");
    app.remove_download(id, true);
    assert!(app.service.list_downloads().is_empty());
    std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
}

#[test]
fn http_output_failed_worker_releases_stopped_partial_for_deletion() {
    let (mut app, id, part) = pending_http_output("delete-failed");
    std::fs::write(&part, b"partial").expect("part");
    app.stop_one(id);
    app.remove_download(id, true);
    assert!(part.exists());
    app.event_tx
        .try_send(TransferEvent::Failed {
            id,
            error: String::from("worker failed"),
            downloaded_delta: 0,
        })
        .expect("terminal failure");
    app.tick_background();
    assert!(!app.has_active_transfers());
    assert!(app.service.list_downloads().is_empty());
    std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
}

#[test]
fn http_output_shutdown_drains_pending_delete() {
    let (mut app, id, part) = pending_http_output("delete-shutdown");
    std::fs::write(&part, b"partial").expect("part");
    app.remove_download(id, true);
    let events = app.event_tx.clone();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        events
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 7,
                downloaded_delta: 7,
                resume_meta: HttpResumeMeta::default(),
            })
            .expect("terminal event");
    });
    app.shutdown();
    worker.join().expect("worker");
    assert!(!app.has_active_transfers());
    assert!(app.service.list_downloads().is_empty());
    assert!(app.last_error.is_none());
    std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
}

#[test]
fn http_output_setup_failure_never_waits_for_an_unspawned_worker() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_http_download("http://127.0.0.1/blocked", None)
        .expect("add");
    app.apply_network_policy(
        false,
        String::new(),
        Some(String::from("socks5://127.0.0.1:1080")),
        true,
    );
    for _ in 0..2 {
        app.start_task(id);
        assert_eq!(app.snapshot().counts.paused, 1);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|err| err.contains("proxy"))
        );
        assert!(!app.has_active_transfers());
    }
}

#[test]
fn http_output_delete_waits_for_the_last_segment_checkpoint() {
    let (mut app, id, part) = pending_http_output("segment-close");
    std::fs::write(&part, b"partial").expect("part");
    app.remove_download(id, true);
    assert!(app.has_active_transfers());
    assert!(part.exists());
    let sidecar = part.with_extension("part.segs");
    std::fs::write(&sidecar, b"checkpoint").expect("last write");
    app.event_tx
        .try_send(TransferEvent::Paused {
            id,
            bytes_done: 7,
            downloaded_delta: 7,
            resume_meta: HttpResumeMeta::default(),
        })
        .expect("pause");
    app.tick_background();
    assert!(!app.has_active_transfers());
    assert!(app.service.list_downloads().is_empty());
    assert!(!part.exists() && !sidecar.exists());
    std::fs::remove_dir(part.parent().expect("dir")).expect("empty directory");
}

#[test]
fn http_output_preserves_replacement_before_completion_is_processed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let dir = std::env::temp_dir().join(format!("biotorrent-replaced-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("directory");
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.save_dir = dir.to_str().expect("path").to_owned();
    let listener = app
        .runtime
        .as_ref()
        .expect("runtime")
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind");
    let addr = listener.local_addr().expect("address");
    let id = app
        .service
        .add_http_download(&format!("http://{addr}/test.bin"), None)
        .expect("add");
    app.start_task(id);
    app.runtime.as_ref().expect("runtime").block_on(async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.expect("read request") > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nold")
                .await
                .expect("respond");
            // The worker drops its receiver after queuing the terminal event.
            app.active_cancels[&id].closed().await;
        })
        .await
        .expect("worker finished");
    });

    let path = dir.join("test.bin");
    assert_eq!(std::fs::read(&path).expect("promoted file"), b"old");
    std::fs::rename(&path, dir.join("moved.bin")).expect("move output");
    std::fs::write(&path, b"new").expect("replacement");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .expect("open replacement")
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(946_684_800))
        .expect("distinct timestamp even on coarse filesystems");

    app.tick_background();
    assert_eq!(app.snapshot().counts.completed, 1);
    app.remove_download(id, true);
    let replacement = std::fs::read(&path);
    std::fs::remove_dir_all(dir).expect("cleanup");
    assert_eq!(replacement.expect("replacement must survive"), b"new");
    assert_eq!(app.snapshot().counts.completed, 1);
    assert!(app.last_error.is_some());
}

#[test]
fn http_output_delete_handles_promotion_just_before_cancellation() {
    for action in ["remove", "pause", "stop"] {
        let (mut app, id, part) = pending_http_output(action);
        let dir = part.parent().expect("dir");
        let final_path = dir.join("test (1).bin");
        std::fs::write(&final_path, b"data").expect("final");
        app.event_tx
            .try_send(TransferEvent::Completed {
                id,
                http_file_identity: crate::application::LocalFileCleaner::file_identity(
                    &final_path,
                    4,
                )
                .expect("fixture identity"),
                final_path: final_path.clone(),
                bytes_total: 4,
                downloaded_delta: 4,
            })
            .expect("completion");
        match action {
            "pause" => {
                app.pause_one(id);
                app.start_task(id);
            }
            "stop" => app.stop_one(id),
            _ => app.remove_download(id, true),
        }
        app.tick_background();
        assert!(app.last_error.is_none(), "{:?}", app.last_error);
        assert!(!app.has_active_transfers());
        if action != "remove" {
            assert_eq!(
                app.service.list_downloads()[0].http_output(),
                Some(final_path.as_path())
            );
            app.remove_download(id, true);
        }
        assert!(app.service.list_downloads().is_empty());
        assert!(!final_path.exists(), "{action}");
        std::fs::remove_dir(dir).expect("empty directory");
    }
}

#[test]
fn desktop_app_remove_delete_files_cleans_http_part_and_sidecar() {
    let dir = crate::test_support::TestDir::new("gui-delete");
    let mut service = AppService::new(InMemoryStore::new());
    for _ in 0..2 {
        let id = service
            .add_http_download("https://example.com/shared.bin", None)
            .expect("add");
        service
            .start_download_in_dir(id, dir.path())
            .expect("start");
        service.pause_download(id).expect("pause");
    }
    let del_part = service.list_downloads()[0]
        .http_output()
        .expect("first")
        .to_path_buf();
    let keep_part = service.list_downloads()[1]
        .http_output()
        .expect("second")
        .to_path_buf();
    assert_ne!(del_part, keep_part);
    let del_segs = del_part.with_extension("part.segs");
    let tmp = del_part.with_extension("part.segs.tmp");
    let unrelated = dir.join("shared.bin.part");
    for path in [&del_part, &del_segs, &tmp, &keep_part, &unrelated] {
        std::fs::write(path, b"data").expect("write fixture");
    }
    let mut app = DesktopApp::new(service);
    app.save_dir = dir.join("changed").to_string_lossy().into_owned();
    app.remove_download(DownloadId::new(1), true);
    assert!(app.last_error.is_none());
    assert!(!del_part.exists());
    assert!(!del_segs.exists());
    assert!(!tmp.exists());
    assert!(unrelated.exists());

    app.remove_download(DownloadId::new(2), false);
    assert!(app.last_error.is_none());
    assert!(keep_part.exists());
    assert!(app.service.list_downloads().is_empty());
}

fn offline_torrent_session(
    label: &str,
    complete: bool,
    uploads: bool,
) -> (DesktopApp<InMemoryStore>, DownloadId, PathBuf) {
    let dir = std::env::temp_dir().join(format!("biotorrent-{label}-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fresh fixture");
    let source = dir.join("fixture.torrent");
    let data = if complete {
        std::fs::write(dir.join("hello.txt"), b"hello world").expect("existing payload");
        let mut bytes =
            b"d4:infod6:lengthi11e4:name9:hello.txt12:piece lengthi16384e6:pieces20:".to_vec();
        bytes.extend_from_slice(&[
            0x2a, 0xae, 0x6c, 0x35, 0xc9, 0x4f, 0xcf, 0xb4, 0x15, 0xdb, 0xe9, 0x5f, 0x40, 0x8b,
            0x9c, 0xe9, 0x1e, 0xe8, 0x46, 0xed,
        ]);
        bytes.extend_from_slice(b"ee");
        bytes
    } else {
        make_synthetic_multifile_torrent("ShowSeason1", &[("episode1.mkv", 8), ("episode2.mkv", 8)])
    };
    std::fs::write(&source, &data).expect("fixture");
    let mut service = AppService::new(InMemoryStore::new());
    let conn = ConnectionConfig {
        allow_upload_and_seeding: uploads,
        ..ConnectionConfig::default()
    };
    service.set_connection_config(conn).expect("config");
    let name = inspect_torrent_bytes(&data).expect("metadata").name;
    let id = service
        .add_torrent_file_download_with_name(&source, Some(&name))
        .expect("add");
    let mut app = DesktopApp::new(service);
    app.save_dir = dir.to_string_lossy().into_owned();
    let adapter = app
        .runtime
        .as_ref()
        .expect("runtime")
        .block_on(TorrentAdapter::with_policies(
            dir.clone(),
            true,
            app.service.network_policy(),
            &conn,
        ))
        .expect("offline adapter");
    assert!(app.torrent_adapter.set(adapter).is_ok());
    (app, id, dir)
}

fn offline_torrent(
    label: &str,
    complete: bool,
    uploads: bool,
) -> (DesktopApp<InMemoryStore>, DownloadId, PathBuf) {
    let (mut app, id, dir) = offline_torrent_session(label, complete, uploads);
    app.start_task(id);
    tick_until(&mut app, |app| {
        app.torrent_adapter.get().is_some_and(|a| a.is_managed(id))
    });
    (app, id, dir)
}

fn tick_until(
    app: &mut DesktopApp<InMemoryStore>,
    done: impl Fn(&DesktopApp<InMemoryStore>) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.tick_background();
        if done(app) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out, last error = {:?}",
            app.last_error
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn resume_all_starts_high_priority_first_and_advances_overflow_on_completion() {
    // Source-less records let us drive each terminal event without network I/O.
    let mut service = AppService::new(InMemoryStore::new());
    assert!(service.set_max_concurrent(1));
    let low = service
        .add_download("low", DownloadKind::Http)
        .expect("add");
    let high = service
        .add_download("high", DownloadKind::Http)
        .expect("add");
    service.set_priority(low, Priority::Low).expect("priority");
    service
        .set_priority(high, Priority::High)
        .expect("priority");
    let mut app = DesktopApp::new(service);
    app.pause_all_active();
    app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
    assert_eq!(
        app.service.list_downloads()[0].status(),
        DownloadStatus::Queued
    );
    assert!(app.service.list_downloads()[1].is_active());
    assert!(app.last_error.is_none());
    app.event_tx
        .try_send(TransferEvent::Completed {
            id: high,
            final_path: PathBuf::from("high"),
            http_file_identity: None,
            bytes_total: 12,
            downloaded_delta: 12,
        })
        .expect("completion");
    assert!(app.tick_background());
    assert!(app.service.list_downloads()[0].is_active());
    assert_eq!(app.snapshot().counts.completed, 1);
}

fn pausing_torrent(worker_result: Result<(), String>) -> DesktopApp<InMemoryStore> {
    let mut service = AppService::new(InMemoryStore::new());
    assert!(service.set_max_concurrent(1));
    service
        .add_download("low", DownloadKind::Http)
        .expect("add");
    let high = service
        .add_download("high", DownloadKind::Torrent)
        .expect("add");
    service
        .set_priority(high, Priority::High)
        .expect("priority");
    service.start_download(high).expect("start");
    let mut app = DesktopApp::new(service);
    let (tx, mut rx) = watch::channel(false);
    let task = app.runtime.as_ref().expect("runtime").spawn(async move {
        rx.changed().await.map_err(|err| err.to_string())?;
        worker_result
    });
    app.active_cancels.insert(high, tx);
    app.torrent_workers.insert(
        high,
        TorrentWorker {
            task,
            action: TorrentAction::Transfer,
        },
    );
    app.pause_all_active();
    app
}

#[test]
fn resume_all_respects_priority_while_a_torrent_worker_is_pausing() {
    let mut app = pausing_torrent(Ok(()));
    let high = app.service.list_downloads()[1].id();
    app.resume_all_paused();
    app.start_task(high);
    assert_eq!(app.snapshot().counts.queued, 2);
    assert!(app.pending_manual_starts.is_empty());
    tick_until(&mut app, |app| !app.torrent_workers.contains_key(&high));
    let downloads = app.service.list_downloads();
    assert_eq!(downloads[0].status(), DownloadStatus::Queued);
    assert!(downloads[1].is_active());
}

#[test]
fn resume_all_failed_torrent_removal_cancels_the_queued_restart() {
    let mut app = pausing_torrent(Err("pause failed".to_owned()));
    let high = app.service.list_downloads()[1].id();
    app.resume_all_paused();
    app.remove_download(high, false);
    app.resume_all_paused();
    tick_until(&mut app, |app| !app.torrent_workers.contains_key(&high));
    let downloads = app.service.list_downloads();
    assert!(downloads[0].is_active());
    assert_eq!(downloads[1].status(), DownloadStatus::Paused);
    assert_eq!(app.last_error.as_deref(), Some("pause failed"));
}

fn pausing_http() -> (DesktopApp<InMemoryStore>, DownloadId) {
    let mut service = AppService::new(InMemoryStore::new());
    assert!(service.set_max_concurrent(1));
    let id = service
        .add_download("first", DownloadKind::Http)
        .expect("add");
    service
        .start_download_in_dir(id, &std::env::temp_dir())
        .expect("start");
    let mut app = DesktopApp::new(service);
    let (tx, rx) = watch::channel(false);
    app.active_cancels.insert(id, tx);
    app.pause_all_active();
    assert!(*rx.borrow());
    (app, id)
}

#[test]
fn manual_restart_does_not_repeat_an_http_download_that_completed_during_pause() {
    let (mut app, id) = pausing_http();
    app.start_task(id);
    assert!(app.pending_manual_starts.contains(&id));
    app.event_tx
        .try_send(TransferEvent::Completed {
            id,
            final_path: PathBuf::from("first"),
            http_file_identity: None,
            bytes_total: 21,
            downloaded_delta: 7,
        })
        .expect("completion before cancellation took effect");

    assert!(app.tick_background());
    let dl = &app.service.list_downloads()[0];
    assert_eq!(dl.status(), DownloadStatus::Completed);
    assert_eq!(dl.bytes_done(), 21);
    assert_eq!(app.service.quota().http_down_bytes, 7);
    assert!(!app.cancelling_http.contains(&id));
    assert!(!app.pending_manual_starts.contains(&id));
    assert!(app.last_error.is_none());
}

#[test]
fn resume_all_keeps_the_http_restart_when_the_draining_worker_fails() {
    assert_draining_http_restart(true);
}

#[test]
fn manual_start_keeps_the_http_restart_when_the_draining_worker_fails() {
    assert_draining_http_restart(false);
}

fn assert_draining_http_restart(resume_all: bool) {
    for blocked in [false, true] {
        let (mut app, id) = pausing_http();
        app.update_quota_policy(blocked.then_some(7), true);
        if resume_all {
            app.resume_all_paused();
            assert_eq!(app.snapshot().counts.queued, 1);
        } else {
            app.start_task(id);
            assert!(app.pending_manual_starts.contains(&id));
        }
        app.event_tx
            .try_send(TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 7,
                bytes_total: Some(80),
                speed_bytes_per_sec: 100,
                downloaded_delta: 7,
                is_checking: false,
            }))
            .expect("progress before failed flush");
        app.event_tx
            .try_send(TransferEvent::Failed {
                id,
                error: String::from("stream interrupted"),
                downloaded_delta: 0,
            })
            .expect("failure before cancellation took effect");

        assert!(app.tick_background());
        assert!(!app.cancelling_http.contains(&id));
        assert!(!app.pending_manual_starts.contains(&id));
        assert_eq!(app.service.quota().http_down_bytes, 7);
        let message = app.snapshot().last_error.expect("draining worker failure");
        assert_eq!(message.matches("stream interrupted").count(), 1);
        assert_eq!(message.contains("Monthly quota reached"), blocked);
        let dl = &app.service.list_downloads()[0];
        assert_eq!(dl.bytes_done(), 0);
        if blocked {
            assert_eq!(dl.status(), DownloadStatus::Paused);
        } else {
            assert!(dl.is_active());
        }
    }
}

#[test]
fn draining_http_failure_reports_once_and_preserves_the_paused_or_queued_checkpoint() {
    for requeue in [false, true] {
        let (mut app, id) = pausing_http();
        if requeue {
            let busy = app
                .service
                .add_download("busy", DownloadKind::Http)
                .expect("add");
            app.service
                .start_download(busy)
                .expect("fill the only slot");
            app.resume_all_paused();
            assert_eq!(app.snapshot().counts.queued, 1);
        }
        let checkpoint = app.service.list_downloads()[0].clone();
        let failure = TransferEvent::Failed {
            id,
            error: String::from("failed to flush HTTP partial"),
            downloaded_delta: 0,
        };
        app.event_tx
            .try_send(failure.clone())
            .expect("failed flush");
        assert!(app.tick_background());
        assert_eq!(app.service.list_downloads()[0], checkpoint);
        assert_eq!(
            app.snapshot().last_error.as_deref(),
            Some("failed to flush HTTP partial")
        );

        app.handle_ipc_json(r#"{"cmd":"get_state"}"#);
        app.event_tx.try_send(failure).expect("duplicate failure");
        assert!(!app.drain_transfer_events());
        assert_eq!(app.service.list_downloads()[0], checkpoint);
        assert!(app.last_error.is_none());
    }
}

#[test]
fn resume_all_waits_for_http_flush_and_preserves_progress_metadata_and_usage() {
    let (mut app, id) = pausing_http();
    app.resume_all_paused();
    app.resume_all_paused();
    assert_eq!(app.snapshot().counts.queued, 1);
    assert!(matches!(
        app.event_loop_control_flow(),
        ControlFlow::WaitUntil(_)
    ));
    let meta = HttpResumeMeta {
        etag: Some(String::from("\"v1\"")),
        expected_total: Some(80),
        ..HttpResumeMeta::default()
    };
    app.event_tx
        .try_send(TransferEvent::Progress(TransferProgress {
            id,
            bytes_done: 14,
            bytes_total: Some(80),
            speed_bytes_per_sec: 100,
            downloaded_delta: 4,
            is_checking: false,
        }))
        .expect("progress queued before cancellation");
    assert!(app.tick_background());
    assert_eq!(app.snapshot().counts.queued, 1);
    assert_eq!(app.service.list_downloads()[0].speed_bytes_per_sec(), 0);
    app.event_tx
        .try_send(TransferEvent::Paused {
            id,
            bytes_done: 21,
            resume_meta: meta.clone(),
            downloaded_delta: 7,
        })
        .expect("pause acknowledgement");
    assert!(app.tick_background());
    let dl = &app.service.list_downloads()[0];
    assert!(dl.is_active());
    assert_eq!(dl.bytes_done(), 21);
    assert_eq!(app.resume_meta.get(&id), Some(&meta));
    assert_eq!(app.service.quota().total_bytes(), 11);
}

#[test]
fn manual_restart_waits_for_http_flush_and_rechecks_quota() {
    for blocked in [false, true] {
        let (mut app, id) = pausing_http();
        app.update_quota_policy(blocked.then_some(7), true);
        app.start_task(id);
        assert_eq!(app.snapshot().counts.paused, 1);
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 7,
                resume_meta: HttpResumeMeta::default(),
                downloaded_delta: 7,
            })
            .expect("acknowledgement");
        assert!(app.tick_background());
        assert_eq!(app.service.list_downloads()[0].is_active(), !blocked);
        assert_eq!(app.service.quota().total_bytes(), 7);
    }
}

#[test]
fn resume_all_rechecks_queue_after_a_stopped_or_removed_worker_acknowledges_pause() {
    for remove in [false, true] {
        let (mut app, id) = pausing_http();
        let next = app
            .service
            .add_download("next", DownloadKind::Http)
            .expect("add");
        app.resume_all_paused();
        assert_eq!(app.snapshot().counts.active, 0);
        if remove {
            app.remove_download(id, false);
        } else {
            app.stop_one(id);
        }
        app.event_tx
            .try_send(TransferEvent::Paused {
                id,
                bytes_done: 21,
                resume_meta: HttpResumeMeta::default(),
                downloaded_delta: 7,
            })
            .expect("stale acknowledgement");
        assert!(app.tick_background());
        let downloads = app.service.list_downloads();
        assert!(downloads.iter().any(|d| d.id() == next && d.is_active()));
        assert_eq!(
            downloads
                .iter()
                .find(|d| d.id() == id)
                .map(Download::status),
            (!remove).then_some(DownloadStatus::Stopped)
        );
        assert!(!app.resume_meta.contains_key(&id));
    }
}

#[test]
fn resume_all_starts_http_while_a_seeder_delays_torrent_settings() {
    let (mut app, _, dir) = offline_torrent("resume-stale", true, true);
    tick_until(&mut app, |app| app.snapshot().counts.seeding == 1);
    assert!(app.service.set_max_concurrent(1));
    let torrent = app
        .service
        .add_download("waiting", DownloadKind::Torrent)
        .expect("add");
    let http = app
        .service
        .add_download("ready", DownloadKind::Http)
        .expect("add");
    app.service.pause_download(torrent).expect("pause");
    app.service.pause_download(http).expect("pause");
    app.apply_connection_config(app.service.connection_config());
    assert!(app.torrent_adapter_stale);
    app.resume_all_paused();
    assert!(
        app.service
            .list_downloads()
            .iter()
            .any(|d| d.id() == http && d.is_active())
    );
    assert_eq!(app.snapshot().counts.queued, 1);
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_rate_floor_cancelled_during_init_exits_without_failing_a_resume() {
    let (mut app, id, dir) = offline_torrent_session("rate-init", false, false);
    app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
    assert_eq!(app.snapshot().counts.paused, 1);
    // An already-seen cancellation lets initialization win the first select,
    // just as if the edit landed between polling cancellation and startup.
    let (_tx, cancel) = watch::channel(true);
    let handle = app.runtime.as_ref().expect("runtime").handle().clone();
    app.spawn_torrent_worker(
        id,
        String::from("fixture.torrent"),
        String::from("fixture"),
        dir.clone(),
        cancel,
        app.event_tx.clone(),
        &handle,
    );
    app.pending_manual_starts.insert(id);
    app.last_error = None;
    app.finish_torrent_worker(id);
    assert!(app.pending_manual_starts.contains(&id));
    assert!(app.last_error.is_none());
    assert!(!app.torrent_adapter.get().expect("adapter").is_managed(id));
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_rate_floor_pauses_live_and_accepts_exact_download_boundary_with_uploads_off() {
    let (mut app, id, dir) = offline_torrent("rate-download", false, false);
    app.set_global_upload_limit(RateLimit::bytes_per_sec(1));
    assert!(app.active_cancels.contains_key(&id));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_383));
    assert!(!app.active_cancels.contains_key(&id));
    tick_until(&mut app, |app| !app.has_active_transfers());
    assert_eq!(app.snapshot().counts.paused, 1);
    app.handle_ipc_json(r#"{"cmd":"set_rate_limit","bytes_per_sec":16384}"#);
    app.start_task(id);
    assert!(app.active_cancels.contains_key(&id));
    assert!(app.last_error.is_none());
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_rate_floor_blocks_live_uploads_only_below_the_boundary() {
    let (mut app, id, dir) = offline_torrent("rate-upload", false, true);
    app.set_global_upload_limit(RateLimit::bytes_per_sec(16_384));
    assert!(app.active_cancels.contains_key(&id));
    assert_eq!(app.snapshot().upload_limit_bps, Some(16_384));
    app.set_global_upload_limit(RateLimit::bytes_per_sec(16_383));
    tick_until(&mut app, |app| !app.has_active_transfers());
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("upload"))
    );
    app.handle_ipc_json(r#"{"cmd":"set_upload_limit","bytes_per_sec":16384}"#);
    app.start_task(id);
    assert!(app.active_cancels.contains_key(&id));
    assert!(app.last_error.is_none());
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_rate_floor_blocks_enabled_uploads_and_stops_seeding_without_changing_completion() {
    let (mut app, _, dir) = offline_torrent("rate-seed", true, true);
    tick_until(&mut app, |app| app.snapshot().counts.seeding == 1);
    app.set_global_rate_limit(RateLimit::bytes_per_sec(1));
    assert_eq!(app.snapshot().counts.seeding, 1);
    app.set_global_upload_limit(RateLimit::bytes_per_sec(16_383));
    assert_eq!(app.snapshot().counts.seeding, 0);
    tick_until(&mut app, |app| !app.has_active_transfers());
    assert_eq!(app.snapshot().counts.completed, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("upload") && e.contains("16 KiB/s"))
    );
    app.set_global_rate_limit(RateLimit::unlimited());
    let id = app
        .service
        .add_torrent_file_download(&dir.join("new.torrent"))
        .expect("torrent");
    app.start_task(id);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(!app.has_active_transfers());
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_policy_change_retires_session_after_pause_even_during_http() {
    let (mut app, id, dir) = offline_torrent("mixed", false, false);
    let http = app
        .service
        .add_http_download("http://127.0.0.1/file", None)
        .expect("http");
    app.service.start_download(http).expect("start");
    let (tx, rx) = watch::channel(false);
    app.active_cancels.insert(http, tx);
    let old = Arc::clone(&app.torrent_adapter);
    app.apply_network_policy(
        false,
        String::new(),
        Some(String::from("socks5h://127.0.0.1:1080")),
        true,
    );
    assert!(app.torrent_adapter_stale);
    assert!(Arc::ptr_eq(&old, &app.torrent_adapter));
    app.pause_one(id);
    tick_until(&mut app, |app| !app.torrent_adapter_stale);
    assert!(!Arc::ptr_eq(&old, &app.torrent_adapter));
    assert!(!*rx.borrow());
    app.event_tx
        .try_send(TransferEvent::Paused {
            id: http,
            bytes_done: 0,
            downloaded_delta: 0,
            resume_meta: HttpResumeMeta::default(),
        })
        .expect("fake HTTP worker shutdown");
    app.shutdown();
    drop(old);
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_removal_during_policy_change_uses_original_managed_files() {
    let (mut app, id, dir) = offline_torrent("remove", false, false);
    let sibling = dir.join("ShowSeason1");
    std::fs::create_dir(&sibling).expect("directory with same name");
    std::fs::write(sibling.join("keep"), b"unrelated").expect("unrelated file");
    assert!(dir.join("episode1.mkv").exists());
    app.apply_connection_config(ConnectionConfig {
        listen_port: 0,
        ..ConnectionConfig::default()
    });
    app.remove_download(id, true);
    tick_until(&mut app, |app| app.service.list_downloads().is_empty());
    assert!(sibling.join("keep").exists());
    assert!(!dir.join("episode1.mkv").exists());
    assert!(!dir.join("episode2.mkv").exists());
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn torrent_completion_remains_cancellable_at_quota_without_recharging_disk_bytes() {
    let (mut app, id, dir) = offline_torrent("seed-quota", true, true);
    tick_until(&mut app, |app| app.snapshot().counts.completed == 1);
    assert!(app.has_active_transfers());
    assert_eq!(app.service.quota().total_bytes(), 0);
    let snapshot = app.snapshot();
    assert_eq!(snapshot.counts.seeding, 1);
    assert!(
        snapshot
            .downloads
            .iter()
            .find(|card| card.id == id.as_u64())
            .is_some_and(|card| card.is_seeding)
    );
    app.service.record_upload_bytes(DownloadKind::Torrent, 100);
    app.update_quota_policy(Some(100), true);
    tick_until(&mut app, |app| !app.has_active_transfers());
    assert!(!app.active_cancels.contains_key(&id));
    let snapshot = app.snapshot();
    assert_eq!(snapshot.counts.completed, 1);
    assert_eq!(snapshot.counts.seeding, 0);
    assert_eq!(snapshot.month_downloaded_bytes, 100);
    assert!(snapshot.downloads.iter().all(|card| !card.is_seeding));
    app.shutdown();
    drop(app);
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn completed_torrent_without_live_worker_is_not_exposed_as_seeding() {
    let mut service = AppService::new(InMemoryStore::new());
    let id = service
        .add_torrent_file_download(Path::new("fixture.torrent"))
        .expect("add torrent");
    assert!(service.apply_transfer_event(&TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: PathBuf::from("fixture"),
        bytes_total: 1,
        downloaded_delta: 1,
    }));

    let mut app = DesktopApp::new(service);
    app.handle_ipc_json(r#"{"cmd":"set_section","section":"completed"}"#);
    let completed = app.snapshot();
    assert_eq!(completed.counts.completed, 1);
    assert_eq!(completed.counts.seeding, 0);
    assert_eq!(completed.downloads.len(), 1);
    assert!(!completed.downloads[0].is_seeding);

    app.handle_ipc_json(r#"{"cmd":"set_section","section":"seeding"}"#);
    let seeding = app.snapshot();
    assert_eq!(seeding.counts.seeding, 0);
    assert!(seeding.downloads.is_empty());
    app.shutdown();
}

#[test]
fn failed_http_quota_at_limit_pauses_other_transfers_and_blocks_restarts() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.runtime = None;
    let id = app
        .service
        .add_http_download("http://127.0.0.1/one", None)
        .expect("add");
    let other = app
        .service
        .add_http_download("http://127.0.0.1/two", None)
        .expect("add");
    app.service.start_download(id).expect("start");
    app.service.start_download(other).expect("start");
    app.update_quota_policy(Some(40), true);
    app.event_tx
        .try_send(TransferEvent::Failed {
            id,
            error: String::from("stream interrupted"),
            downloaded_delta: 40,
        })
        .expect("queue failure");

    assert!(app.drain_transfer_events());
    assert_eq!(app.service.quota().http_down_bytes, 40);
    assert_eq!(
        app.service.list_downloads()[0].status(),
        DownloadStatus::Failed
    );
    assert_eq!(app.snapshot().counts.paused, 1);
    app.start_task(other);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|err| err.contains("quota"))
    );
}

#[test]
fn torrent_quota_blocks_manual_start_and_resume_all_at_exact_limit() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.runtime = None;
    let id = app
        .service
        .add_http_download("http://127.0.0.1/file", None)
        .expect("queued");
    let paused = app
        .service
        .add_torrent_file_download(Path::new("fixture.torrent"))
        .expect("torrent");
    app.service.pause_download(paused).expect("pause");
    app.update_quota_policy(Some(100), true);
    app.service.record_upload_bytes(DownloadKind::Torrent, 100);
    app.start_task(id);
    app.resume_all_paused();
    assert_eq!(app.snapshot().counts.queued, 1);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|err| err.contains("quota"))
    );
}

#[test]
fn torrent_payload_accounting_keeps_both_directions_and_resets_without_recharging() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    assert!(app.account_torrent_payload((100, 50)));
    assert!(!app.account_torrent_payload((100, 50)));
    assert!(app.account_torrent_payload((140, 65)));
    assert_eq!(app.service.quota().torrent_down_bytes, 140);
    assert_eq!(app.service.quota().torrent_up_bytes, 65);

    app.handle_ipc_json(r#"{"cmd":"reset_quota"}"#);
    assert_eq!(app.service.quota().total_bytes(), 0);
    assert!(!app.account_torrent_payload((140, 65)));
    assert!(app.account_torrent_payload((160, 75)));
    assert_eq!(app.service.quota().total_bytes(), 30);
    app.shutdown();
}

#[test]
fn torrent_shutdown_does_not_start_queued_transfers_when_draining_events() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.runtime = None;
    let id = app
        .service
        .add_http_download("http://127.0.0.1/one", None)
        .expect("add");
    app.service
        .add_http_download("http://127.0.0.1/two", None)
        .expect("queue");
    app.event_tx
        .try_send(TransferEvent::Completed {
            id,
            http_file_identity: None,
            final_path: "one".into(),
            bytes_total: 1,
            downloaded_delta: 1,
        })
        .expect("pending event");
    app.shutdown();
    assert_eq!(app.snapshot().counts.queued, 1);
    assert_eq!(app.snapshot().counts.completed, 1);
}

#[test]
fn desktop_app_restores_persisted_ui_preferences_on_startup() {
    let mut service = AppService::new(InMemoryStore::new());
    service.set_ui_preferences(UiPreferences {
        theme: String::from("light"),
        save_dir: Some(String::from("/tmp/biotorrent-custom")),
        auto_fetch_artwork: false,
        download_limit_bps: Some(1_048_576),
        upload_limit_bps: Some(262_144),
    });
    let app = DesktopApp::new(service);
    assert_eq!(app.theme, ThemeMode::Light);
    assert_eq!(app.save_dir, "/tmp/biotorrent-custom");
    assert!(!app.auto_fetch_artwork);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1_048_576));
    assert_eq!(app.torrent_controls.borrow().up, Some(262_144));
}

#[test]
fn enforce_schedule_at_pauses_limits_and_restores_user_limits() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(2_000_000));
    app.set_global_upload_limit(RateLimit::bytes_per_sec(800_000));

    // 09:00-12:00 limited to 500 KB/s down, 200 KB/s up.
    app.service.add_schedule(ScheduleRule {
        id: 0,
        name: String::from("Work"),
        enabled: true,
        weekdays_mask: ALL_WEEKDAYS,
        start: LocalTime::new(9, 0).expect("time"),
        end: LocalTime::new(12, 0).expect("time"),
        action: ScheduleAction::Limited {
            download_bps: Some(500_000),
            upload_bps: Some(200_000),
        },
    });
    // 19:00-22:00 paused.
    app.service.add_schedule(ScheduleRule {
        id: 0,
        name: String::from("Peak"),
        enabled: true,
        weekdays_mask: ALL_WEEKDAYS,
        start: LocalTime::new(19, 0).expect("time"),
        end: LocalTime::new(22, 0).expect("time"),
        action: ScheduleAction::Pause,
    });

    app.enforce_schedule_at(Weekday::Mon, LocalTime::new(10, 0).expect("time"));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(500_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(200_000));
    // Persisted user preferences must remain untouched.
    assert_eq!(
        app.service.ui_preferences().download_limit_bps,
        Some(2_000_000)
    );
    assert_eq!(app.service.ui_preferences().upload_limit_bps, Some(800_000));

    // Outside the Limited window, user limits are restored.
    app.enforce_schedule_at(Weekday::Mon, LocalTime::new(13, 0).expect("time"));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(2_000_000));
    assert_eq!(app.torrent_controls.borrow().up, Some(800_000));

    // During Pause window, active transfers are paused.
    let dl_id = app
        .service
        .add_http_download("https://example.com/sched.bin", None)
        .expect("add");
    app.service.start_download(dl_id).expect("start");
    let (tx, rx) = watch::channel(false);
    app.active_cancels.insert(dl_id, tx);
    app.enforce_schedule_at(Weekday::Mon, LocalTime::new(20, 0).expect("time"));
    assert!(app.active_cancels.is_empty());
    assert!(*rx.borrow());
}

#[test]
fn pause_all_pauses_active_and_queued_without_touching_finished_and_clears_telemetry() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let active_id = app
        .service
        .add_http_download("https://example.com/active.bin", None)
        .expect("add active");
    let queued_id = app
        .service
        .add_http_download("https://example.com/queued.bin", None)
        .expect("add queued");
    let completed_id = app
        .service
        .add_http_download("https://example.com/done.bin", None)
        .expect("add completed");

    app.service.start_download(active_id).expect("start active");
    app.service
        .start_download(completed_id)
        .expect("start completed");
    assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
        id: completed_id,
        http_file_identity: None,
        final_path: std::path::PathBuf::from("downloads/done.bin"),
        bytes_total: 1024,
        downloaded_delta: 0,
    }));

    app.torrent_telemetry.insert(active_id, (8, 4_096));
    app.torrent_telemetry.insert(queued_id, (2, 512));

    app.pause_all_active();

    let snap = app.snapshot();
    assert_eq!(snap.total_upload_bps, 0);
    assert_eq!(snap.total_peers, 0);

    let active_card = snap
        .downloads
        .iter()
        .find(|d| d.card.id == active_id.as_u64())
        .expect("active card");
    assert_eq!(active_card.card.status, "Paused");
    assert_eq!(active_card.card.speed_bps, 0);
    assert_eq!(active_card.card.upload_bps, 0);
    assert!(!active_card.is_seeding);

    let queued_card = snap
        .downloads
        .iter()
        .find(|d| d.card.id == queued_id.as_u64())
        .expect("queued card");
    assert_eq!(queued_card.card.status, "Paused");
    assert_eq!(queued_card.card.speed_bps, 0);
    assert_eq!(queued_card.card.upload_bps, 0);
    assert!(!queued_card.is_seeding);

    let completed_card = snap
        .downloads
        .iter()
        .find(|d| d.card.id == completed_id.as_u64())
        .expect("completed card");
    assert_eq!(completed_card.card.status, "Completed");
    assert_eq!(completed_card.card.speed_bps, 0);
    assert_eq!(completed_card.card.upload_bps, 0);
    assert!(!completed_card.is_seeding);
}

#[test]
fn completed_non_seeding_download_reports_zero_speeds_in_snapshot() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_http_download("https://example.com/finished.iso", None)
        .expect("add");
    app.service.start_download(id).expect("start");
    assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: std::path::PathBuf::from("downloads/finished.iso"),
        bytes_total: 2048,
        downloaded_delta: 0,
    }));
    // Simulate stale telemetry left behind on a non-seeding completed download.
    app.torrent_telemetry.insert(id, (12, 65_536));

    let snap = app.snapshot();
    assert_eq!(snap.total_upload_bps, 0);
    assert_eq!(snap.total_peers, 0);
    let card = snap
        .downloads
        .iter()
        .find(|d| d.card.id == id.as_u64())
        .expect("card");
    assert_eq!(card.card.status, "Completed");
    assert_eq!(card.card.speed_bps, 0);
    assert_eq!(card.card.upload_bps, 0);
    assert_eq!(card.card.peers, 0);
    assert!(!card.is_seeding);
}

#[test]
fn queue_advances_before_deferred_http_delete_without_removing_same_name_partial() {
    let (mut app, old, part) = pending_http_output("delete-queue");
    let dir = part.parent().expect("dir");
    app.save_dir = dir.to_string_lossy().into_owned();
    assert!(app.service.set_max_concurrent(1));
    std::fs::write(&part, b"partial").expect("old partial");

    // Source-free tasks acquire their own output paths without starting network workers.
    let first = app
        .service
        .add_download("first.bin", DownloadKind::Http)
        .expect("queue first");
    let high = app
        .service
        .add_download("test.bin", DownloadKind::Http)
        .expect("queue same name");
    app.service
        .set_priority(high, Priority::High)
        .expect("priority");
    let status = |app: &DesktopApp<InMemoryStore>, id| {
        app.service
            .list_downloads()
            .iter()
            .find(|dl| dl.id() == id)
            .map(Download::status)
    };

    app.remove_download(old, true);
    assert_eq!(status(&app, high), Some(DownloadStatus::Downloading));
    assert_eq!(status(&app, first), Some(DownloadStatus::Queued));
    assert_eq!(status(&app, old), Some(DownloadStatus::Paused));
    assert!(app.pending_http_deletes.contains(&old));
    assert!(part.exists());
    let new_part = app
        .service
        .list_downloads()
        .iter()
        .find(|dl| dl.id() == high)
        .and_then(Download::http_output)
        .expect("new partial")
        .to_path_buf();
    assert_eq!(new_part.parent(), Some(dir));
    assert_ne!(new_part, part);
    std::fs::write(&new_part, b"new").expect("new partial");

    let sidecar = part.with_extension("part.segs");
    std::fs::write(&sidecar, b"checkpoint").expect("last write");
    app.event_tx
        .try_send(TransferEvent::Paused {
            id: old,
            bytes_done: 7,
            downloaded_delta: 7,
            resume_meta: HttpResumeMeta::default(),
        })
        .expect("late cancellation acknowledgement");
    assert!(app.drain_transfer_events());
    assert_eq!(status(&app, old), None);
    assert!(!app.pending_http_deletes.contains(&old));
    assert!(!app.cancelling_http.contains(&old));
    assert!(!app.resume_meta.contains_key(&old));
    assert!(!part.exists() && !sidecar.exists());
    assert_eq!(std::fs::read(&new_part).expect("preserved"), b"new");
    assert_eq!(status(&app, high), Some(DownloadStatus::Downloading));
    assert_eq!(status(&app, first), Some(DownloadStatus::Queued));
    std::fs::remove_file(new_part).expect("cleanup");
    std::fs::remove_dir(dir).expect("empty directory");
}

fn occupied_http_queue() -> (
    DesktopApp<InMemoryStore>,
    DownloadId,
    DownloadId,
    watch::Receiver<bool>,
) {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    assert!(app.service.set_max_concurrent(1));
    let active = app
        .service
        .add_download("active", DownloadKind::Http)
        .expect("add");
    app.service.start_download(active).expect("start");
    let (tx, rx) = watch::channel(false);
    app.active_cancels.insert(active, tx);

    // Source-free entries exercise scheduling without spawning network workers.
    app.service
        .add_download("first", DownloadKind::Http)
        .expect("queue");
    let high = app
        .service
        .add_download("urgent", DownloadKind::Http)
        .expect("queue");
    app.service
        .set_priority(high, Priority::High)
        .expect("priority");
    (app, active, high, rx)
}

fn assert_queue_advanced(app: &mut DesktopApp<InMemoryStore>, old: DownloadId, high: DownloadId) {
    let counts = compute_counts(app.service.list_downloads());
    assert_eq!((counts.active, counts.queued), (1, 1));
    assert!(
        app.service
            .list_downloads()
            .iter()
            .any(|d| d.id() == high && d.is_active())
    );
    app.event_tx
        .try_send(TransferEvent::Paused {
            id: old,
            bytes_done: 0,
            downloaded_delta: 0,
            resume_meta: HttpResumeMeta::default(),
        })
        .expect("late cancellation acknowledgement");
    assert!(app.cancelling_http.contains(&old));
    assert!(app.drain_transfer_events());
    assert!(!app.cancelling_http.contains(&old));
    assert!(!app.resume_meta.contains_key(&old));
    assert_eq!(compute_counts(app.service.list_downloads()), counts);
}

#[test]
fn queue_advances_immediately_after_stop() {
    let (mut app, active, high, rx) = occupied_http_queue();
    app.apply_command(DesktopCommand::Stop {
        id: active.as_u64(),
    });
    assert!(*rx.borrow());
    assert_eq!(
        app.service.list_downloads()[0].status(),
        DownloadStatus::Stopped
    );
    assert_queue_advanced(&mut app, active, high);
}

#[test]
fn queue_advances_immediately_after_removal() {
    let (mut app, active, high, rx) = occupied_http_queue();
    app.apply_command(DesktopCommand::Remove {
        id: active.as_u64(),
        delete_files: false,
    });
    assert!(*rx.borrow());
    assert!(
        !app.service
            .list_downloads()
            .iter()
            .any(|d| d.id() == active)
    );
    assert_queue_advanced(&mut app, active, high);
}

#[test]
fn queue_stays_idle_when_stopping_or_removing_an_inactive_task() {
    let (mut app, active, _, _) = occupied_http_queue();
    app.pause_one(active);
    app.stop_one(active);
    assert_eq!(app.snapshot().counts.queued, 2);
    app.remove_download(active, false);
    assert_eq!(app.snapshot().counts.queued, 2);
}

#[test]
fn queue_respects_quota_after_stop() {
    let (mut app, active, _, _) = occupied_http_queue();
    app.update_quota_policy(Some(100), true);
    app.service.record_upload_bytes(DownloadKind::Torrent, 100);
    app.stop_one(active);
    assert_eq!(app.snapshot().counts.queued, 2);
}

#[test]
fn queue_stays_idle_after_removal_during_shutdown() {
    let (mut app, active, _, _) = occupied_http_queue();
    app.shutting_down = true;
    app.remove_download(active, false);
    assert_eq!(app.snapshot().counts.queued, 2);
}

#[test]
fn stop_one_rejects_checking_without_cancelling_worker() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let id = app
        .service
        .add_http_download("https://example.com/check.iso", None)
        .expect("add");
    app.service.start_download(id).expect("start");
    assert!(
        app.service
            .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 256,
                bytes_total: Some(1024),
                speed_bytes_per_sec: 0,
                downloaded_delta: 0,
                is_checking: true,
            }))
    );
    let (tx, rx) = watch::channel(false);
    app.active_cancels.insert(id, tx);

    app.stop_one(id);

    assert!(
        app.active_cancels.contains_key(&id),
        "stop_one must not cancel active worker while checking"
    );
    assert!(!*rx.borrow());
    assert!(app.last_error.is_some());
    let dl = app
        .service
        .list_downloads()
        .iter()
        .find(|d| d.id() == id)
        .expect("download");
    assert_eq!(dl.status(), DownloadStatus::Checking);
}

pub(super) fn mixed_rate_fixture() -> (
    DesktopApp<InMemoryStore>,
    DownloadId,
    DownloadId,
    DownloadId,
) {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    // Keep the workers pending so only the desktop's allocation decisions run.
    app.runtime = Some(
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime"),
    );
    let torrent = app
        .service
        .add_torrent_file_download(Path::new("mixed.torrent"))
        .expect("torrent");
    let first = app
        .service
        .add_http_download("http://127.0.0.1/first", None)
        .expect("first");
    let second = app
        .service
        .add_http_download("http://127.0.0.1/second", None)
        .expect("second");
    (app, torrent, first, second)
}

#[test]
fn lifecycle_mixed_quota_pauses_http_and_torrent_at_the_last_payload_byte() {
    for totals in [(40, 20), (39, 21)] {
        let (mut app, torrent, http, _) = mixed_rate_fixture();
        app.apply_connection_config(ConnectionConfig {
            allow_upload_and_seeding: true,
            ..ConnectionConfig::default()
        });
        assert!(app.service.set_max_concurrent(2));
        app.update_quota_policy(Some(100), true);
        app.start_task(torrent);
        app.start_task(http);
        let torrent_cancel = app.active_cancels[&torrent].subscribe();
        let http_cancel = app.active_cancels[&http].subscribe();
        assert!(app.account_torrent_payload((39, 20)));
        app.event_tx
            .try_send(TransferEvent::Progress(TransferProgress {
                id: http,
                bytes_done: 40,
                bytes_total: Some(1024),
                speed_bytes_per_sec: 40,
                downloaded_delta: 40,
                is_checking: false,
            }))
            .expect("HTTP progress");
        assert!(app.tick_background());
        let state = app.snapshot();
        assert_eq!(state.month_downloaded_bytes, 99);
        assert_eq!((state.counts.active, state.counts.queued), (2, 1));
        assert!(!*torrent_cancel.borrow() && !*http_cancel.borrow());

        // Either direction can cross the quota even if HTTP has gone quiet.
        assert!(app.account_torrent_payload(totals));
        app.telemetry_tx
            .try_send((torrent, 1, 1, vec![]))
            .expect("torrent telemetry");
        assert!(app.tick_background());
        assert!(*torrent_cancel.borrow() && *http_cancel.borrow());
        assert_eq!(app.snapshot().counts.paused, 3);
        let quota = app.service.quota();
        assert_eq!(quota.http_down_bytes, 40);
        assert_eq!((quota.torrent_down_bytes, quota.torrent_up_bytes), totals);
        app.handle_ipc_json(r#"{"cmd":"resume_all"}"#);
        assert_eq!(app.snapshot().counts.paused, 3);
        assert!(
            app.last_error
                .as_deref()
                .is_some_and(|e| e.contains("quota"))
        );
        app.handle_ipc_json(r#"{"cmd":"reset_quota"}"#);
        assert!(!app.account_torrent_payload(totals));
        assert_eq!(app.snapshot().month_downloaded_bytes, 0);
    }
}

#[test]
fn global_download_limit_reserves_a_torrent_block_and_rebalances_http_independently() {
    let (mut app, torrent, first, second) = mixed_rate_fixture();
    app.set_global_rate_limit(RateLimit::bytes_per_sec(24 * 1024));
    app.start_task(first);
    app.start_task(second);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(12 * 1024));
    app.start_task(torrent);
    assert_eq!(app.active_cancels.len(), 3);
    assert_eq!(app.torrent_controls.borrow().down, Some(16 * 1024));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(4 * 1024));
    assert_eq!(app.snapshot().rate_limit_bps, Some(24 * 1024));

    app.set_global_rate_limit(RateLimit::bytes_per_sec(20 * 1024 + 1));
    assert_eq!(app.torrent_controls.borrow().down, Some(16 * 1024));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(2 * 1024));
    app.pause_one(second);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(4 * 1024 + 1));
    app.set_global_rate_limit(RateLimit::unlimited());
    assert_eq!(*app.rate_limit_tx.borrow(), None);
    assert_eq!(app.torrent_controls.borrow().down, None);
    app.set_global_rate_limit(RateLimit::bytes_per_sec(24 * 1024));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(8 * 1024));
    app.pause_one(torrent);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(24 * 1024));
}

#[test]
fn global_download_limit_pauses_a_torrent_if_http_would_receive_zero() {
    let (mut app, torrent, first, _) = mixed_rate_fixture();
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
    app.start_task(torrent);
    assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
    assert!(app.active_cancels.contains_key(&torrent));
    app.start_task(first);
    assert!(app.active_cancels.contains_key(&first));
    assert!(!app.active_cancels.contains_key(&torrent));
    assert_eq!(app.snapshot().counts.paused, 1);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(16_384));
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("16 KiB/s") && e.contains("HTTP"))
    );
}

#[test]
fn global_download_limit_needs_one_byte_per_http_task_beside_the_torrent_session() {
    let (mut app, torrent, first, second) = mixed_rate_fixture();
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_386));
    app.start_task(first);
    app.start_task(second);
    app.start_task(torrent);
    assert_eq!(app.active_cancels.len(), 3);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1));
    assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_385));
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(!app.active_cancels.contains_key(&torrent));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(8192));
    assert_eq!(
        app.service.ui_preferences().download_limit_bps,
        Some(16_385)
    );
}

#[test]
fn global_download_limit_pauses_all_torrents_sharing_one_session() {
    let (mut app, torrent, http, _) = mixed_rate_fixture();
    let other = app
        .service
        .add_torrent_file_download(Path::new("other.torrent"))
        .expect("other torrent");
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_385));
    for id in [http, torrent, other] {
        app.start_task(id);
    }
    assert_eq!(app.active_cancels.len(), 3);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(1));
    assert_eq!(app.torrent_controls.borrow().down, Some(16_384));

    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
    assert_eq!(app.snapshot().counts.paused, 2);
    assert_eq!(app.active_cancels.len(), 1);
    assert!(app.active_cancels.contains_key(&http));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(16_384));
}

#[test]
fn global_download_limit_blocks_mixed_torrent_starts_until_http_pauses() {
    let (mut app, torrent, first, _) = mixed_rate_fixture();
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
    app.start_task(first);
    app.start_task(torrent);
    assert_eq!(app.snapshot().counts.paused, 1);
    assert!(app.torrent_workers.is_empty());
    assert_eq!(*app.rate_limit_tx.borrow(), Some(16_384));
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("16 KiB/s") && e.contains("HTTP"))
    );
    app.pause_one(first);
    app.start_task(torrent);
    assert!(app.active_cancels.contains_key(&torrent));
    assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
}

#[test]
fn global_download_limit_failed_http_setup_keeps_a_running_torrent() {
    let (mut app, torrent, first, _) = mixed_rate_fixture();
    // A torrent-only proxy prevents HTTP client setup before it can claim a share.
    app.apply_network_policy(
        false,
        String::new(),
        Some(String::from("socks5://127.0.0.1:1080")),
        true,
    );
    app.set_global_rate_limit(RateLimit::bytes_per_sec(16_384));
    app.start_task(torrent);
    app.start_task(first);
    assert!(
        app.last_error
            .as_deref()
            .is_some_and(|e| e.contains("proxy"))
    );
    assert_eq!(app.active_cancels.len(), 1);
    assert!(app.active_cancels.contains_key(&torrent));
    assert_eq!(app.torrent_controls.borrow().down, Some(16_384));
}

#[test]
fn global_download_limit_counts_one_torrent_session_and_reclaims_ended_shares() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let http = app
        .service
        .add_http_download("http://127.0.0.1/one", None)
        .expect("HTTP");
    let other = app
        .service
        .add_http_download("http://127.0.0.1/two", None)
        .expect("HTTP");
    let first = app
        .service
        .add_torrent_file_download(Path::new("a.torrent"))
        .expect("torrent");
    let last = app
        .service
        .add_torrent_file_download(Path::new("b.torrent"))
        .expect("torrent");
    assert!(app.service.set_max_concurrent(4));
    for id in [http, other, first, last] {
        app.service.start_download(id).expect("start");
        app.active_cancels.insert(id, watch::channel(false).0);
    }
    app.set_global_rate_limit(RateLimit::bytes_per_sec(90_001));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(30_000));
    assert_eq!(app.torrent_controls.borrow().down, Some(30_000));
    app.pause_one(other);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(45_000));

    // Keep the completed torrent's cancel handle to simulate live seeding.
    assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
        id: first,
        final_path: "a".into(),
        http_file_identity: None,
        bytes_total: 1,
        downloaded_delta: 0,
    }));
    app.event_tx
        .try_send(TransferEvent::Failed {
            id: last,
            error: "fixture failure".into(),
            downloaded_delta: 0,
        })
        .expect("event");
    app.tick_background();
    assert_eq!(*app.rate_limit_tx.borrow(), Some(90_001));
    assert_eq!(app.snapshot().rate_limit_bps, Some(90_001));
}

#[test]
fn global_download_limit_paces_two_concurrent_http_workers_together() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    let listener = app
        .runtime
        .as_ref()
        .expect("runtime")
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind");
    let dir = std::env::temp_dir().join(format!("biotorrent-rate-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("fresh fixture");
    app.save_dir = dir.to_string_lossy().into_owned();
    app.auto_fetch_artwork = false;
    app.handle_ipc_json(r#"{"cmd":"set_max_concurrent","max":2}"#);
    app.handle_ipc_json(r#"{"cmd":"set_rate_limit","bytes_per_sec":262144}"#);

    let runtime = app.runtime.as_ref().expect("runtime");
    let addr = listener.local_addr().expect("address");
    let server = runtime.spawn(async move {
        let payload = vec![0xAB; 128 * 1024];
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = [0; 4096];
            assert!(socket.read(&mut request).await.expect("request") > 0);
            socket.write_all(header.as_bytes()).await.expect("header");
            socket.write_all(&payload).await.expect("payload");
        }
    });

    let start = Instant::now();
    app.submit_download(&format!("http://{addr}/one.bin"), "http");
    app.submit_download(&format!("http://{addr}/two.bin"), "http");
    assert_eq!(app.snapshot().counts.active, 2);
    assert_eq!(app.snapshot().rate_limit_bps, Some(256 * 1024));
    assert_eq!(*app.rate_limit_tx.borrow(), Some(128 * 1024));
    tick_until(&mut app, |app| !app.has_active_transfers());
    let elapsed = start.elapsed();
    assert_eq!(app.snapshot().counts.completed, 2);
    assert_eq!(*app.rate_limit_tx.borrow(), Some(256 * 1024));
    app.runtime
        .as_ref()
        .expect("runtime")
        .block_on(server)
        .expect("server");
    assert_eq!(app.service.quota().http_down_bytes, 256 * 1024);
    app.shutdown();
    std::fs::remove_dir_all(dir).expect("cleanup");
    // 256 KiB combined at 256 KiB/s should take about a second.
    assert!(elapsed >= Duration::from_millis(800), "elapsed {elapsed:?}");
}

#[test]
fn durable_torrent_copy_survives_external_delete_and_cleans_up_on_removal() {
    use crate::adapters::persistence::SqliteStore;

    let dir = crate::test_support::TestDir::new("durable-torrent");
    let data_dir = dir.join("profile");
    let db_path = data_dir.join("biotorrent.db");
    let external = dir.join("show.torrent");
    std::fs::create_dir_all(&data_dir).expect("mkdir");
    std::fs::write(
        &external,
        make_synthetic_multifile_torrent("MyShow", &[("ep1.mkv", 1024), ("ep2.mkv", 2048)]),
    )
    .expect("write torrent");

    let (id, managed_path) = {
        let service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let mut app = DesktopApp::new(service);
        app.auto_fetch_artwork = false;
        app.runtime = None;
        app.os_paths.data_dir = data_dir.clone();
        app.open_torrent_preview(&external);
        app.confirm_pending_torrent(&[1]);
        let dl = &app.service.list_downloads()[0];
        let managed = PathBuf::from(dl.source_url().expect("managed source"));
        assert!(drops::is_managed_import_path(&data_dir, &managed));
        assert_ne!(managed, external);
        assert!(managed.exists());
        (dl.id(), managed)
    };

    // Remove the user's original external .torrent file before restarting.
    std::fs::remove_file(&external).expect("delete external torrent");
    assert!(!external.exists());

    let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    let mut app = DesktopApp::new(reopened);
    app.auto_fetch_artwork = false;
    app.runtime = None;
    app.os_paths.data_dir = data_dir.clone();
    let files = app.torrent_files.get(&id).expect("restored file list");
    assert_eq!(files.len(), 2);
    assert!(!files[0].selected);
    assert!(files[1].selected);
    assert_eq!(files[1].length_bytes, 2048);

    // Removing the task cleans up the managed copy.
    app.remove_download(id, false);
    assert!(!managed_path.exists());
    assert!(app.service.list_downloads().is_empty());
}

#[test]
fn magnet_resolved_metadata_persists_and_restores_file_list_offline() {
    use crate::adapters::persistence::SqliteStore;

    let dir = crate::test_support::TestDir::new("magnet-meta");
    let data_dir = dir.join("profile");
    let db_path = data_dir.join("biotorrent.db");
    std::fs::create_dir_all(&data_dir).expect("mkdir");
    let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";

    let id = {
        let service = AppService::new(SqliteStore::open(&db_path).expect("open db"));
        let mut app = DesktopApp::new(service);
        app.auto_fetch_artwork = false;
        app.runtime = None;
        app.os_paths.data_dir = data_dir.clone();
        let id = app.service.add_magnet_download(magnet).expect("add magnet");
        let entries = vec![
            TorrentFileEntry {
                index: 0,
                relative_path: String::from("part1.bin"),
                length_bytes: 512,
                selected: true,
            },
            TorrentFileEntry {
                index: 1,
                relative_path: String::from("part2.bin"),
                length_bytes: 1536,
                selected: true,
            },
        ];
        app.resolved_meta_tx
            .try_send((id, String::from("Resolved Archive"), entries))
            .expect("send resolved meta");
        assert!(app.drain_transfer_events());
        let dl = &app.service.list_downloads()[0];
        assert_eq!(dl.name(), "Resolved Archive");
        assert_eq!(dl.bytes_total(), Some(2048));
        assert_eq!(app.snapshot().downloads[0].files.len(), 2);

        app.toggle_torrent_file(id, 0, false);
        assert!(!app.torrent_files.get(&id).expect("files")[0].selected);
        id
    };

    let reopened = AppService::new(SqliteStore::open(&db_path).expect("reopen db"));
    let app = DesktopApp::new(reopened);
    let dl = &app.service.list_downloads()[0];
    assert_eq!(dl.name(), "Resolved Archive");
    let files = app.torrent_files.get(&id).expect("restored magnet files");
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].relative_path, "part1.bin");
    assert!(!files[0].selected);
    assert_eq!(files[1].relative_path, "part2.bin");
    assert!(files[1].selected);
}

#[test]
fn confirm_pending_torrent_preserves_preview_on_unreadable_source_and_empty_selection() {
    let dir = crate::test_support::TestDir::new("torrent-edge");
    let data_dir = dir.join("profile");
    let external = dir.join("missing.torrent");
    std::fs::create_dir_all(&data_dir).expect("mkdir");
    std::fs::write(
        &external,
        make_synthetic_multifile_torrent("Edge", &[("a.bin", 64)]),
    )
    .expect("write");

    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.runtime = None;
    app.os_paths.data_dir = data_dir.clone();
    app.open_torrent_preview(&external);
    app.confirm_pending_torrent(&[]);
    assert!(app.pending_torrent.is_some());
    assert!(app.last_error.is_some());

    std::fs::remove_file(&external).expect("delete before confirm");
    app.confirm_pending_torrent(&[0]);
    assert!(app.pending_torrent.is_some());
    assert!(app.last_error.is_some());
    assert!(app.service.list_downloads().is_empty());
    assert!(!data_dir.join("torrent-imports").exists());
}

#[test]
fn resolved_metadata_for_removed_torrent_is_ignored() {
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.runtime = None;
    app.resolved_meta_tx
        .try_send((
            DownloadId::new(999),
            String::from("Ghost"),
            vec![TorrentFileEntry {
                index: 0,
                relative_path: String::from("ghost.bin"),
                length_bytes: 10,
                selected: true,
            }],
        ))
        .expect("send stale");
    assert!(!app.drain_transfer_events());
    assert!(app.torrent_files.is_empty());
    assert!(app.service.list_downloads().is_empty());
}

#[test]
fn confirm_pending_torrent_reuses_managed_copy_and_preserves_shared_copy() {
    let dir = crate::test_support::TestDir::new("torrent-reuse");
    let data_dir = dir.join("profile");
    let external = dir.join("shared.torrent");
    std::fs::create_dir_all(&data_dir).expect("mkdir");
    std::fs::write(
        &external,
        make_synthetic_multifile_torrent("Shared", &[("a.bin", 64)]),
    )
    .expect("write");

    let managed = drops::copy_external_torrent_to_managed(&data_dir, &external).expect("stage");
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.runtime = None;
    app.os_paths.data_dir = data_dir.clone();
    app.save_dir = dir.path().to_string_lossy().into_owned();

    // Confirming an already-managed path reuses it without duplicating.
    app.open_torrent_preview(&managed);
    app.confirm_pending_torrent(&[0]);
    assert_eq!(app.service.list_downloads().len(), 1);
    assert_eq!(
        app.service.list_downloads()[0].source_url(),
        managed.to_str()
    );
    let id1 = app.service.list_downloads()[0].id();
    let imports: Vec<_> = std::fs::read_dir(data_dir.join("torrent-imports"))
        .expect("read imports")
        .collect();
    assert_eq!(imports.len(), 1);

    // Removing one task while another still references the same managed file keeps it.
    let id2 = app
        .service
        .add_torrent_file_download_with_name(&managed, Some("Shared Duplicate"))
        .expect("add second");
    app.remove_download(id1, false);
    assert!(managed.is_file());
    app.remove_download(id2, false);
    assert!(!managed.exists());

    // When created_copy == true and store.save fails, the newly created copy is cleaned up.
    let mut failing_app = DesktopApp::new(AppService::new(
        crate::test_support::FakeStore::failing_save("disk full"),
    ));
    failing_app.auto_fetch_artwork = false;
    failing_app.runtime = None;
    failing_app.os_paths.data_dir = data_dir.clone();
    failing_app.open_torrent_preview(&external);
    failing_app.confirm_pending_torrent(&[0]);
    assert!(failing_app.pending_torrent.is_some());
    assert!(
        failing_app
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("disk full"))
    );
    let remaining: Vec<_> = std::fs::read_dir(data_dir.join("torrent-imports"))
        .expect("read imports")
        .collect();
    assert!(remaining.is_empty());
}

#[test]
fn drain_resolved_metadata_preserves_selection_and_restore_records_store_errors() {
    let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    let entries = || {
        vec![
            TorrentFileEntry {
                index: 0,
                relative_path: String::from("one.bin"),
                length_bytes: 100,
                selected: true,
            },
            TorrentFileEntry {
                index: 1,
                relative_path: String::from("two.bin"),
                length_bytes: 200,
                selected: true,
            },
        ]
    };

    // Case 1: existing selection in app.torrent_files is preserved.
    let mut app = DesktopApp::new(AppService::new(InMemoryStore::new()));
    app.auto_fetch_artwork = false;
    app.runtime = None;
    let id = app.service.add_magnet_download(magnet).expect("add magnet");
    app.torrent_files.insert(
        id,
        vec![
            TorrentFileEntry {
                index: 0,
                relative_path: String::from("one.bin"),
                length_bytes: 100,
                selected: false,
            },
            TorrentFileEntry {
                index: 1,
                relative_path: String::from("two.bin"),
                length_bytes: 200,
                selected: true,
            },
        ],
    );
    app.resolved_meta_tx
        .try_send((id, String::from("FromMemory"), entries()))
        .expect("send meta");
    assert!(app.drain_transfer_events());
    assert!(!app.torrent_files[&id][0].selected);
    assert!(app.torrent_files[&id][1].selected);

    // Case 2: fallback selection from service.load_torrent_selection is preserved.
    app.torrent_files.remove(&id);
    app.service.save_torrent_selection(id, &[0]);
    app.resolved_meta_tx
        .try_send((id, String::from("FromStore"), entries()))
        .expect("send meta");
    assert!(app.drain_transfer_events());
    assert!(app.torrent_files[&id][0].selected);
    assert!(!app.torrent_files[&id][1].selected);

    // Case 3: restore_persisted_metadata records load_torrent_files error.
    let mut files_err_service = AppService::new(
        crate::test_support::FakeStore::failing_torrent_files("torrent files read failed"),
    );
    files_err_service
        .add_magnet_download(magnet)
        .expect("add magnet");
    let (_, _, _, err) = restore_persisted_metadata(&files_err_service);
    assert_eq!(err.as_deref(), Some("torrent files read failed"));

    // Case 4: restore_persisted_metadata records load_torrent_selection error.
    let mut sel_err_service = AppService::new(
        crate::test_support::FakeStore::failing_torrent_selection("torrent selection read failed"),
    );
    let sid = sel_err_service
        .add_magnet_download(magnet)
        .expect("add magnet");
    sel_err_service.save_torrent_files(sid, &entries());
    let (_, _, _, err) = restore_persisted_metadata(&sel_err_service);
    assert_eq!(err.as_deref(), Some("torrent selection read failed"));
}
