//! Lightweight deterministic performance benchmarks for Rustorrent's core paths.
//!
//! Run locally or in CI with:
//! `cargo bench --bench core_benchmarks`

use std::fmt::Write as _;
use std::hint::black_box;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::artwork::{fallback_svg, score_title_match};
use rustorrent::adapters::browser::{
    NativeRequest, NativeResponse, handle_request, read_frame, write_frame,
};
use rustorrent::adapters::http::parse_content_range_start;
use rustorrent::adapters::persistence::SqliteStore;
use rustorrent::adapters::torrent::{inspect_torrent_bytes, selective_storage_benchmark_fixture};
use rustorrent::application::AppService;
use rustorrent::domain::media_title::{MediaCategory, parse_media_title};
use rustorrent::domain::network::{
    ConnectionConfig, NetworkInterfaceInfo, NetworkPolicy, evaluate_kill_switch,
    is_vpn_interface_name,
};
use rustorrent::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker, TrafficDirection};
use rustorrent::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, Weekday, evaluate_schedules,
};
use rustorrent::domain::{
    DownloadKind, DownloadStatus, TorrentFileEntry, TransferEvent, TransferProgress,
    plan_http_segments, sanitize_filename, summarize_torrent_files,
};
use rustorrent::ui::bridge::{
    DownloadCardDto, NetworkPolicyDto, SectionCountsDto, TorrentFileDto, UiBridge, UiStateSnapshot,
};
use rustorrent::ui::gui::{
    ConnectionConfigDto, DesktopApp, DesktopDownloadCardDto, DesktopSnapshot, InterfaceViewDto,
    OsPathsViewDto, ScheduleViewDto,
};
use rustorrent::ui::render_summary;

struct BenchResult {
    name: &'static str,
    iterations: u32,
    total_ms: f64,
    avg_ns: f64,
    ops_per_sec: f64,
}

fn bench_case(name: &'static str, iterations: u32, mut f: impl FnMut()) -> BenchResult {
    // Warm up caches/branch predictors before measuring.
    for _ in 0..iterations.min(200) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iterations {
        f();
    }
    let elapsed = start.elapsed();
    let total_ms = elapsed.as_secs_f64() * 1_000.0;
    let avg_ns = elapsed.as_nanos() as f64 / f64::from(iterations);
    let ops_per_sec = f64::from(iterations) / elapsed.as_secs_f64().max(1e-9);
    BenchResult {
        name,
        iterations,
        total_ms,
        avg_ns,
        ops_per_sec,
    }
}

fn print_markdown(results: &[BenchResult]) {
    println!("| Benchmark | Iterations | Total (ms) | Avg (ns/op) | Throughput (ops/s) |");
    println!("| --- | ---: | ---: | ---: | ---: |");
    for r in results {
        println!(
            "| `{}` | {} | {:.2} | {:.1} | {:.0} |",
            r.name, r.iterations, r.total_ms, r.avg_ns, r.ops_per_sec
        );
    }
}

fn print_json(results: &[BenchResult]) {
    let mut out = String::from("{\"benchmarks\":{");
    for (idx, r) in results.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "\"{}\":{{\"iterations\":{},\"total_ms\":{:.4},\"avg_ns\":{:.2},\"ops_per_sec\":{:.2}}}",
            r.name, r.iterations, r.total_ms, r.avg_ns, r.ops_per_sec
        );
    }
    out.push_str("}}");
    println!("{out}");
}

