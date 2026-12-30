//! Deterministic local HTTP integration tests using `tokio::net::TcpListener`.
//!
//! Zero external network or public server dependencies.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rustorrent::adapters::InMemoryStore;
use rustorrent::adapters::http::{HttpConfig, HttpDownloader, HttpResumeMeta, TransferEvent};
use rustorrent::application::{AppService, LocalFileCleaner};
use rustorrent::domain::{DownloadId, DownloadStatus};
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

fn assert_promoted_output(
    path: &Path,
    reported: Option<String>,
    bytes_total: u64,
    expected: &[u8],
) {
    let expected_size = expected.len() as u64;
    assert_eq!(bytes_total, expected_size);
    let actual = LocalFileCleaner::file_identity(path, expected_size)
        .expect("inspect promoted file")
        .expect("promoted file exists");
    assert_eq!(reported, Some(actual));
    assert_eq!(std::fs::read(path).expect("read promoted file"), expected);
}

const HTTP_FIXTURE_TIMEOUT: Duration = Duration::from_secs(10);

struct ScriptedHttpServer {
    url: String,
    task: tokio::task::JoinHandle<Vec<String>>,
}

impl ScriptedHttpServer {
    async fn start(responses: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture");
        let address = listener.local_addr().expect("fixture address");
        let task = tokio::spawn(async move {
            let mut requests = Vec::with_capacity(responses.len());
            for response in responses {
                let (mut socket, _) = tokio::time::timeout(HTTP_FIXTURE_TIMEOUT, listener.accept())
                    .await
                    .expect("fixture accept timed out")
                    .expect("fixture accept");
                let request = tokio::time::timeout(HTTP_FIXTURE_TIMEOUT, async {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                        let read = socket.read(&mut chunk).await.expect("read fixture request");
                        assert!(read > 0, "request ended before its headers");
                        request.extend_from_slice(&chunk[..read]);
                        assert!(
                            request.len() <= 8192,
                            "fixture request headers exceeded limit"
                        );
                    }
                    String::from_utf8(request).expect("fixture request UTF-8")
                })
                .await
                .expect("fixture request timed out");
                requests.push(request);
                tokio::time::timeout(HTTP_FIXTURE_TIMEOUT, socket.write_all(&response))
                    .await
                    .expect("fixture response timed out")
                    .expect("write fixture response");
            }
            requests
        });
        Self {
            url: format!("http://{address}/fixture.bin"),
            task,
        }
    }

    async fn finish(mut self) -> Vec<String> {
        match tokio::time::timeout(HTTP_FIXTURE_TIMEOUT, &mut self.task).await {
            Ok(result) => result.expect("fixture task"),
            Err(_) => {
                self.task.abort();
                let _ = (&mut self.task).await;
                panic!("fixture task timed out");
            }
        }
    }
}

impl Drop for ScriptedHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn http_fixture_response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response =
        format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n").into_bytes();
    response.extend_from_slice(body);
    response
}

fn request_header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

async fn download_from_fixture(
    fixture: &ScriptedHttpServer,
    directory: &std::path::Path,
    name: &str,
    resume_meta: HttpResumeMeta,
) -> TransferEvent {
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 1,
            max_retries: 2,
            retry_base_delay: Duration::ZERO,
            ..HttpConfig::default()
        },
    )
    .expect("fixture downloader");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (events_tx, _events_rx) = mpsc::channel(8);
    tokio::time::timeout(
        HTTP_FIXTURE_TIMEOUT,
        downloader.download(
            DownloadId::new(100),
            &fixture.url,
            directory,
            name,
            resume_meta,
            cancel_rx,
            events_tx,
        ),
    )
    .await
    .expect("fixture download timed out")
}

