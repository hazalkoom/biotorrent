//! Lightweight deterministic performance benchmarks for Rustorrent's core paths.
//!
//! Run locally or in CI with:
//! `cargo bench --bench core_benchmarks`

use std::fmt::Write as _;
use std::hint::black_box;
use std::io::Cursor;
use std::time::Instant;

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::browser::{NativeRequest, handle_request, read_frame, write_frame};
use rustorrent::adapters::http::parse_content_range_start;
use rustorrent::adapters::torrent::inspect_torrent_bytes;
use rustorrent::application::AppService;
use rustorrent::domain::media_title::parse_media_title;
use rustorrent::domain::network::{
    NetworkInterfaceInfo, NetworkPolicy, evaluate_kill_switch, is_vpn_interface_name,
};
use rustorrent::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker, TrafficDirection};
use rustorrent::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, Weekday, evaluate_schedules,
};
use rustorrent::domain::{
    DownloadKind, TorrentFileEntry, plan_http_segments, sanitize_filename, summarize_torrent_files,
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

fn main() {
    let json_mode = std::env::args().any(|arg| arg == "--json");
    let mut results = Vec::with_capacity(7);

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

    let mut service = AppService::new(InMemoryStore::new());
    let req = NativeRequest {
        version: 1,
        action: String::from("add"),
        url: String::from("https://example.com/archive.tar.gz"),
        filename: Some(String::from("archive.tar.gz")),
    };
    results.push(bench_case(
        "native_messaging_frame_roundtrip",
        5_000,
        || {
            let mut wire = Vec::with_capacity(256);
            let resp = handle_request(&mut service, req.clone());
            write_frame(&mut wire, &resp).expect("write");
            let mut cursor = Cursor::new(wire);
            let _ = black_box(read_frame(&mut cursor));
        },
    ));

    results.push(bench_case("parse_content_range", 100_000, || {
        let parsed = parse_content_range_start(black_box("bytes 1048576-2097151/10485760"));
        black_box(parsed);
    }));

    let mut ui_service = AppService::new(InMemoryStore::new());
    for i in 0..10 {
        let url = format!("https://example.com/releases/package-{i}.tar.zst");
        let _ = ui_service.add_http_download(&url, None);
    }
    let snapshot = ui_service.list_downloads();
    results.push(bench_case("render_summary", 5_000, || {
        let summary = render_summary(black_box(snapshot));
        black_box(summary);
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

    if json_mode {
        print_json(&results);
    } else {
        print_markdown(&results);
    }
}