fn synthetic_multifile_torrent() -> Vec<u8> {
    fn bbytes(raw: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", raw.len()).into_bytes();
        out.extend_from_slice(raw);
        out
    }

    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bbytes(b"files"));
    info.push(b'l');
    for i in 0..8u64 {
        info.push(b'd');
        info.extend_from_slice(&bbytes(b"length"));
        info.extend_from_slice(format!("i{}e", 1024 * (i + 1)).as_bytes());
        info.extend_from_slice(&bbytes(b"path"));
        info.push(b'l');
        info.extend_from_slice(&bbytes(format!("episode_{i:02}.mkv").as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend_from_slice(&bbytes(b"name"));
    info.extend_from_slice(&bbytes(b"BenchmarkSeason"));
    info.extend_from_slice(&bbytes(b"piece length"));
    info.extend_from_slice(b"i16384e");
    info.extend_from_slice(&bbytes(b"pieces"));
    info.extend_from_slice(&bbytes(&[0x33u8; 20]));
    info.push(b'e');

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bbytes(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

// Build the wire DTO directly so the benchmark never starts a desktop runtime,
// resolves local paths or probes the host's network interfaces.
fn synthetic_desktop_snapshot() -> DesktopSnapshot {
    const MIB: u64 = 1024 * 1024;
    let downloads = (1..=4)
        .map(|id| DesktopDownloadCardDto {
            is_seeding: false,
            card: DownloadCardDto {
                id,
                name: format!("Sample archive {id}"),
                kind: "Torrent".into(),
                status: "Downloading".into(),
                bytes_done: 512 * MIB,
                bytes_total: Some(1024 * MIB),
                selected_bytes: Some(1024 * MIB),
                full_bytes: Some(1024 * MIB),
                progress_percent: 50.0,
                speed_bps: MIB,
                upload_bps: 0,
                peers: 8,
                eta_label: "8m 32s".into(),
                size_label: "512 MiB / 1 GiB".into(),
                priority: "Normal".into(),
                has_source: true,
                artwork_url: format!("artwork/{id}?v=0"),
                category: MediaCategory::Generic,
                files: (0..128)
                    .map(|index| TorrentFileDto {
                        index,
                        relative_path: format!("archive-{id}/part-{index:03}.bin"),
                        length_bytes: 8 * MIB,
                        done_bytes: 4 * MIB,
                        selected: true,
                        progress_percent: 50.0,
                        state: "selected".into(),
                    })
                    .collect(),
            },
        })
        .collect();
    DesktopSnapshot {
        theme: "dark".into(),
        active_section: "all".into(),
        search_query: String::new(),
        save_dir: "/sample/downloads".into(),
        auto_fetch_artwork: false,
        counts: SectionCountsDto {
            all: 4,
            active: 4,
            queued: 0,
            paused: 0,
            completed: 0,
            seeding: 0,
        },
        total_download_bps: 4 * MIB,
        total_upload_bps: 0,
        total_peers: 32,
        month_downloaded_bytes: 2048 * MIB,
        quota_warning: None,
        speed_history: vec![4 * MIB; 40],
        selected_id: Some(1),
        last_error: None,
        status_message: None,
        revealed_source_url: None,
        downloads,
        pending_torrent: None,
        drop_import_pending: false,
        drop_request_id: None,
        artwork_revisions: Default::default(),
        tmdb_configured: false,
        artwork_picker: None,
        rate_limit_bps: None,
        upload_limit_bps: None,
        max_concurrent: 4,
        monthly_limit_bytes: None,
        auto_pause_on_limit: false,
        seeding_policy: "stop_on_completion".into(),
        schedules: vec![ScheduleViewDto {
            id: 1,
            name: "Night window".into(),
            enabled: true,
            start: "23:00".into(),
            end: "06:00".into(),
            action: "Allow".into(),
        }],
        network_policy: NetworkPolicyDto {
            kill_switch_enabled: false,
            required_interface: None,
            proxy_url_redacted: None,
            disable_dht_on_proxy: true,
        },
        connection_config: ConnectionConfigDto {
            http_connections: 4,
            listen_port: 0,
            enable_upnp: false,
            enable_utp: false,
            peer_limit: 100,
            allow_upload_and_seeding: false,
            active_listen_port: None,
        },
        detected_interfaces: vec![InterfaceViewDto {
            name: "eth0".into(),
            is_up: true,
            is_vpn_like: false,
        }],
        os_paths: OsPathsViewDto {
            data_dir: "/sample/data".into(),
            config_dir: "/sample/config".into(),
            db_path: "/sample/data/db.sqlite3".into(),
            default_downloads_dir: "/sample/downloads".into(),
        },
    }
}

fn desktop_snapshot_case(rules: Vec<ScheduleRule>) -> BenchResult {
    const MIB: u64 = 1024 * 1024;
    let mut service = AppService::new(InMemoryStore::new());
    assert!(service.set_max_concurrent(10));
    service
        .set_connection_config(ConnectionConfig {
            allow_upload_and_seeding: true,
            ..ConnectionConfig::default()
        })
        .expect("configure synthetic telemetry");
    for mut rule in rules {
        // The local clock must never pause this workload during controller construction.
        rule.enabled = rule.action == ScheduleAction::Allow;
        assert_ne!(service.add_schedule(rule), 0);
    }
    let files: Vec<_> = (0..128)
        .map(|index| TorrentFileEntry {
            index,
            relative_path: format!("archive/part-{index:03}.bin"),
            length_bytes: 8 * MIB,
            selected: index % 4 != 0,
        })
        .collect();
    let progress: Vec<_> = files
        .iter()
        .map(|f| if f.selected { 4 * MIB } else { 0 })
        .collect();
    for index in 0..10 {
        let id = service
            .add_download(format!("Sample archive {index}"), DownloadKind::Torrent)
            .expect("add torrent");
        service.start_download(id).expect("start domain record");
        assert!(
            service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                id,
                bytes_done: 384 * MIB,
                bytes_total: Some(768 * MIB),
                speed_bytes_per_sec: MIB,
                downloaded_delta: 384 * MIB,
                is_checking: false,
            }))
        );
    }
    for index in 0..40 {
        service
            .add_http_download(
                &format!("https://example.invalid/package-{index}.bin"),
                None,
            )
            .expect("queue HTTP download");
    }
    let mut app = DesktopApp::snapshot_benchmark_fixture(service, &files, &progress);
    for _ in 0..40 {
        app.record_speed_sample(10 * MIB);
    }
    // Check the actual wire output before timing to reject a fast error-only response.
    let state: serde_json::Value =
        serde_json::from_str(&app.snapshot_json()).expect("desktop JSON");
    let cards = state["downloads"].as_array().expect("download cards");
    assert_eq!(cards.len(), 50);
    assert_eq!(state["counts"]["active"], 10);
    assert_eq!(state["schedules"].as_array().expect("schedules").len(), 2);
    assert_eq!(
        state["speed_history"].as_array().expect("samples").len(),
        40
    );
    assert_eq!(state["total_peers"], 80);
    assert_eq!(state["total_upload_bps"], 10 * 64 * 1024);
    for card in &cards[..10] {
        let files = card["files"].as_array().expect("torrent files");
        assert_eq!(files.len(), 128);
        assert_eq!(files[0]["state"], "skipped");
        assert_eq!(files[1]["done_bytes"], 4 * MIB);
    }
    bench_case("desktop_snapshot_json", 200, || {
        black_box(black_box(&app).snapshot_json());
    })
}

fn ipc_command_case(service: AppService<InMemoryStore>) -> BenchResult {
    let mut bridge = UiBridge::new(service, "/sample/downloads");
    let commands = [
        r#"{"cmd":"set_priority","id":1,"priority":"high"}"#,
        r#"{"cmd":"set_priority","id":1,"priority":"low"}"#,
    ];
    for (command, priority) in commands.into_iter().zip(["High", "Low"]) {
        let state: UiStateSnapshot =
            serde_json::from_str(&bridge.handle_json_command(command)).expect("IPC response");
        assert_eq!(state.last_error, None);
        assert_eq!(state.downloads.len(), 10);
        assert_eq!(state.downloads[0].priority, priority);
    }
    let mut index = 0;
    bench_case("ipc_command_roundtrip", 2_000, || {
        black_box(bridge.handle_json_command(black_box(commands[index])));
        index ^= 1;
    })
}

struct ScratchDirectory(PathBuf);

impl ScratchDirectory {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("biotorrent-bench-{}-{nanos}", std::process::id()));
        // Only clean up a directory we created exclusively for this invocation.
        std::fs::create_dir(&path).expect("create fresh benchmark directory");
        Self(path)
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            eprintln!("failed to remove benchmark directory: {err}");
        }
    }
}

