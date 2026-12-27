//! Deterministic local HTTP integration tests using `tokio::net::TcpListener`.
//!
//! Zero external network or public server dependencies.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustorrent::adapters::http::{HttpConfig, HttpDownloader, HttpResumeMeta, TransferEvent};
use rustorrent::domain::DownloadId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

fn temp_test_dir(label: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_nanos();
    std::env::temp_dir().join(format!("rustorrent_http_{label}_{nanos}"))
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buf = [0u8; 4096];
    let n = socket.read(&mut buf).await.expect("read request");
    String::from_utf8_lossy(&buf[..n]).to_string()
}

#[tokio::test]
async fn full_download_writes_part_and_promotes_atomically() {
    let payload = b"hello-rustorrent-http-stream-payload".to_vec();
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _req = read_http_request(&mut socket).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        socket.write_all(header.as_bytes()).await.expect("hdr");
        socket.write_all(&payload).await.expect("body");
    });

    let dir = temp_test_dir("full");
    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let url = format!("http://{addr}/sample.bin");
    let event = downloader
        .download(
            DownloadId::new(1),
            &url,
            &dir,
            "sample.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed {
            final_path,
            bytes_total,
            ..
        } => {
            assert_eq!(bytes_total, expected.len() as u64);
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
            assert!(!dir.join("sample.bin.part").exists());
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn range_resume_appends_remaining_bytes_with_valid_206() {
    let full_payload = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ".to_vec();
    let split = 10usize;
    let dir = temp_test_dir("resume_206");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("resume.bin.part"), &full_payload[..split]).expect("seed part");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let saw_range = Arc::new(AtomicBool::new(false));
    let saw_range_srv = Arc::clone(&saw_range);
    let server_payload = full_payload.clone();

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let req = read_http_request(&mut socket).await;
        if req.contains("range: bytes=10-") || req.contains("Range: bytes=10-") {
            saw_range_srv.store(true, Ordering::SeqCst);
        }
        let remaining = &server_payload[split..];
        let header = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
            split,
            server_payload.len() - 1,
            server_payload.len(),
            remaining.len()
        );
        socket.write_all(header.as_bytes()).await.expect("hdr");
        socket.write_all(remaining).await.expect("body");
    });

    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(2),
            &format!("http://{addr}/resume.bin"),
            &dir,
            "resume.bin",
            HttpResumeMeta {
                etag: Some(String::from("\"v1\"")),
                last_modified: None,
                expected_total: Some(full_payload.len() as u64),
            },
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    assert!(saw_range.load(Ordering::SeqCst));
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), full_payload);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn server_returning_200_on_range_restarts_cleanly_without_corruption() {
    let dir = temp_test_dir("restart_200");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("changed.bin.part"), b"OLD_STALE_BYTES").expect("seed stale");

    let new_payload = b"BRAND_NEW_CONTENT".to_vec();
    let expected = new_payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _req = read_http_request(&mut socket).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v2\"\r\nConnection: close\r\n\r\n",
            new_payload.len()
        );
        socket.write_all(header.as_bytes()).await.expect("hdr");
        socket.write_all(&new_payload).await.expect("body");
    });

    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(3),
            &format!("http://{addr}/changed.bin"),
            &dir,
            "changed.bin",
            HttpResumeMeta {
                etag: Some(String::from("\"v1\"")),
                last_modified: None,
                expected_total: None,
            },
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn http_404_returns_failed_and_leaves_no_final_file() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _req = read_http_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("hdr");
    });

    let dir = temp_test_dir("not_found");
    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(4),
            &format!("http://{addr}/missing.bin"),
            &dir,
            "missing.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    assert!(matches!(event, TransferEvent::Failed { .. }));
    assert!(!dir.join("missing.bin").exists());

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn existing_destination_file_is_never_overwritten() {
    let dir = temp_test_dir("no_overwrite");
    std::fs::create_dir_all(&dir).expect("mkdir");
    std::fs::write(dir.join("sample.bin"), b"ORIGINAL_DO_NOT_OVERWRITE").expect("existing");

    let new_payload = b"NEW_DOWNLOAD".to_vec();
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _req = read_http_request(&mut socket).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            new_payload.len()
        );
        socket.write_all(header.as_bytes()).await.expect("hdr");
        socket.write_all(&new_payload).await.expect("body");
    });

    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(5),
            &format!("http://{addr}/sample.bin"),
            &dir,
            "sample.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(final_path, dir.join("sample (1).bin"));
            assert_eq!(
                std::fs::read(dir.join("sample.bin")).expect("orig"),
                b"ORIGINAL_DO_NOT_OVERWRITE"
            );
            assert_eq!(std::fs::read(&final_path).expect("new"), b"NEW_DOWNLOAD");
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn throttled_download_respects_configured_rate_limit() {
    let payload = vec![0xABu8; 64 * 1024]; // 64 KiB
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _req = read_http_request(&mut socket).await;
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        socket.write_all(header.as_bytes()).await.expect("hdr");
        for chunk in payload.chunks(8192) {
            socket.write_all(chunk).await.expect("chunk");
        }
    });

    let dir = temp_test_dir("throttled");
    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (_rate_tx, rate_rx) = watch::channel(Some(128 * 1024)); // 128 KiB/s -> ~0.5s for 64 KiB
    let (tx, _rx) = mpsc::channel(32);

    let start = std::time::Instant::now();
    let event = downloader
        .download_with_limit(
            DownloadId::new(6),
            &format!("http://{addr}/throttled.bin"),
            &dir,
            "throttled.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            Some(rate_rx),
            tx,
        )
        .await;
    let elapsed = start.elapsed();

    server.await.expect("server");
    match event {
        TransferEvent::Completed {
            final_path,
            bytes_total,
            ..
        } => {
            assert_eq!(bytes_total, expected.len() as u64);
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
            assert!(
                elapsed >= std::time::Duration::from_millis(250),
                "expected throttled transfer >= 250ms, got {elapsed:?}"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_rate_limit_only_charges_bytes_received_after_enabling_it() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}/live.bin", listener.local_addr().expect("addr"));
    let dir = temp_test_dir("live_enable");
    let downloader = HttpDownloader::new().expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (rate_tx, rate_rx) = watch::channel(None);
    let (tx, mut rx) = mpsc::channel(32);
    let download = downloader.download_with_limit(
        DownloadId::new(16),
        &url,
        &dir,
        "live.bin",
        HttpResumeMeta::default(),
        cancel_rx,
        Some(rate_rx),
        tx,
    );
    let server = async {
        let (mut socket, _) = listener.accept().await.expect("accept");
        read_http_request(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
            .await
            .expect("headers");
        // Wait for the client to acknowledge the unlimited prefix. Tiny writes
        // let it emit progress even when the prefix arrives within a single tick.
        let mut prefix = vec![0xAB; 16 * 1024];
        socket.write_all(&prefix).await.expect("unlimited prefix");
        loop {
            tokio::select! {
                event = rx.recv() => {
                    let Some(TransferEvent::Progress(progress)) = event else {
                        panic!("missing progress: {event:?}");
                    };
                    if progress.bytes_done == prefix.len() as u64 {
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    socket.write_all(&[0xAB]).await.expect("progress tick");
                    prefix.push(0xAB);
                }
            }
        }
        rate_tx.send(Some(1024)).expect("set limit");
        let start = std::time::Instant::now();
        socket.write_all(&[0xCD; 256]).await.expect("limited tail");
        prefix.extend_from_slice(&[0xCD; 256]);
        (start, prefix)
    };
    let (event, (start, expected)) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(download, server)
    })
    .await
    .expect("only the 256-byte tail should be paced, not the 16 KiB prefix");
    assert!(start.elapsed() >= Duration::from_millis(200));
    assert!(
        matches!(event, TransferEvent::Completed { .. }),
        "{event:?}"
    );
    assert_eq!(std::fs::read(dir.join("live.bin")).expect("read"), expected);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn change_live_rate_limit(connections: u8, next_limit: Option<u64>) -> Duration {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let url = format!("http://{}/live.bin", listener.local_addr().expect("addr"));
    let dir = temp_test_dir(&format!("live_change_{connections}_{next_limit:?}"));
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections,
            min_segment_bytes: 1024,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (rate_tx, rate_rx) = watch::channel(Some(1));
    let (tx, _rx) = mpsc::channel(32);
    let download = downloader.download_with_limit(
        DownloadId::new(17),
        &url,
        &dir,
        "live.bin",
        HttpResumeMeta::default(),
        cancel_rx,
        Some(rate_rx),
        tx,
    );
    let payload = [0xAB; 4096];
    let server = async {
        let requests = connections + u8::from(connections > 1); // Include the range probe.
        for _ in 0..requests {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let request = read_http_request(&mut socket).await;
            let (status, body) = match parse_range_header(&request) {
                Some((start, end)) => (
                    format!("206 Partial Content\r\nContent-Range: bytes {start}-{end}/4096"),
                    &payload[start as usize..=end as usize],
                ),
                None => (String::from("200 OK"), &payload[..]),
            };
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(headers.as_bytes()).await.expect("headers");
            socket.write_all(body).await.expect("body");
        }
        // Let each worker enter the long wait at 1 byte/sec before changing the cap.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let changed_at = std::time::Instant::now();
        rate_tx.send(next_limit).expect("change limit");
        changed_at
    };
    let (event, changed_at) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(download, server)
    })
    .await
    .expect("all workers should wake when the limit changes");
    let elapsed = changed_at.elapsed();
    assert!(
        matches!(event, TransferEvent::Completed { .. }),
        "{event:?}"
    );
    assert_eq!(std::fs::read(dir.join("live.bin")).expect("read"), payload);
    let _ = std::fs::remove_dir_all(&dir);
    elapsed
}

