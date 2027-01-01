#![cfg(test)]

use super::sidecar::SegmentSidecar;
use super::*;
use std::sync::Arc;
use tokio::io::AsyncReadExt;

#[tokio::test]
async fn failed_http_quota_on_finalization_excludes_delivered_progress() {
    let id = DownloadId::new(8);
    let (tx, mut rx) = mpsc::channel(1);
    let mut last_tick = Instant::now() - Duration::from_secs(1);
    let mut since_tick = 32;
    let mut pending = 32;
    emit_single_stream_progress(
        id,
        32,
        Some(40),
        &mut last_tick,
        &mut since_tick,
        &mut pending,
        &tx,
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(TransferEvent::Progress(TransferProgress {
            downloaded_delta: 32,
            ..
        }))
    ));
    pending += 8;
    // A regular file cannot be used as a destination directory.
    let invalid_dir = Path::new(file!());
    let outcome = finalize_single_stream_file(
        id,
        &invalid_dir.join("sample.part"),
        invalid_dir,
        "sample",
        40,
        Some(40),
        &mut pending,
    )
    .await;
    assert!(matches!(
        outcome,
        AttemptOutcome::Terminal(TransferEvent::Failed {
            downloaded_delta: 8,
            ..
        })
    ));
}

impl SharedPacer {
    fn reserve_at(&mut self, bytes: u64, limit_bps: Option<u64>, now: Instant) -> Duration {
        self.update_limit(limit_bps, now);
        let end = self.reserve(bytes);
        self.delay_until(end, now)
    }
}

#[test]
fn pacing_reprices_only_unserved_bytes_when_another_download_finishes() {
    let mut pacer = SharedPacer::new();
    let start = pacer.window_start;
    let elapsed = Duration::from_millis(250);
    assert_eq!(
        pacer.reserve_at(4096, Some(2048), start),
        Duration::from_secs(2)
    );

    // A 512-byte companion finishes. The other 3584 bytes still need pacing.
    assert_eq!(
        pacer.reserve_at(0, Some(4096), start + elapsed),
        Duration::from_millis(875)
    );
}

#[test]
fn pacing_keeps_fractional_progress_when_the_share_shrinks() {
    let mut pacer = SharedPacer::new();
    let start = pacer.window_start;
    assert_eq!(pacer.reserve_at(2, Some(2), start), Duration::from_secs(1));
    assert_eq!(
        pacer.reserve_at(0, Some(1), start + Duration::from_millis(250)),
        Duration::from_millis(1500)
    );
}

#[test]
fn pacing_preserves_pending_segment_reservations_across_seconds() {
    let mut pacer = SharedPacer::new();
    let start = pacer.window_start;
    let second = Duration::from_secs(1);
    assert_eq!(pacer.reserve_at(1000, Some(1000), start), second);
    assert_eq!(pacer.reserve_at(1000, Some(1000), start), second * 2);

    // The first segment wakes while the second still has a second left to wait.
    assert_eq!(
        pacer.reserve_at(1000, Some(1000), start + second),
        second * 2
    );
    assert_eq!(
        pacer.reserve_at(1000, Some(1000), start + second * 2),
        second * 2
    );
}

#[test]
fn pacing_resets_a_settled_window_without_banking_idle_time() {
    let mut pacer = SharedPacer::new();
    let start = pacer.window_start;
    let second = Duration::from_secs(1);
    assert_eq!(pacer.reserve_at(1000, Some(1000), start), second);
    assert_eq!(pacer.reserve_at(1000, Some(1000), start + second), second);
    assert_eq!(pacer.window_start, start + second);
    assert_eq!(
        pacer.reserve_at(1000, Some(1000), start + second * 5),
        second
    );
}

#[test]
fn pacing_preserves_segment_order_when_a_new_cap_is_observed_twice() {
    let mut pacer = SharedPacer::new();
    let start = pacer.window_start;
    pacer.update_limit(Some(1000), start);
    let first = pacer.reserve(1000);
    let second = pacer.reserve(1000);
    let now = start + Duration::from_millis(250);
    pacer.update_limit(Some(2000), now);
    assert_eq!(pacer.delay_until(first, now), Duration::from_millis(375));
    pacer.update_limit(Some(2000), now);
    assert_eq!(pacer.delay_until(second, now), Duration::from_millis(875));
    assert_eq!(
        pacer.reserve_at(250, Some(2000), now),
        Duration::from_secs(1)
    );
}