fn sqlite_persist_case(directory: &Path) -> BenchResult {
    let db = directory.join("progress.db");
    let mut service = AppService::new(SqliteStore::open(&db).expect("create benchmark database"));
    let mut ids = Vec::new();
    for i in 0..4 {
        let id = service
            .add_download(format!("package-{i}.bin"), DownloadKind::Http)
            .expect("insert download");
        service.start_download(id).expect("start domain record");
        ids.push(id);
    }
    assert!(
        directory
            .join("progress.db-wal")
            .metadata()
            .expect("SQLite WAL")
            .len()
            > 0
    );
    let mut bytes_done = 0;
    let result = bench_case("sqlite_persist_batch", 64, || {
        // Change every row and the quota on every checkpoint, including warmup.
        bytes_done += 16_384;
        for &id in &ids {
            assert!(
                service.apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done,
                    bytes_total: Some(64 * 1024 * 1024),
                    speed_bytes_per_sec: 1024 * 1024,
                    downloaded_delta: 16_384,
                    is_checking: false,
                }))
            );
        }
        service.persist_all();
        assert_eq!(service.last_storage_error(), None);
    });
    drop(service);
    let restored = AppService::new(SqliteStore::open(&db).expect("reopen benchmark database"));
    assert_eq!(restored.last_storage_error(), None);
    assert_eq!(restored.quota().http_down_bytes, 4 * bytes_done);
    assert_eq!(restored.list_downloads().len(), 4);
    for dl in restored.list_downloads() {
        assert_eq!(dl.status(), DownloadStatus::Paused);
        assert_eq!(dl.bytes_done(), bytes_done);
    }
    result
}

