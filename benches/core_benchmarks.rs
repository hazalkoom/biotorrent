//! Lightweight deterministic performance benchmarks for Rustorrent's core paths.
//!
//! Run locally or in CI with:
//! `cargo bench --bench core_benchmarks`

use std::hint::black_box;
use std::io::Cursor;
use std::time::Instant;

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::browser::{NativeRequest, handle_request, read_frame, write_frame};
use rustorrent::adapters::torrent::inspect_torrent_bytes;
use rustorrent::application::AppService;
use rustorrent::domain::quota::{QueuePolicy, QuotaPolicy, QuotaTracker, TrafficDirection};
use rustorrent::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, Weekday, evaluate_schedules,
};
use rustorrent::domain::{DownloadKind, sanitize_filename};

fn bench_case(name: &str, iterations: u32, mut f: impl FnMut()) {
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
    println!("| `{name}` | {iterations} | {total_ms:.2} | {avg_ns:.1} | {ops_per_sec:.0} |");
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
    println!("| Benchmark | Iterations | Total (ms) | Avg (ns/op) | Throughput (ops/s) |");
    println!("| --- | ---: | ---: | ---: | ---: |");

    bench_case("sanitize_filename", 50_000, || {
        let out = sanitize_filename(black_box("../../CON/ubuntu-24.04-desktop.iso"));
        black_box(out);
    });

    let torrent_bytes = synthetic_multifile_torrent();
    bench_case("inspect_torrent_bytes", 2_000, || {
        let meta = inspect_torrent_bytes(black_box(&torrent_bytes)).expect("valid torrent");
        black_box(meta);
    });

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
    bench_case("evaluate_schedules", 100_000, || {
        let action = evaluate_schedules(black_box(&rules), Weekday::Wed, now_time);
        black_box(action);
    });

    let mut tracker = QuotaTracker::default();
    let quota_policy = QuotaPolicy {
        monthly_limit_bytes: Some(10 * 1024 * 1024 * 1024),
        warning_percent: 80,
        auto_pause_on_limit: true,
    };
    let queue_policy = QueuePolicy::default();
    bench_case("quota_tracker_record_and_eval", 100_000, || {
        tracker.record(DownloadKind::Torrent, TrafficDirection::Download, 16_384);
        let status = tracker.evaluate(black_box(&quota_policy));
        black_box((status, queue_policy.max_concurrent()));
    });

    let mut service = AppService::new(InMemoryStore::new());
    let req = NativeRequest {
        version: 1,
        action: String::from("add"),
        url: String::from("https://example.com/archive.tar.gz"),
        filename: Some(String::from("archive.tar.gz")),
    };
    bench_case("native_messaging_frame_roundtrip", 5_000, || {
        let mut wire = Vec::with_capacity(256);
        let resp = handle_request(&mut service, req.clone());
        write_frame(&mut wire, &resp).expect("write");
        let mut cursor = Cursor::new(wire);
        let _ = black_box(read_frame(&mut cursor));
    });
}