#[tokio::test]
async fn invalid_resume_content_ranges_leave_part_unchanged() {
    for (label, range_header) in [
        ("missing", ""),
        ("malformed", "Content-Range: invalid-range\r\n"),
        ("wrong_start", "Content-Range: bytes 9-18/20\r\n"),
    ] {
        let directory = temp_test_dir(&format!("invalid_range_{label}"));
        std::fs::create_dir_all(&directory).expect("create partial directory");
        let part_path = directory.join("resume.bin.part");
        let original = b"0123456789";
        std::fs::write(&part_path, original).expect("seed partial bytes");
        let headers = format!("Content-Length: 10\r\nETag: \"v1\"\r\n{range_header}");
        let fixture = ScriptedHttpServer::start(vec![http_fixture_response(
            "206 Partial Content",
            &headers,
            b"ABCDEFGHIJ",
        )])
        .await;

        let event = download_from_fixture(
            &fixture,
            &directory,
            "resume.bin",
            HttpResumeMeta {
                etag: Some(String::from("\"v1\"")),
                last_modified: None,
                expected_total: Some(20),
            },
        )
        .await;
        let requests = fixture.finish().await;
        assert_eq!(requests.len(), 1, "{label}");
        assert_eq!(request_header(&requests[0], "range"), Some("bytes=10-"));
        match event {
            TransferEvent::Failed { error, .. } => {
                assert!(error.contains("invalid Content-Range"), "{label}: {error}");
            }
            other => panic!("expected Failed for {label}, got {other:?}"),
        }
        assert_eq!(
            std::fs::read(&part_path).expect("read partial bytes"),
            original
        );
        assert!(!directory.join("resume.bin").exists(), "{label}");
        std::fs::remove_dir_all(directory).expect("remove fixture directory");
    }
}

#[tokio::test]
async fn resume_uses_last_modified_and_prefers_etag_for_if_range() {
    let modified = "Wed, 21 Oct 2026 07:28:00 GMT";
    let payload = b"0123456789ABCDEFGHIJ";
    for (label, etag, expected_if_range) in [
        ("last_modified", None, modified),
        ("etag_precedence", Some("\"v1\""), "\"v1\""),
    ] {
        let directory = temp_test_dir(label);
        std::fs::create_dir_all(&directory).expect("create partial directory");
        std::fs::write(directory.join("resume.bin.part"), &payload[..10])
            .expect("seed partial bytes");
        let etag_header = etag.map_or_else(String::new, |value| format!("ETag: {value}\r\n"));
        let headers = format!(
            "Content-Length: 10\r\nContent-Range: bytes 10-19/20\r\nLast-Modified: {modified}\r\n{etag_header}"
        );
        let fixture = ScriptedHttpServer::start(vec![http_fixture_response(
            "206 Partial Content",
            &headers,
            &payload[10..],
        )])
        .await;

        let event = download_from_fixture(
            &fixture,
            &directory,
            "resume.bin",
            HttpResumeMeta {
                etag: etag.map(str::to_owned),
                last_modified: Some(modified.to_owned()),
                expected_total: Some(payload.len() as u64),
            },
        )
        .await;
        let requests = fixture.finish().await;
        assert_eq!(requests.len(), 1, "{label}");
        assert_eq!(request_header(&requests[0], "range"), Some("bytes=10-"));
        assert_eq!(
            request_header(&requests[0], "if-range"),
            Some(expected_if_range),
            "{label}"
        );
        match event {
            TransferEvent::Completed {
                final_path,
                bytes_total,
                ..
            } => {
                assert_eq!(bytes_total, payload.len() as u64);
                assert_eq!(
                    std::fs::read(final_path).expect("read final bytes"),
                    payload
                );
            }
            other => panic!("expected Completed for {label}, got {other:?}"),
        }
        assert!(!directory.join("resume.bin.part").exists());
        std::fs::remove_dir_all(directory).expect("remove fixture directory");
    }
}

#[tokio::test]
async fn retryable_http_statuses_stop_after_configured_retry_budget() {
    for (status, code) in [
        ("503 Service Unavailable", "503"),
        ("408 Request Timeout", "408"),
        ("429 Too Many Requests", "429"),
    ] {
        let directory = temp_test_dir(&format!("retry_budget_{code}"));
        let response =
            http_fixture_response(status, "Content-Length: 0\r\nRetry-After: 0\r\n", b"");
        let fixture = ScriptedHttpServer::start(vec![response; 3]).await;
        let event =
            download_from_fixture(&fixture, &directory, "retry.bin", HttpResumeMeta::default())
                .await;
        let requests = fixture.finish().await;
        assert_eq!(requests.len(), 3, "{status}");
        for request in requests {
            assert_eq!(request_header(&request, "range"), None, "{status}");
        }
        match event {
            TransferEvent::Failed { error, .. } => {
                assert!(error.contains(&format!("HTTP {code}")), "{status}: {error}");
            }
            other => panic!("expected Failed for {status}, got {other:?}"),
        }
        assert!(!directory.join("retry.bin").exists());
        assert!(!directory.join("retry.bin.part").exists());
        std::fs::remove_dir_all(directory).expect("remove fixture directory");
    }
}