fn selective_storage_case(directory: &Path) -> BenchResult {
    let file =
        std::fs::File::create_new(directory.join("selected.bin")).expect("create scratch file");
    let roundtrip = selective_storage_benchmark_fixture(directory, file);
    let mut block = [0x11; 16_384];
    block[8192..].fill(0x22);
    let mut disk = [0; 16_384];
    let mut skipped = [0; 16_384];
    let result = bench_case("selective_storage_io", 5_000, || {
        roundtrip(
            black_box(&block),
            black_box(&mut disk),
            black_box(&mut skipped),
        )
        .expect("positional and skipped range I/O");
    });
    assert_eq!(disk, block);
    assert_eq!(skipped, block);
    assert!(
        !directory
            .join("skipped.bin")
            .try_exists()
            .expect("check skipped file")
    );
    result
}

fn artwork_case() -> BenchResult {
    let render = || {
        let title = black_box("Orbit & Echo");
        let score = score_title_match(title, black_box("The Orbit-Echo"), 42);
        (score, fallback_svg(title, MediaCategory::Show))
    };
    let (score, svg) = render();
    assert_eq!(score, 892);
    assert!(svg.contains("Orbit &amp; Echo"));
    bench_case("artwork_match_and_fallback_svg", 20_000, || {
        black_box(render());
    })
}