#[tokio::test]
async fn live_rate_limit_removal_wakes_single_stream() {
    change_live_rate_limit(1, None).await;
}

#[tokio::test]
async fn live_rate_limit_removal_wakes_all_segments() {
    change_live_rate_limit(2, None).await;
}

#[tokio::test]
async fn live_rate_limit_increase_paces_remaining_bytes_across_all_segments() {
    // At 1 B/s almost the entire 4096-byte payload is still owed. At 8192 B/s
    // both segments together should take about half a second to finish.
    let elapsed = change_live_rate_limit(2, Some(8192)).await;
    assert!(
        elapsed >= Duration::from_millis(350),
        "finished in {elapsed:?}"
    );
}

#[tokio::test]
async fn retries_and_resumes_after_mid_stream_drop() {
    let payload = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz".to_vec();
    let expected = payload.clone();
    let split = 20usize;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        // First connection drops halfway through the response body.
        let (mut s1, _) = listener.accept().await.expect("accept 1");
        let _ = read_http_request(&mut s1).await;
        let hdr1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"drop-v1\"\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        s1.write_all(hdr1.as_bytes()).await.expect("hdr1");
        s1.write_all(&payload[..split]).await.expect("part1");
        drop(s1);

        // Second connection should receive Range: bytes=20- and send the remainder.
        let (mut s2, _) = listener.accept().await.expect("accept 2");
        let req2 = read_http_request(&mut s2).await;
        assert!(
            req2.to_ascii_lowercase().contains("range: bytes=20-"),
            "expected Range resume header, got: {req2}"
        );
        let remaining = &payload[split..];
        let hdr2 = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nETag: \"drop-v1\"\r\nConnection: close\r\n\r\n",
            split,
            payload.len() - 1,
            payload.len(),
            remaining.len()
        );
        s2.write_all(hdr2.as_bytes()).await.expect("hdr2");
        s2.write_all(remaining).await.expect("part2");
    });

    let dir = temp_test_dir("retry_drop");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 1,
            retry_base_delay: std::time::Duration::from_millis(20),
            max_retries: 3,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(7),
            &format!("http://{addr}/drop.bin"),
            &dir,
            "drop.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn stall_timeout_triggers_retry_and_completes() {
    let payload = b"recovered-after-stall".to_vec();
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        // First connection sends headers then stalls past the client timeout.
        let (mut s1, _) = listener.accept().await.expect("accept 1");
        let _ = read_http_request(&mut s1).await;
        let hdr1 = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"stall-v1\"\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        s1.write_all(hdr1.as_bytes()).await.expect("hdr1");
        tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        drop(s1);

        // Second connection succeeds cleanly.
        let (mut s2, _) = listener.accept().await.expect("accept 2");
        let _ = read_http_request(&mut s2).await;
        let hdr2 = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"stall-v1\"\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        s2.write_all(hdr2.as_bytes()).await.expect("hdr2");
        s2.write_all(&payload).await.expect("body");
    });

    let dir = temp_test_dir("stall_retry");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 1,
            stall_timeout: std::time::Duration::from_millis(120),
            retry_base_delay: std::time::Duration::from_millis(20),
            max_retries: 3,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(8),
            &format!("http://{addr}/stall.bin"),
            &dir,
            "stall.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