#[tokio::test]
async fn empty_and_unknown_length_responses_finalize_exact_bytes() {
    for (label, headers, payload) in [
        ("empty", "Content-Length: 0\r\n", b"".as_slice()),
        (
            "unknown_length",
            "",
            b"body-framed-by-connection-close".as_slice(),
        ),
    ] {
        let directory = temp_test_dir(label);
        let fixture =
            ScriptedHttpServer::start(vec![http_fixture_response("200 OK", headers, payload)])
                .await;
        let event = download_from_fixture(
            &fixture,
            &directory,
            "length.bin",
            HttpResumeMeta::default(),
        )
        .await;
        assert_eq!(fixture.finish().await.len(), 1, "{label}");
        match event {
            TransferEvent::Completed {
                final_path,
                bytes_total,
                ..
            } => {
                assert_eq!(bytes_total, payload.len() as u64, "{label}");
                assert_eq!(
                    std::fs::read(final_path).expect("read final bytes"),
                    payload
                );
            }
            other => panic!("expected Completed for {label}, got {other:?}"),
        }
        assert!(!directory.join("length.bin.part").exists());
        std::fs::remove_dir_all(directory).expect("remove fixture directory");
    }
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
            http_file_identity,
            bytes_total,
            ..
        } => {
            assert_promoted_output(&final_path, http_file_identity, bytes_total, &expected);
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

    let new_payload = b"NEW_DOWNLOAD";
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
        socket.write_all(new_payload).await.expect("body");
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
        TransferEvent::Completed {
            final_path,
            http_file_identity,
            bytes_total,
            ..
        } => {
            assert_eq!(final_path, dir.join("sample (1).bin"));
            assert_promoted_output(&final_path, http_file_identity, bytes_total, new_payload);
            assert_eq!(
                std::fs::read(dir.join("sample.bin")).expect("orig"),
                b"ORIGINAL_DO_NOT_OVERWRITE"
            );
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

async fn resume_fixture(
    dir: &std::path::Path,
    addr: std::net::SocketAddr,
    connections: u8,
) -> TransferEvent {
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections,
            max_retries: 1,
            retry_base_delay: std::time::Duration::from_millis(10),
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);
    downloader
        .download(
            DownloadId::new(17),
            &format!("http://{addr}/resume.bin"),
            dir,
            "resume.bin",
            HttpResumeMeta {
                etag: Some(String::from("\"v1\"")),
                last_modified: Some(String::from("Tue, 01 Dec 2026 12:00:00 GMT")),
                expected_total: Some(8),
            },
            cancel_rx,
            tx,
        )
        .await
}

#[tokio::test]
async fn retry_keeps_prior_validators_only_after_a_validated_append() {
    for (headers, resume) in [
        ("200 OK", None),
        (
            "200 OK\r\nLast-Modified: Wed, 02 Dec 2026 12:00:00 GMT",
            Some((2, "wed, 02 dec 2026 12:00:00 gmt")),
        ),
        (
            "206 Partial Content\r\nContent-Range: bytes 3-7/8",
            Some((5, "\"v1\"")),
        ),
    ] {
        let dir = temp_test_dir("restart_validator");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("resume.bin.part"), b"old").expect("seed partial");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut first, _) = listener.accept().await.expect("first accept");
            let request = read_http_request(&mut first).await.to_ascii_lowercase();
            assert!(request.contains("range: bytes=3-"));
            assert!(request.contains("if-range: \"v1\""));
            // Close early so the retry has to decide which representation is now on disk.
            let partial =
                format!("HTTP/1.1 {headers}\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfr");
            first.write_all(partial.as_bytes()).await.expect("partial");
            drop(first);
            let (mut second, _) = listener.accept().await.expect("retry accept");
            let retry = read_http_request(&mut second).await.to_ascii_lowercase();
            second
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfresh",
                )
                .await
                .expect("response");
            retry
        });

        let event = resume_fixture(&dir, addr, 1).await;
        let retry = server.await.expect("server");
        if let Some((start, value)) = resume {
            assert!(retry.contains(&format!("range: bytes={start}-")), "{retry}");
            assert!(retry.contains(&format!("if-range: {value}")), "{retry}");
        } else {
            assert!(!retry.contains("range:"), "{retry}");
        }
        let TransferEvent::Completed { final_path, .. } = event else {
            panic!("expected Completed, got {event:?}");
        };
        assert_eq!(std::fs::read(final_path).expect("read"), b"fresh");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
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