fn main() {
    let json_mode = std::env::args().any(|arg| arg == "--json");
    let mut results = Vec::with_capacity(17);

    results.push(bench_case("sanitize_filename", 50_000, || {
        let out = sanitize_filename(black_box("../../CON/ubuntu-24.04-desktop.iso"));
        black_box(out);
    }));

    let torrent_bytes = synthetic_multifile_torrent();
    results.push(bench_case("inspect_torrent_bytes", 2_000, || {
        let meta = inspect_torrent_bytes(black_box(&torrent_bytes)).expect("valid torrent");
        black_box(meta);
    }));

    let rules = vec![
        ScheduleRule {
            id: 1,
            name: String::from("Night Window"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(23, 0).expect("t"),
            end: LocalTime::new(6, 0).expect("t"),
            action: ScheduleAction::Allow,
        },
        ScheduleRule {
            id: 2,
            name: String::from("Workday Cap"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: LocalTime::new(9, 0).expect("t"),
            end: LocalTime::new(17, 0).expect("t"),
            action: ScheduleAction::Pause,
        },
    ];
    let now_time = LocalTime::new(14, 30).expect("t");
    results.push(bench_case("evaluate_schedules", 100_000, || {
        let action = evaluate_schedules(black_box(&rules), Weekday::Wed, now_time);
        black_box(action);
    }));

    let mut tracker = QuotaTracker::default();
    let quota_policy = QuotaPolicy {
        monthly_limit_bytes: Some(10 * 1024 * 1024 * 1024),
        warning_percent: 80,
        auto_pause_on_limit: true,
    };
    let queue_policy = QueuePolicy::default();
    results.push(bench_case("quota_tracker_record_and_eval", 100_000, || {
        tracker.record(DownloadKind::Torrent, TrafficDirection::Download, 16_384);
        let status = tracker.evaluate(black_box(&quota_policy));
        black_box((status, queue_policy.max_concurrent()));
    }));

    let req = NativeRequest {
        version: 1,
        action: String::from("add"),
        url: String::from("https://example.com/archive.tar.gz"),
        filename: Some(String::from("archive.tar.gz")),
    };
    let request_json = serde_json::to_vec(&req).expect("valid request JSON");
    let request_len = u32::try_from(request_json.len()).expect("bounded request length");
    let mut request_frame = request_len.to_le_bytes().to_vec();
    request_frame.extend_from_slice(&request_json);
    let mut cursor = Cursor::new(&request_frame);
    assert_eq!(
        read_frame(&mut cursor).expect("valid request frame"),
        Some(req)
    );
    assert_eq!(read_frame(&mut cursor).expect("clean request EOF"), None);

    let roundtrip = || {
        // A fresh in-memory service keeps each sample at one queued download.
        let mut service = AppService::new(InMemoryStore::new());
        let request = read_frame(&mut Cursor::new(black_box(&request_frame)))
            .expect("valid request frame")
            .expect("one request");
        let response = handle_request(&mut service, request);
        assert!(response.ok, "benchmark request must succeed");
        let mut wire = Vec::with_capacity(256);
        write_frame(&mut wire, &response).expect("valid response frame");
        let decoded: NativeResponse =
            serde_json::from_slice(&wire[4..]).expect("valid response JSON");
        (wire, decoded)
    };
    let (wire, decoded) = roundtrip();
    let response_len = u32::from_le_bytes(wire[..4].try_into().expect("response length prefix"));
    assert_eq!(response_len as usize, wire.len() - 4);
    assert_eq!(
        decoded,
        NativeResponse {
            ok: true,
            id: Some(1),
            message: String::from("queued http download"),
        }
    );
    results.push(bench_case(
        "native_messaging_frame_roundtrip",
        5_000,
        || {
            black_box(roundtrip());
        },
    ));

    results.push(bench_case("parse_content_range", 100_000, || {
        let parsed = parse_content_range_start(black_box("bytes 1048576-2097151/10485760"));
        black_box(parsed);
    }));

    let mut ui_service = AppService::new(InMemoryStore::new());
    for i in 0..10 {
        let url = format!("https://example.com/releases/package-{i}.tar.zst");
        ui_service
            .add_http_download(&url, None)
            .expect("queue download");
    }
    let snapshot = ui_service.list_downloads();
    results.push(bench_case("render_summary", 5_000, || {
        let summary = render_summary(black_box(snapshot));
        black_box(summary);
    }));

    let desktop = synthetic_desktop_snapshot();
    results.push(bench_case("serialize_desktop_snapshot", 500, || {
        let json = serde_json::to_string(black_box(&desktop)).expect("valid snapshot");
        black_box(json);
    }));

    let net_policy = NetworkPolicy {
        kill_switch_enabled: true,
        required_interface: Some(String::from("wg0")),
        proxy_url: None,
        disable_dht_on_proxy: true,
    };
    let interfaces = vec![
        NetworkInterfaceInfo {
            name: String::from("eth0"),
            is_up: true,
            is_vpn_like: is_vpn_interface_name("eth0"),
        },
        NetworkInterfaceInfo {
            name: String::from("wlan0"),
            is_up: true,
            is_vpn_like: is_vpn_interface_name("wlan0"),
        },
        NetworkInterfaceInfo {
            name: String::from("docker0"),
            is_up: true,
            is_vpn_like: is_vpn_interface_name("docker0"),
        },
        NetworkInterfaceInfo {
            name: String::from("wg0"),
            is_up: true,
            is_vpn_like: is_vpn_interface_name("wg0"),
        },
    ];
    results.push(bench_case("evaluate_kill_switch", 100_000, || {
        let decision = evaluate_kill_switch(black_box(&net_policy), black_box(&interfaces));
        black_box(decision);
    }));

    let torrent_entries: Vec<TorrentFileEntry> = (0..20)
        .map(|i| TorrentFileEntry {
            index: i,
            relative_path: format!("episode_{i:02}.mkv"),
            length_bytes: 52_428_800 + (i as u64) * 1024,
            selected: i % 2 == 0,
        })
        .collect();
    results.push(bench_case("summarize_torrent_files", 100_000, || {
        let summary = summarize_torrent_files(black_box(&torrent_entries));
        black_box(summary);
    }));

    results.push(bench_case("parse_media_title", 20_000, || {
        let parsed = parse_media_title(black_box("Elden.Ring.Shadow.of.the.Erdtree.v1.12-RUNE"));
        black_box(parsed);
    }));

    results.push(bench_case("plan_http_segments", 100_000, || {
        let ranges = plan_http_segments(
            black_box(128 * 1024 * 1024),
            black_box(4),
            black_box(8 * 1024 * 1024),
        );
        black_box(ranges);
    }));

    results.push(desktop_snapshot_case(rules));
    results.push(ipc_command_case(ui_service));
    let scratch = ScratchDirectory::new();
    results.push(sqlite_persist_case(&scratch.0));
    results.push(selective_storage_case(&scratch.0));
    results.push(artwork_case());

    if json_mode {
        print_json(&results);
    } else {
        print_markdown(&results);
    }
}