#[test]
fn pacing_clears_all_reservations_on_unlimited_rates() {
    let mut pacer = SharedPacer::new();
    let now = pacer.window_start;
    for unlimited in [Some(0), None] {
        pacer.reserve_at(100, Some(1000), now);
        pacer.reserve_at(200, Some(1000), now);
        assert!(pacer.reserve_at(400, unlimited, now).is_zero());
        assert_eq!(
            pacer.reserve_at(10, Some(500), now),
            Duration::from_millis(20)
        );
    }
}

#[tokio::test]
async fn pacing_keeps_the_deadline_on_duplicate_then_honors_the_last_cap_after_close() {
    use tokio::time::timeout;

    let pacer = Mutex::new(SharedPacer::new());
    let (rate_tx, mut rate_rx) = watch::channel(Some(1000));
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    {
        let wait = pace_chunk(250, &pacer, Some(&mut rate_rx), &mut cancel_rx);
        tokio::pin!(wait);
        let probe = Duration::from_millis(20);
        assert!(timeout(probe, &mut wait).await.is_err());
        rate_tx.send_replace(Some(1000));
        assert!(timeout(probe, &mut wait).await.is_err());
        drop(rate_tx);
        assert!(timeout(probe, &mut wait).await.is_err());
        assert!(
            !timeout(Duration::from_secs(2), wait)
                .await
                .expect("deadline")
        );
    }
    assert!(
        timeout(
            Duration::from_millis(20),
            pace_chunk(500, &pacer, Some(&mut rate_rx), &mut cancel_rx),
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn pacing_does_not_revive_old_debt_when_a_cap_is_restored_before_the_next_chunk() {
    use tokio::time::timeout;

    let pacer = Mutex::new(SharedPacer::new());
    let (rate_tx, mut rate_rx) = watch::channel(Some(1000));
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    {
        let wait = pace_chunk(10_000, &pacer, Some(&mut rate_rx), &mut cancel_rx);
        tokio::pin!(wait);
        assert!(timeout(Duration::from_millis(20), &mut wait).await.is_err());
        rate_tx.send(None).expect("remove cap");
        assert!(!timeout(Duration::from_secs(1), wait).await.expect("wake"));
    }
    rate_tx.send(Some(1000)).expect("restore cap");
    let next = pace_chunk(10, &pacer, Some(&mut rate_rx), &mut cancel_rx);
    assert!(
        !timeout(Duration::from_secs(1), next)
            .await
            .expect("fresh window")
    );
}

#[tokio::test]
async fn pacing_honors_a_shared_release_even_if_the_cap_is_restored() {
    use tokio::time::timeout;

    let pacer = Mutex::new(SharedPacer::new());
    let (rate_tx, mut rate_rx) = watch::channel(Some(1));
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let mut other_rate = rate_rx.clone();
    let mut other_cancel = cancel_rx.clone();
    let waiting = pace_chunk(1024, &pacer, Some(&mut rate_rx), &mut cancel_rx);
    tokio::pin!(waiting);
    assert!(
        timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err()
    );

    // Only the other segment polls during the unlimited interval.
    rate_tx.send(None).expect("remove cap");
    assert!(!pace_chunk(10, &pacer, Some(&mut other_rate), &mut other_cancel).await);
    rate_tx.send(Some(1)).expect("restore cap");
    assert!(
        !timeout(Duration::from_secs(1), waiting)
            .await
            .expect("released wait")
    );
}

#[tokio::test]
async fn pacing_wakes_on_a_new_positive_rate_and_can_still_be_canceled() {
    use tokio::time::timeout;

    let pacer = Mutex::new(SharedPacer::new());
    let (rate_tx, mut rate_rx) = watch::channel(Some(1));
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    for cancel in [false, true] {
        let wait = pace_chunk(1024, &pacer, Some(&mut rate_rx), &mut cancel_rx);
        tokio::pin!(wait);
        assert!(timeout(Duration::from_millis(20), &mut wait).await.is_err());
        if cancel {
            cancel_tx.send(true).expect("cancel");
        } else {
            rate_tx.send(Some(4096)).expect("raise cap");
            assert!(timeout(Duration::from_millis(20), &mut wait).await.is_err());
        }
        assert_eq!(
            timeout(Duration::from_secs(1), wait).await.expect("wake"),
            cancel
        );
    }
}

async fn buffered_read_only_file() -> BufWriter<fs::File> {
    // The read-only handle accepts no writes, but a short payload stays buffered
    // until flush. This also works when tests run with elevated permissions.
    let file = fs::File::open("Cargo.toml").await.expect("read-only file");
    let mut writer = BufWriter::with_capacity(64, file);
    writer.write_all(b"abc").await.expect("buffer payload");
    writer
}

fn assert_segment_flush_failure(offset: &AtomicU64, outcome: AttemptOutcome) {
    let failed = matches!(outcome, AttemptOutcome::Terminal(TransferEvent::Failed { error, .. })
        if error.contains("segment flush failed"));
    assert_eq!((offset.load(Ordering::Relaxed), failed), (7, true));
}

#[tokio::test]
async fn segment_pause_preserves_offset_on_flush_failure() {
    let mut writer = buffered_read_only_file().await;
    let offset = AtomicU64::new(7);
    let outcome = pause_segment(&mut writer, &offset, 10).await;
    assert_segment_flush_failure(&offset, outcome);
}

#[tokio::test]
async fn segment_retry_preserves_offset_on_flush_failure() {
    let mut writer = buffered_read_only_file().await;
    let offset = AtomicU64::new(7);
    let outcome = retry_segment(&mut writer, &offset, 10, "segment stalled").await;
    assert_segment_flush_failure(&offset, outcome);
}

#[tokio::test]
async fn single_stream_flush_failure_is_terminal_for_the_original_download() {
    let mut writer = buffered_read_only_file().await;
    let id = DownloadId::new(17);
    let outcome = flush_single_stream(&mut writer, id, 19).await;
    assert!(matches!(outcome,
        Err(AttemptOutcome::Terminal(TransferEvent::Failed {
            id: failed_id,
            error,
            downloaded_delta: 19,
        })) if failed_id == id && error.contains("disk flush failed")
    ));
}

#[tokio::test]
async fn segment_pause_and_retry_publish_successfully_flushed_bytes() {
    let path = std::env::temp_dir().join(format!("segment-flush-{}.part", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .await
        .expect("new partial");
    let mut writer = BufWriter::with_capacity(64, file);
    let offset = AtomicU64::new(0);
    writer.write_all(b"abc").await.expect("buffer payload");
    let outcome = retry_segment(&mut writer, &offset, 3, "segment stalled").await;
    assert!(
        matches!(outcome, AttemptOutcome::Retryable { error, .. } if error == "segment stalled")
    );
    assert_eq!(offset.load(Ordering::Relaxed), 3);
    assert_eq!(fs::read(&path).await.expect("first flush"), b"abc");

    writer.write_all(b"de").await.expect("buffer payload");
    let outcome = pause_segment(&mut writer, &offset, 5).await;
    assert!(matches!(
        outcome,
        AttemptOutcome::Terminal(TransferEvent::Paused { bytes_done: 5, .. })
    ));
    assert_eq!(offset.load(Ordering::Relaxed), 5);
    assert_eq!(fs::read(&path).await.expect("second flush"), b"abcde");
    drop(writer);
    fs::remove_file(path).await.expect("cleanup");
}

#[test]
fn segment_failure_survives_pause_and_fallback_in_either_order() {
    use SegmentWorkerOutcome::{Done, FallbackSingleStream, LocalFailed, NetworkFailed, Paused};

    for outcome in [
        LocalFailed("flush".into()).combine(Paused),
        Paused.combine(LocalFailed("flush".into())),
        LocalFailed("flush".into()).combine(FallbackSingleStream),
        FallbackSingleStream.combine(LocalFailed("flush".into())),
        LocalFailed("flush".into()).combine(NetworkFailed("timeout".into())),
        NetworkFailed("timeout".into()).combine(LocalFailed("flush".into())),
        LocalFailed("flush".into()).combine(LocalFailed("later".into())),
    ] {
        assert!(matches!(outcome, LocalFailed(error) if error == "flush"));
    }
    assert!(matches!(Done.combine(Paused), Paused));
    assert!(matches!(
        Paused.combine(FallbackSingleStream),
        FallbackSingleStream
    ));
}

#[test]
fn segment_network_failure_yields_to_fallback_or_pause_in_either_order() {
    use SegmentWorkerOutcome::{Done, FallbackSingleStream, NetworkFailed, Paused};

    let failed = || NetworkFailed("timeout".into());
    assert!(matches!(
        failed().combine(FallbackSingleStream),
        FallbackSingleStream
    ));
    assert!(matches!(
        FallbackSingleStream.combine(failed()),
        FallbackSingleStream
    ));
    assert!(matches!(failed().combine(Paused), Paused));
    assert!(matches!(Paused.combine(failed()), Paused));
    for outcome in [
        failed().combine(Done),
        Done.combine(failed()),
        failed().combine(NetworkFailed("later".into())),
    ] {
        assert!(matches!(outcome, NetworkFailed(error) if error == "timeout"));
    }
}

#[tokio::test]
async fn pacing_counts_the_full_received_chunk_when_segment_writes_are_clipped() {
    // An accepted response can deliver bytes beyond this worker's range in one chunk.
    let response = axum::http::Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(CONTENT_RANGE, "bytes 0-3/8")
        .body("abcdefgh")
        .expect("response");
    let dir = std::env::temp_dir().join(format!("http-pace-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("mkdir");
    let part = dir.join("test.part");
    std::fs::write(&part, b"....WXYZ").expect("seed neighboring segment");
    let offset = Arc::new(AtomicU64::new(0));
    let done = Arc::new(AtomicU64::new(0));
    let fetched = Arc::new(AtomicU64::new(0));
    let pacer = Arc::new(Mutex::new(SharedPacer::new()));
    let (_rate_tx, mut rate_rx) = watch::channel(Some(8_000));
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);
    let outcome = HttpDownloader::new()
        .expect("client")
        .stream_segment_body(
            response.into(),
            &part,
            3,
            &offset,
            &done,
            &fetched,
            &pacer,
            &mut cancel_rx,
            Some(&mut rate_rx),
        )
        .await;
    let contents = std::fs::read(&part).expect("read part");
    std::fs::remove_dir_all(dir).expect("cleanup");
    assert!(matches!(
        outcome,
        AttemptOutcome::Terminal(TransferEvent::Completed { .. })
    ));
    assert_eq!(contents, b"abcdWXYZ");
    assert_eq!(offset.load(Ordering::Relaxed), 4);
    assert_eq!(done.load(Ordering::Relaxed), 4);
    assert_eq!(fetched.load(Ordering::Relaxed), 8);
    assert_eq!(pacer.lock().await.reserved_bytes, 8);
}

#[test]
fn parse_content_range_parses_known_and_unknown_totals() {
    assert_eq!(
        parse_content_range_start("bytes 1024-2047/2048"),
        Some((1024, Some(2048)))
    );
    assert_eq!(
        parse_content_range_start("bytes 500-999/*"),
        Some((500, None))
    );
    assert_eq!(parse_content_range_start("items 0-10/20"), None);
}

#[test]
fn validate_sidecar_rejects_gaps_overlaps_and_missing_validators() {
    let probe = RangeProbe {
        total_bytes: 1000,
        etag: Some(String::from("\"v1\"")),
        last_modified: None,
    };
    let valid = SegmentSidecar {
        etag: Some(String::from("\"v1\"")),
        last_modified: None,
        total_bytes: 1000,
        segments: vec![
            SegmentRecord {
                start: 0,
                end: 499,
                next_offset: 120,
            },
            SegmentRecord {
                start: 500,
                end: 999,
                next_offset: 500,
            },
        ],
    };
    assert!(validate_sidecar(&valid, &probe));

    let mut gapped = valid.clone();
    gapped.segments[1].start = 501;
    assert!(!validate_sidecar(&gapped, &probe));

    let mut overlap = valid.clone();
    overlap.segments[1].start = 499;
    assert!(!validate_sidecar(&overlap, &probe));

    let mut bad_offset = valid.clone();
    bad_offset.segments[0].next_offset = 501;
    assert!(!validate_sidecar(&bad_offset, &probe));

    let no_validator_probe = RangeProbe {
        total_bytes: 1000,
        etag: None,
        last_modified: None,
    };
    let mut no_validator = valid;
    no_validator.etag = None;
    assert!(!validate_sidecar(&no_validator, &no_validator_probe));
}

#[tokio::test]
async fn desktop_restart_retires_only_the_persisted_tasks_sidecars() {
    use tokio::net::TcpListener;

    let dir = std::env::temp_dir().join(format!("http-owned-restart-{}", std::process::id()));
    std::fs::create_dir(&dir).expect("mkdir");
    let owned = dir.join(".biotorrent-17-123.part");
    let sidecar = owned.with_extension("part.segs");
    let tmp = sidecar.with_extension("segs.tmp");
    let shared = dir.join("display.bin.part");
    let shared_sidecar = shared.with_extension("part.segs");
    std::fs::write(&owned, b"abc\0\0\0").expect("preallocation");
    std::fs::write(&sidecar, b"damaged checkpoint").expect("checkpoint");
    std::fs::write(&tmp, b"interrupted").expect("tmp");
    std::fs::write(&shared, b"keep me").expect("CLI partial");
    std::fs::write(&shared_sidecar, b"also keep me").expect("CLI metadata");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = [0u8; 1024];
        let len = socket.read(&mut request).await.expect("request");
        let request = String::from_utf8_lossy(&request[..len]).to_ascii_lowercase();
        assert!(request.contains("range: bytes=0-0"), "{request}");
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfresh")
            .await
            .expect("send");
    });
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(8);
    let event = HttpDownloader::new()
        .expect("client")
        .download_to_part(
            DownloadId::new(17),
            &format!("http://{addr}/display.bin"),
            &dir,
            Some(&owned),
            "display.bin",
            HttpResumeMeta {
                etag: Some(String::from("\"old\"")),
                ..HttpResumeMeta::default()
            },
            cancel_rx,
            None,
            tx,
        )
        .await;
    server.await.expect("server");
    let TransferEvent::Completed { final_path, .. } = event else {
        panic!("expected Completed, got {event:?}");
    };
    assert_eq!(final_path, dir.join("display.bin"));
    assert_eq!(std::fs::read(final_path).expect("final"), b"fresh");
    assert!(!owned.exists() && !sidecar.exists() && !tmp.exists());
    assert_eq!(std::fs::read(shared).expect("CLI partial"), b"keep me");
    assert_eq!(
        std::fs::read(shared_sidecar).expect("CLI metadata"),
        b"also keep me"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn redirects_to_private_targets_are_blocked_by_ssrf_policy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Local server that answers the (allowed) initial request with a redirect to a
    // link-local metadata address; the redirect hop must be rejected by the policy.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let response = "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = sock.write_all(response.as_bytes()).await;
            let _ = sock.flush().await;
        }
    });

    let client = reqwest::Client::builder()
        .redirect(ssrf_redirect_policy())
        .build()
        .expect("client");
    let err = client
        .get(format!("http://{addr}/file.iso"))
        .send()
        .await
        .expect_err("redirect to a link-local metadata address must be blocked");

    // reqwest surfaces the custom policy reason through the error source chain.
    let mut chain = Vec::new();
    let mut cursor: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(link) = cursor {
        chain.push(link.to_string());
        cursor = link.source();
    }
    let combined = chain.join(" | ");
    assert!(
        combined.contains("redirect target blocked") || combined.contains("too many redirects"),
        "unexpected redirect error chain: {combined}"
    );
    handle.await.expect("server task");
}