fn parse_range_header(req: &str) -> Option<(u64, u64)> {
    for line in req.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("range: bytes=") {
            let (s, e) = rest.trim().split_once('-')?;
            let start = s.parse::<u64>().ok()?;
            let end = e.parse::<u64>().ok()?;
            return Some((start, end));
        }
    }
    None
}

#[tokio::test]
async fn segmented_download_completes_faster_with_exact_bytes() {
    let payload: Vec<u8> = (0u32..16_384).map(|i| (i % 251) as u8).collect();
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv_payload = Arc::new(payload);

    let server = tokio::spawn(async move {
        // Handle probe + 4 parallel segment requests (each throttled lightly).
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&srv_payload);
            tasks.push(tokio::spawn(async move {
                let req = read_http_request(&mut socket).await;
                let (s, e) = parse_range_header(&req).unwrap_or((0, data.len() as u64 - 1));
                let s_idx = s as usize;
                let e_idx = (e as usize).min(data.len() - 1);
                let body = &data[s_idx..=e_idx];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s_idx}-{e_idx}/{}\r\nContent-Length: {}\r\nETag: \"seg-v1\"\r\nConnection: close\r\n\r\n",
                    data.len(),
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                for chunk in body.chunks(1024) {
                    let _ = socket.write_all(chunk).await;
                    if body.len() > 1 {
                        tokio::time::sleep(std::time::Duration::from_millis(8)).await;
                    }
                }
            }));
        }
        for t in tasks {
            let _ = t.await;
        }
    });

    let dir = temp_test_dir("segmented_fast");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 4,
            min_segment_bytes: 1024,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(64);

    let event = downloader
        .download(
            DownloadId::new(9),
            &format!("http://{addr}/big.bin"),
            &dir,
            "big.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed {
            final_path,
            bytes_total,
            ..
        } => {
            assert_eq!(bytes_total, expected.len() as u64);
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
            assert!(!dir.join("big.bin.part.segs").exists());
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn falls_back_to_single_stream_when_ranges_unsupported() {
    let payload = b"no-range-support-payload".to_vec();
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        // First request is the Range probe -> return 200 OK; client reuses the response in 1 RTT.
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _ = read_http_request(&mut socket).await;
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        socket.write_all(hdr.as_bytes()).await.expect("hdr");
        socket.write_all(&payload).await.expect("body");
    });

    let dir = temp_test_dir("no_range_fallback");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 4,
            min_segment_bytes: 1,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(10),
            &format!("http://{addr}/plain.bin"),
            &dir,
            "plain.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn canceling_during_silent_header_wait_pauses_promptly() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let _ = read_http_request(&mut socket).await;
        // Hold the socket open silently without ever sending response headers.
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    });

    let dir = temp_test_dir("cancel_header_wait");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 1,
            header_timeout: std::time::Duration::from_secs(10),
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let start = std::time::Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let _ = cancel_tx.send(true);
    });

    let event = downloader
        .download(
            DownloadId::new(11),
            &format!("http://{addr}/silent.bin"),
            &dir,
            "silent.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;
    let elapsed = start.elapsed();

    server.abort();
    assert!(
        matches!(event, TransferEvent::Paused { .. }),
        "got {event:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(800),
        "cancel during header wait should return promptly, took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn header_timeout_triggers_retry_and_completes() {
    let payload = b"headers-arrived-on-retry".to_vec();
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let server = tokio::spawn(async move {
        // First connection accepts and stays silent past header_timeout in its own task so
        // the server can accept the retry immediately when it arrives.
        let (mut s1, _) = listener.accept().await.expect("accept 1");
        let hold = tokio::spawn(async move {
            let _ = read_http_request(&mut s1).await;
            tokio::time::sleep(std::time::Duration::from_millis(350)).await;
        });

        // Second connection responds normally.
        let (mut s2, _) = listener.accept().await.expect("accept 2");
        let _ = read_http_request(&mut s2).await;
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        s2.write_all(hdr.as_bytes()).await.expect("hdr");
        s2.write_all(&payload).await.expect("body");
        let _ = hold.await;
    });

    let dir = temp_test_dir("header_timeout_retry");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 1,
            header_timeout: std::time::Duration::from_millis(120),
            retry_base_delay: std::time::Duration::from_millis(20),
            max_retries: 3,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(12),
            &format!("http://{addr}/slow-hdr.bin"),
            &dir,
            "slow-hdr.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn corrupted_sidecar_restarts_cleanly_without_zero_gaps() {
    let payload: Vec<u8> = (0u32..4096).map(|i| (i % 241) as u8).collect();
    let expected = payload.clone();

    let dir = temp_test_dir("corrupt_sidecar");
    std::fs::create_dir_all(&dir).expect("mkdir");
    // Seed a zero-filled .part and a tampered sidecar leaving bytes 1..1000 skipped.
    std::fs::write(dir.join("gap.bin.part"), vec![0u8; payload.len()]).expect("seed part");
    std::fs::write(
        dir.join("gap.bin.part.segs"),
        r#"{"etag":"\"gap-v1\"","last_modified":null,"total_bytes":4096,"segments":[{"start":0,"end":0,"next_offset":1},{"start":1000,"end":4095,"next_offset":1000}]}"#,
    )
    .expect("seed bad sidecar");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv_payload = Arc::new(payload);

    let server = tokio::spawn(async move {
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&srv_payload);
            tasks.push(tokio::spawn(async move {
                let req = read_http_request(&mut socket).await;
                let (s, e) = parse_range_header(&req).unwrap_or((0, data.len() as u64 - 1));
                let s_idx = s as usize;
                let e_idx = (e as usize).min(data.len() - 1);
                let body = &data[s_idx..=e_idx];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s_idx}-{e_idx}/{}\r\nContent-Length: {}\r\nETag: \"gap-v1\"\r\nConnection: close\r\n\r\n",
                    data.len(),
                    body.len()
                );
                let _ = socket.write_all(hdr.as_bytes()).await;
                let _ = socket.write_all(body).await;
            }));
        }
        for t in tasks {
            let _ = t.await;
        }
    });

    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 2,
            min_segment_bytes: 512,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(13),
            &format!("http://{addr}/gap.bin"),
            &dir,
            "gap.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
            assert!(!dir.join("gap.bin.part.segs").exists());
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn segmented_429_fallback_cleans_preallocated_part_and_avoids_416() {
    let payload: Vec<u8> = (0u32..4096).map(|i| (i % 199) as u8).collect();
    let expected = payload.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv_payload = Arc::new(payload);

    let server = tokio::spawn(async move {
        // 1) Probe bytes=0-0 -> 206
        let (mut p_sock, _) = listener.accept().await.expect("probe accept");
        let _ = read_http_request(&mut p_sock).await;
        let p_hdr = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nETag: \"fb-v1\"\r\nConnection: close\r\n\r\n",
            srv_payload.len()
        );
        let _ = p_sock.write_all(p_hdr.as_bytes()).await;
        let _ = p_sock.write_all(&srv_payload[..1]).await;
        drop(p_sock);

        // 2) Segment workers -> 429 Too Many Requests (triggers fallback)
        // 3) Fallback single-stream -> MUST NOT send Range; reject any Range with 416.
        for _ in 0..4 {
            let Ok((mut s, _)) = listener.accept().await else {
                break;
            };
            let req = read_http_request(&mut s).await;
            let has_range = req.to_ascii_lowercase().contains("range:");
            if has_range {
                let _ = s
                    .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            } else {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"fb-v1\"\r\nConnection: close\r\n\r\n",
                    srv_payload.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(&srv_payload).await;
                break;
            }
        }
    });

    let dir = temp_test_dir("fallback_429");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 2,
            min_segment_bytes: 512,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);

    let event = downloader
        .download(
            DownloadId::new(14),
            &format!("http://{addr}/fb.bin"),
            &dir,
            "fb.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;

    server.await.expect("server");
    match event {
        TransferEvent::Completed { final_path, .. } => {
            assert_eq!(std::fs::read(&final_path).expect("read"), expected);
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn segmented_200_ok_and_416_fall_back_to_single_stream_cleanly() {
    for (idx, bad_status) in [(15u64, "200 OK"), (16u64, "416 Range Not Satisfiable")] {
        let payload: Vec<u8> = (0u32..2048).map(|i| (i % 197) as u8).collect();
        let expected = payload.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv_payload = Arc::new(payload);
        let status_line = bad_status.to_owned();

        let server = tokio::spawn(async move {
            // Probe returns 206.
            let (mut p_sock, _) = listener.accept().await.expect("probe accept");
            let _ = read_http_request(&mut p_sock).await;
            let p_hdr = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nETag: \"st-v1\"\r\nConnection: close\r\n\r\n",
                srv_payload.len()
            );
            let _ = p_sock.write_all(p_hdr.as_bytes()).await;
            let _ = p_sock.write_all(&srv_payload[..1]).await;
            drop(p_sock);

            for _ in 0..4 {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut s).await;
                if req.to_ascii_lowercase().contains("range:") {
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        srv_payload.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&srv_payload).await;
                    break;
                }
            }
        });

        let dir = temp_test_dir(&format!("fallback_{idx}"));
        let downloader = HttpDownloader::with_proxy_and_config(
            None,
            HttpConfig {
                connections: 2,
                min_segment_bytes: 512,
                ..HttpConfig::default()
            },
        )
        .expect("client");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(32);

        let event = downloader
            .download(
                DownloadId::new(idx),
                &format!("http://{addr}/status.bin"),
                &dir,
                "status.bin",
                HttpResumeMeta::default(),
                cancel_rx,
                tx,
            )
            .await;

        server.await.expect("server");
        match event {
            TransferEvent::Completed { final_path, .. } => {
                assert_eq!(std::fs::read(&final_path).expect("read"), expected);
            }
            other => panic!("expected Completed for {bad_status}, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