async fn quota_without_progress(
    addr: std::net::SocketAddr,
    config: HttpConfig,
) -> (DownloadStatus, u64) {
    let dir = temp_test_dir("quota");
    let url = format!("http://{addr}/quota.bin");
    let mut service = AppService::new(InMemoryStore::new());
    let id = service.add_http_download(&url, None).expect("add");
    service.start_download(id).expect("start");
    let downloader = HttpDownloader::with_proxy_and_config(None, config).expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    // Force every progress try_send to fail regardless of how quickly the workers run.
    // The returned terminal event must carry the entire remaining payload.
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let event = downloader
        .download(
            id,
            &url,
            &dir,
            "quota.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        )
        .await;
    assert!(service.apply_transfer_event(&event));
    assert!(!service.apply_transfer_event(&event));
    std::fs::remove_dir_all(dir).expect("cleanup");
    (
        service.list_downloads()[0].status(),
        service.quota().http_down_bytes,
    )
}

const TRUNCATED: &[u8] =
    b"HTTP/1.1 200 OK\r\nContent-Length: 32\r\nConnection: close\r\n\r\n01234567890123456789";

async fn quota_after_retry(second_response: &'static [u8]) -> (DownloadStatus, u64) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        for response in [TRUNCATED, second_response] {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            socket.write_all(response).await.expect("response");
        }
    });
    let result = quota_without_progress(
        addr,
        HttpConfig {
            connections: 1,
            max_retries: 1,
            retry_base_delay: std::time::Duration::ZERO,
            ..HttpConfig::default()
        },
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("missing retry")
        .expect("server");
    result
}

#[tokio::test]
async fn failed_http_quota_counts_both_truncated_attempts() {
    assert_eq!(
        quota_after_retry(TRUNCATED).await,
        (DownloadStatus::Failed, 40)
    );
}

#[tokio::test]
async fn failed_http_quota_survives_non_retryable_status_on_retry() {
    let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(
        quota_after_retry(missing).await,
        (DownloadStatus::Failed, 20)
    );
}

async fn quota_after_interrupted_segments(fallback: Option<&'static str>) -> (DownloadStatus, u64) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        // Probe, two segment requests in either order, then an optional full retry.
        let requests = if fallback.is_some() { 4 } else { 3 };
        for _ in 0..requests {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let request = read_http_request(&mut socket).await;
            let response = match parse_range_header(&request) {
                Some((0, 0)) => String::from(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/16\r\n\
                     Content-Length: 1\r\nConnection: close\r\n\r\n0",
                ),
                Some((8, 15)) if fallback.is_some() => String::from(
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
                Some((start, end)) => {
                    let body = if fallback.is_some() {
                        "01234567"
                    } else {
                        "0123"
                    };
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/16\r\n\
                         Content-Length: 8\r\nConnection: close\r\n\r\n{body}"
                    )
                }
                None => fallback.expect("unexpected full request").to_owned(),
            };
            socket
                .write_all(response.as_bytes())
                .await
                .expect("response");
        }
    });
    let result = quota_without_progress(
        addr,
        HttpConfig {
            connections: 2,
            min_segment_bytes: 1,
            max_retries: 0,
            ..HttpConfig::default()
        },
    )
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("missing segment or fallback request")
        .expect("server");
    result
}

#[tokio::test]
async fn failed_http_quota_aggregates_interrupted_segments() {
    assert_eq!(
        quota_after_interrupted_segments(None).await,
        (DownloadStatus::Failed, 8)
    );
}

#[tokio::test]
async fn failed_http_quota_includes_discarded_segments_on_successful_fallback() {
    let success =
        "HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\n0123456789abcdef";
    assert_eq!(
        quota_after_interrupted_segments(Some(success)).await,
        (DownloadStatus::Completed, 24)
    );
}

#[tokio::test]
async fn failed_http_quota_includes_discarded_segments_on_failed_fallback() {
    let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    assert_eq!(
        quota_after_interrupted_segments(Some(missing)).await,
        (DownloadStatus::Failed, 8)
    );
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
            http_file_identity,
            bytes_total,
            ..
        } => {
            assert_promoted_output(&final_path, http_file_identity, bytes_total, &expected);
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

const SEGMENT_CHECKPOINT: &str = r#"{"etag":"\"v1\"","last_modified":null,"total_bytes":8,"segments":[{"start":0,"end":3,"next_offset":3},{"start":4,"end":7,"next_offset":4}]}"#;

#[tokio::test]
async fn segmented_resume_preserves_unrelated_cli_sidecars() {
    for (connections, part, checkpoint) in [
        (1, false, SEGMENT_CHECKPOINT),
        (4, false, "unrelated"),
        (1, true, "unrelated"),
    ] {
        let dir = temp_test_dir("unrelated_sidecars");
        std::fs::create_dir_all(&dir).expect("mkdir");
        if part {
            std::fs::write(dir.join("resume.bin.part"), b"old").expect("part");
        }
        let sidecar = dir.join("resume.bin.part.segs");
        let tmp = dir.join("resume.bin.part.segs.tmp");
        std::fs::write(&sidecar, checkpoint).expect("sidecar");
        std::fs::write(&tmp, b"unrelated temporary file").expect("tmp");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let _ = read_http_request(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfresh",
                )
                .await
                .expect("send");
        });
        let event = resume_fixture(&dir, addr, connections).await;
        server.await.expect("server");
        let TransferEvent::Completed { final_path, .. } = event else {
            panic!("expected Completed, got {event:?}");
        };
        assert_eq!(std::fs::read(final_path).expect("read"), b"fresh");
        assert_eq!(
            std::fs::read_to_string(&sidecar).expect("original sidecar"),
            checkpoint
        );
        assert_eq!(
            std::fs::read(&tmp).expect("original tmp"),
            b"unrelated temporary file"
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[tokio::test]
async fn segmented_resume_discards_sidecars_only_when_single_stream_can_restart() {
    enum Expected {
        Complete,
        CompleteFromTmpOnly,
        BadResponse,
        BlockedSidecar,
        BlockedPartial,
    }
    for (connections, status, expected) in [
        (4, "200 OK", Expected::Complete),
        (1, "200 OK", Expected::Complete),
        (1, "200 OK", Expected::CompleteFromTmpOnly),
        (4, "404 Not Found", Expected::BadResponse),
        (1, "404 Not Found", Expected::BadResponse),
        (4, "200 OK", Expected::BlockedSidecar),
        (1, "206 Partial Content", Expected::BadResponse),
        (1, "200 OK", Expected::BlockedPartial),
    ] {
        let dir = temp_test_dir("segmented_restart");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let part = dir.join("resume.bin.part");
        let sidecar = dir.join("resume.bin.part.segs");
        let tmp = dir.join("resume.bin.part.segs.tmp");
        let unrelated = dir.join("other.bin.part.segs");
        if matches!(expected, Expected::BlockedPartial) {
            std::fs::create_dir(&part).expect("block partial file open");
        } else {
            std::fs::write(&part, b"old\0\0\0\0\0").expect("preallocate");
        }
        if !matches!(expected, Expected::CompleteFromTmpOnly) {
            std::fs::write(&sidecar, SEGMENT_CHECKPOINT).expect("seed segment offsets");
        }
        if matches!(expected, Expected::BlockedSidecar) {
            std::fs::create_dir(&tmp).expect("block temporary sidecar removal");
        } else if matches!(expected, Expected::CompleteFromTmpOnly) {
            std::fs::write(&tmp, SEGMENT_CHECKPOINT).expect("retired segment offsets");
        } else {
            std::fs::write(&tmp, b"interrupted").expect("seed temporary sidecar");
        }
        std::fs::write(&unrelated, b"keep").expect("seed unrelated sidecar");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let request = read_http_request(&mut socket).await.to_ascii_lowercase();
            let range = if status == "206 Partial Content" {
                "Content-Range: bytes 3-7/8\r\n"
            } else {
                ""
            };
            let response = format!(
                "HTTP/1.1 {status}\r\n{range}Content-Length: 5\r\nConnection: close\r\n\r\nfresh"
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("response");
            request
        });

        let event = resume_fixture(&dir, addr, connections).await;
        let request = server.await.expect("server");
        if connections > 1 {
            assert!(request.contains("range: bytes=0-0"));
        } else {
            assert!(!request.contains("range:"), "preallocation is not progress");
        }
        if matches!(expected, Expected::Complete | Expected::CompleteFromTmpOnly) {
            let TransferEvent::Completed { final_path, .. } = event else {
                panic!("expected Completed, got {event:?}");
            };
            assert_eq!(std::fs::read(final_path).expect("read"), b"fresh");
            assert!(!part.exists());
            assert!(!sidecar.exists());
            assert!(!tmp.exists());
        } else {
            let TransferEvent::Failed { error, .. } = event else {
                panic!("expected Failed, got {event:?}");
            };
            let message = match expected {
                Expected::BlockedPartial => "open .part file",
                Expected::BlockedSidecar => "segment metadata",
                _ => status,
            };
            assert!(error.contains(message), "{error}");
            if matches!(expected, Expected::BlockedPartial) {
                assert!(part.is_dir());
            } else {
                assert_eq!(std::fs::read(part).expect("read"), b"old\0\0\0\0\0");
            }
            assert!(sidecar.exists());
            assert!(tmp.exists());
        }
        assert_eq!(std::fs::read(unrelated).expect("read"), b"keep");
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[tokio::test]
async fn segmented_resume_counts_only_checkpointed_bytes_on_early_cancellation() {
    for (connections, retry, part_bytes, marker, expected) in [
        (4, false, 8, "segs", 3),
        (1, true, 8, "segs", 3),
        (1, false, 8, "segs", 3),
        (4, false, 1, "segs", 0),
        (1, false, 8, "segs.tmp", 0),
    ] {
        let dir = temp_test_dir("segmented_cancel");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let part = dir.join("resume.bin.part");
        let sidecar = dir.join(format!("resume.bin.part.{marker}"));
        let data = &b"old\0\0\0\0\0"[..part_bytes];
        std::fs::write(&part, data).expect("part");
        std::fs::write(&sidecar, SEGMENT_CHECKPOINT).expect("checkpoint");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (cancel_tx, cancel_rx) = watch::channel(!retry);
        let server = tokio::spawn(async move {
            if retry {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let _ = read_http_request(&mut socket).await;
                socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.expect("send");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                cancel_tx.send(true).expect("cancel during backoff");
            }
        });
        let downloader = HttpDownloader::with_proxy_and_config(
            None,
            HttpConfig {
                connections,
                max_retries: 1,
                ..HttpConfig::default()
            },
        )
        .expect("client");
        let (tx, _rx) = mpsc::channel(8);
        let event = downloader
            .download(
                DownloadId::new(18),
                &format!("http://{addr}/resume.bin"),
                &dir,
                "resume.bin",
                HttpResumeMeta::default(),
                cancel_rx,
                tx,
            )
            .await;
        server.await.expect("server");
        assert!(
            matches!(
                event,
                TransferEvent::Paused {
                    bytes_done,
                    downloaded_delta: 0,
                    ..
                } if bytes_done == expected
            ),
            "got {event:?}"
        );
        assert_eq!(std::fs::read(&part).expect("part"), data);
        assert_eq!(
            std::fs::read_to_string(&sidecar).expect("checkpoint"),
            SEGMENT_CHECKPOINT
        );
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}

#[tokio::test]
async fn segmented_resume_only_reuses_offsets_for_a_full_preallocation() {
    for (seed, block_checkpoint) in [
        (Some(&b"a"[..]), false),
        (None, true),
        (Some(&b"abc\0\0\0\0\0"[..]), false),
    ] {
        let dir = temp_test_dir("segmented_truncated");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let part = dir.join("resume.bin.part");
        let sidecar = dir.join("resume.bin.part.segs");
        let tmp = dir.join("resume.bin.part.segs.tmp");
        if let Some(data) = seed {
            std::fs::write(&part, data).expect("seed part");
        }
        std::fs::write(&sidecar, SEGMENT_CHECKPOINT).expect("checkpoint");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let mut ranges = Vec::new();
            for _ in 0..(3 + usize::from(block_checkpoint)) {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let request = read_http_request(&mut socket).await;
                let (start, end) = parse_range_header(&request).expect("range");
                let body = &"abcdefgh"[start as usize..=end as usize];
                let response = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/8\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.expect("send");
                if end > 0 {
                    ranges.push((start, end));
                }
            }
            ranges.sort();
            ranges
        });
        let downloader = HttpDownloader::with_proxy_and_config(
            None,
            HttpConfig {
                connections: 2,
                min_segment_bytes: 1,
                max_retries: 0,
                ..HttpConfig::default()
            },
        )
        .expect("client");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, _rx) = mpsc::channel(8);
        let url = format!("http://{addr}/resume.bin");
        if block_checkpoint {
            std::fs::create_dir(&tmp).expect("block checkpoint");
            let event = downloader
                .download(
                    DownloadId::new(19),
                    &url,
                    &dir,
                    "resume.bin",
                    HttpResumeMeta::default(),
                    cancel_rx.clone(),
                    tx.clone(),
                )
                .await;
            assert!(
                matches!(event, TransferEvent::Failed { .. }),
                "got {event:?}"
            );
            assert!(
                !part.exists(),
                "failed checkpoint left a false preallocation"
            );
            std::fs::remove_dir(&tmp).expect("unblock checkpoint");
        }
        let event = downloader
            .download(
                DownloadId::new(19),
                &url,
                &dir,
                "resume.bin",
                HttpResumeMeta::default(),
                cancel_rx,
                tx,
            )
            .await;
        let TransferEvent::Completed { final_path, .. } = event else {
            panic!("expected Completed, got {event:?}");
        };
        assert_eq!(std::fs::read(final_path).expect("read"), b"abcdefgh");
        let start = if seed.is_some_and(|s| s.len() == 8) {
            3
        } else {
            0
        };
        assert_eq!(server.await.expect("server"), [(start, 3), (4, 7)]);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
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
async fn exhausted_segment_retry_still_allows_sibling_fallback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let mut ranges = Vec::new();
        for _ in 0..5 {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let request = read_http_request(&mut socket).await;
            let range = parse_range_header(&request);
            let response = match range {
                Some((0, 0)) => {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/16\r\n\
                     Content-Length: 1\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n0"
                }
                // Truncate the first segment. Its one retry must start at the flushed offset.
                Some((0, 7)) => {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-7/16\r\n\
                     Content-Length: 8\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n0123"
                }
                Some((4, 7)) => {
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                }
                Some((8, 15)) => {
                    "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                }
                None => {
                    assert!(!request.to_ascii_lowercase().contains("range:"));
                    ranges.sort_unstable();
                    assert_eq!(ranges, [(0, 0), (0, 7), (4, 7), (8, 15)]);
                    "HTTP/1.1 200 OK\r\nContent-Length: 16\r\nConnection: close\r\n\r\n0123456789abcdef"
                }
                other => panic!("unexpected range {other:?}"),
            };
            ranges.extend(range);
            socket.write_all(response.as_bytes()).await.expect("reply");
        }
    });

    let dir = temp_test_dir("retry_fallback");
    let downloader = HttpDownloader::with_proxy_and_config(
        None,
        HttpConfig {
            connections: 2,
            min_segment_bytes: 1,
            max_retries: 1,
            retry_base_delay: std::time::Duration::ZERO,
            ..HttpConfig::default()
        },
    )
    .expect("client");
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let (tx, _rx) = mpsc::channel(32);
    let event = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        downloader.download(
            DownloadId::new(17),
            &format!("http://{addr}/retry.bin"),
            &dir,
            "retry.bin",
            HttpResumeMeta::default(),
            cancel_rx,
            tx,
        ),
    )
    .await
    .expect("download timeout");
    let TransferEvent::Completed { final_path, .. } = event else {
        panic!("expected successful fallback, got {event:?}");
    };
    server.await.expect("server");
    assert_eq!(
        std::fs::read(final_path).expect("read"),
        b"0123456789abcdef"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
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
        let dir = temp_test_dir(&format!("fallback_{idx}"));
        let sidecar = dir.join("status.bin.part.segs");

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

            for attempt in 0..4 {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut s).await;
                if req.to_ascii_lowercase().contains("range:") {
                    if attempt == 0 && status_line.starts_with("416") {
                        // Losing the on-disk marker cannot make the preallocation contiguous.
                        std::fs::remove_file(&sidecar).expect("remove checkpoint during transfer");
                    }
                    let resp = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    if parse_range_header(&req).is_none() {
                        break;
                    }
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
