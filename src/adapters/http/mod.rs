//! HTTP/HTTPS download adapter with segmented transfers and validated `Range` resume.
//!
//! Safety & correctness invariants:
//! - Only `http` and `https` URLs are accepted.
//! - Payloads stream directly to a `.part` file (never buffered in RAM).
//! - Resume sends `Range` + `If-Range` only when a validator (`ETag` or `Last-Modified`) is known.
//! - If the server returns `200 OK` (range ignored / validator changed), `.part` is truncated and
//!   restarted from byte 0 so incompatible bytes are never appended.
//! - Completed `.part` files are promoted atomically without replacing an existing file.
//! - Quota follows received chunks across attempts, independently of successful disk writes.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER,
};
use serde::{Deserialize, Serialize};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, mpsc, watch};
use url::Url;

use crate::domain::network::{screen_remote_http_url, validate_proxy_url};
use crate::domain::{DownloadId, plan_http_segments, promote_part_file, sanitize_filename};
pub use crate::domain::{HttpResumeMeta, TransferEvent, TransferProgress};

const SINGLE_STREAM_BUF_BYTES: usize = 512 * 1024;
const SEGMENT_BUF_BYTES: usize = 256 * 1024;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// Redirect policy that re-applies the SSRF screen to every hop.
///
/// The initial target is screened by the caller, but a `3xx` response could otherwise steer a
/// transfer onto a loopback, private, link-local, metadata or other reserved address. Every
/// redirect target is re-checked against [`screen_remote_http_url`] and the chain is bounded at
/// ten hops (issue #32).
fn ssrf_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        if screen_remote_http_url(attempt.url().as_str()).is_err() {
            return attempt.error("redirect target blocked by remote network policy");
        }
        attempt.follow()
    })
}

/// Tuning options controlling HTTP/HTTPS stability, retries, and segmented downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpConfig {
    /// Maximum parallel `Range` connections for large files (`1..=8`).
    pub connections: u8,
    /// Maximum time to wait for HTTP response headers before retrying.
    pub header_timeout: Duration,
    /// Maximum silence between received chunks before treating the stream as stalled.
    pub stall_timeout: Duration,
    /// Maximum retry attempts after transient connect, stream, stall, or 5xx/429 errors.
    pub max_retries: u8,
    /// Base delay for exponential backoff (`base * 2^attempt`).
    pub retry_base_delay: Duration,
    /// Minimum payload size in bytes required before enabling segmented downloads.
    pub min_segment_bytes: u64,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            connections: 4,
            header_timeout: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(30),
            max_retries: 5,
            retry_base_delay: Duration::from_secs(1),
            min_segment_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Reused async HTTP/HTTPS client wrapper for streaming downloads.
#[derive(Clone)]
pub struct HttpDownloader {
    client: reqwest::Client,
    config: HttpConfig,
}

impl HttpDownloader {
    /// Builds a configured [`HttpDownloader`] with bounded redirects and connect timeout.
    ///
    /// # Errors
    ///
    /// Returns an error string if the underlying TLS/HTTP client cannot be initialized.
    pub fn new() -> Result<Self, String> {
        Self::with_proxy_and_config(None, HttpConfig::default())
    }

    /// Builds a configured [`HttpDownloader`] routing HTTP/HTTPS requests through `proxy_url`
    /// when supplied.
    ///
    /// Fails closed if a `socks5://` proxy URL is supplied so HTTP transfers never bypass a
    /// configured proxy policy.
    ///
    /// # Errors
    ///
    /// Returns an error string if `proxy_url` is invalid, uses `socks5://`, or client setup fails.
    pub fn with_proxy(proxy_url: Option<&str>) -> Result<Self, String> {
        Self::with_proxy_and_config(proxy_url, HttpConfig::default())
    }

    /// Builds a configured [`HttpDownloader`] with explicit proxy policy and [`HttpConfig`].
    ///
    /// # Errors
    ///
    /// Returns an error string if `proxy_url` is invalid, uses `socks5://`, or client setup fails.
    pub fn with_proxy_and_config(
        proxy_url: Option<&str>,
        config: HttpConfig,
    ) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .redirect(ssrf_redirect_policy())
            .connect_timeout(Duration::from_secs(15))
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(30))
            .pool_idle_timeout(Duration::from_secs(90));

        if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
            let normalized = validate_proxy_url(raw)?;
            if normalized.starts_with("socks5://") || normalized.starts_with("socks5h://") {
                return Err(String::from(
                    "HTTP downloads require an http:// or https:// proxy URL (SOCKS5 proxy applies to BitTorrent); refusing to bypass proxy",
                ));
            }
            let proxy = reqwest::Proxy::all(&normalized)
                .map_err(|err| format!("failed to configure HTTP proxy: {err}"))?;
            builder = builder.proxy(proxy);
        }

        let client = builder
            .build()
            .map_err(|err| format!("failed to build HTTP client: {err}"))?;
        Ok(Self {
            client,
            config: HttpConfig {
                connections: config.connections.clamp(1, 8),
                ..config
            },
        })
    }

    /// Streams `url` into `save_dir` via a `.part` file, supporting validated `Range` resume.
    ///
    /// Returns the terminal [`TransferEvent`] (`Completed`, `Paused`, or `Failed`) and also sends
    /// throttled [`TransferEvent::Progress`] updates on `events_tx` using `try_send` so a busy
    /// UI never stalls network I/O.
    #[allow(clippy::too_many_arguments)]
    pub async fn download(
        &self,
        id: DownloadId,
        url: &str,
        save_dir: &Path,
        suggested_name: &str,
        resume_meta: HttpResumeMeta,
        cancel_rx: watch::Receiver<bool>,
        events_tx: mpsc::Sender<TransferEvent>,
    ) -> TransferEvent {
        self.download_with_limit(
            id,
            url,
            save_dir,
            suggested_name,
            resume_meta,
            cancel_rx,
            None,
            events_tx,
        )
        .await
    }

    /// Streams `url` into `save_dir` with an optional live speed limit (`bytes/sec`).
    ///
    /// Each download shares one pacing window across its streams. A new positive
    /// limit applies immediately to the remaining bytes in each wait. Zero and
    /// `None` release all waits. Closing the rate channel retains its last setting.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_with_limit(
        &self,
        id: DownloadId,
        url: &str,
        save_dir: &Path,
        suggested_name: &str,
        resume_meta: HttpResumeMeta,
        cancel_rx: watch::Receiver<bool>,
        rate_limit_rx: Option<watch::Receiver<Option<u64>>>,
        events_tx: mpsc::Sender<TransferEvent>,
    ) -> TransferEvent {
        self.download_to_part(
            id,
            url,
            save_dir,
            None,
            suggested_name,
            resume_meta,
            cancel_rx,
            rate_limit_rx,
            events_tx,
        )
        .await
    }

    /// The desktop supplies its persisted per-task partial. The CLI uses a shared display name
    /// and cannot assume that arbitrary neighboring files belong to this transfer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn download_to_part(
        &self,
        id: DownloadId,
        url: &str,
        save_dir: &Path,
        owned_part: Option<&Path>,
        suggested_name: &str,
        resume_meta: HttpResumeMeta,
        mut cancel_rx: watch::Receiver<bool>,
        rate_limit_rx: Option<watch::Receiver<Option<u64>>>,
        events_tx: mpsc::Sender<TransferEvent>,
    ) -> TransferEvent {
        let terminal = self
            .download_inner(
                id,
                url,
                save_dir,
                owned_part,
                suggested_name,
                resume_meta,
                &mut cancel_rx,
                rate_limit_rx.as_ref(),
                &events_tx,
            )
            .await;
        let _ = events_tx.send(terminal.clone()).await;
        terminal
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_inner(
        &self,
        id: DownloadId,
        url: &str,
        save_dir: &Path,
        owned_part: Option<&Path>,
        suggested_name: &str,
        resume_meta: HttpResumeMeta,
        cancel_rx: &mut watch::Receiver<bool>,
        rate_limit_rx: Option<&watch::Receiver<Option<u64>>>,
        events_tx: &mpsc::Sender<TransferEvent>,
    ) -> TransferEvent {
        let parsed = match Url::parse(url.trim()) {
            Ok(u) if u.scheme() == "http" || u.scheme() == "https" => u,
            Ok(u) => {
                return TransferEvent::Failed {
                    id,
                    error: format!("unsupported URL scheme '{}'", u.scheme()),
                    downloaded_delta: 0,
                };
            }
            Err(err) => {
                return TransferEvent::Failed {
                    id,
                    error: format!("invalid URL: {err}"),
                    downloaded_delta: 0,
                };
            }
        };

        if let Err(err) = fs::create_dir_all(save_dir).await {
            return TransferEvent::Failed {
                id,
                error: format!("failed to create save directory: {err}"),
                downloaded_delta: 0,
            };
        }

        let safe_name = sanitize_filename(suggested_name);
        let default_part = save_dir.join(format!("{safe_name}.part"));
        let part_path = owned_part.unwrap_or(&default_part);
        let sidecar_path = part_path.with_extension("part.segs");
        let mut current_meta = resume_meta;
        let part_len = partial_file_len(part_path).await;
        let has_part = part_len.is_some_and(|len| len > 0);
        let mut pending_sidecar =
            PendingSidecar::inspect(&sidecar_path, part_len, owned_part.is_some()).await;
        let has_validator = current_meta.etag.is_some() || current_meta.last_modified.is_some();
        let mut initial_response: Option<reqwest::Response> = None;
        let mut unreported_downloaded: u64 = 0;

        if self.config.connections > 1
            && (pending_sidecar.is_some() || !(has_part && has_validator))
        {
            match self.probe_range_support(&parsed, cancel_rx).await {
                ProbeOutcome::Canceled => {
                    return TransferEvent::Paused {
                        id,
                        bytes_done: saved_progress(part_path, pending_sidecar.as_ref()).await,
                        resume_meta: current_meta,
                        downloaded_delta: 0,
                    };
                }
                ProbeOutcome::Segmented(probe)
                    if probe.total_bytes >= self.config.min_segment_bytes =>
                {
                    match self
                        .download_segmented(
                            id,
                            &parsed,
                            save_dir,
                            &safe_name,
                            part_path,
                            &sidecar_path,
                            pending_sidecar.and_then(|pending| pending.checkpoint),
                            &probe,
                            &mut current_meta,
                            cancel_rx,
                            rate_limit_rx,
                            events_tx,
                        )
                        .await
                    {
                        SegmentRunOutcome::Terminal(ev) => return ev,
                        SegmentRunOutcome::FallbackSingleStream {
                            checkpoint,
                            downloaded_delta,
                        } => {
                            unreported_downloaded = downloaded_delta;
                            pending_sidecar = Some(PendingSidecar {
                                cleanup: Some(&sidecar_path),
                                checkpoint: Some(checkpoint),
                            });
                        }
                    }
                }
                ProbeOutcome::ReuseResponse(resp) => {
                    initial_response = Some(resp);
                }
                ProbeOutcome::Segmented(_) | ProbeOutcome::RetryFresh => {}
            }
        }

        let mut attempt: u8 = 0;

        loop {
            match self
                .single_stream_attempt(
                    id,
                    &parsed,
                    save_dir,
                    &safe_name,
                    part_path,
                    &mut pending_sidecar,
                    &mut current_meta,
                    &mut unreported_downloaded,
                    initial_response.take(),
                    cancel_rx,
                    rate_limit_rx,
                    events_tx,
                )
                .await
            {
                AttemptOutcome::Terminal(ev) => return ev,
                AttemptOutcome::Retryable { error, retry_after } => {
                    if attempt >= self.config.max_retries {
                        return TransferEvent::Failed {
                            id,
                            error,
                            downloaded_delta: unreported_downloaded,
                        };
                    }
                    let delay = retry_delay(attempt, self.config.retry_base_delay, retry_after);
                    attempt = attempt.saturating_add(1);
                    if sleep_cancelable(delay, cancel_rx).await {
                        return TransferEvent::Paused {
                            id,
                            bytes_done: saved_progress(part_path, pending_sidecar.as_ref()).await,
                            resume_meta: current_meta,
                            downloaded_delta: unreported_downloaded,
                        };
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn single_stream_attempt(
        &self,
        id: DownloadId,
        parsed: &Url,
        save_dir: &Path,
        safe_name: &str,
        part_path: &Path,
        pending_sidecar: &mut Option<PendingSidecar<'_>>,
        resume_meta: &mut HttpResumeMeta,
        unreported_downloaded: &mut u64,
        preopened_response: Option<reqwest::Response>,
        cancel_rx: &mut watch::Receiver<bool>,
        rate_limit_rx: Option<&watch::Receiver<Option<u64>>>,
        events_tx: &mpsc::Sender<TransferEvent>,
    ) -> AttemptOutcome {
        // A preallocated segmented file can contain gaps even when it has its final length.
        let bytes_done = saved_progress(part_path, pending_sidecar.as_ref()).await;
        let existing_len = if pending_sidecar.is_some() {
            0
        } else {
            bytes_done
        };
        let (response, attempted_resume) = match self
            .open_single_stream_response(
                id,
                parsed,
                existing_len,
                bytes_done,
                resume_meta,
                *unreported_downloaded,
                preopened_response,
                cancel_rx,
            )
            .await
        {
            Ok(pair) => pair,
            Err(outcome) => return outcome,
        };

        let (append_mode, initial_done, expected_total) = match resolve_single_stream_plan(
            id,
            &response,
            existing_len,
            attempted_resume,
            *unreported_downloaded,
        ) {
            Ok(plan) => plan,
            Err(outcome) => return outcome,
        };

        if pending_sidecar.is_some() && response.status() != StatusCode::OK {
            return AttemptOutcome::Terminal(TransferEvent::Failed {
                id,
                error: format!(
                    "cannot restart segmented download with HTTP {}",
                    response.status()
                ),
                downloaded_delta: *unreported_downloaded,
            });
        }
        let cleanup = pending_sidecar.as_ref().and_then(|pending| pending.cleanup);
        let file = match open_single_stream_file(part_path, append_mode, cleanup).await {
            Ok(file) => file,
            Err(error) => {
                return AttemptOutcome::Terminal(TransferEvent::Failed {
                    id,
                    error,
                    downloaded_delta: *unreported_downloaded,
                });
            }
        };
        *pending_sidecar = None;
        // A fresh response may represent different content, even if it omits validators.
        if !append_mode {
            *resume_meta = HttpResumeMeta::default();
        }

        let resp_etag = header_str(response.headers(), ETAG);
        let resp_last_mod = header_str(response.headers(), LAST_MODIFIED);
        *resume_meta = HttpResumeMeta {
            etag: resp_etag.or_else(|| resume_meta.etag.take()),
            last_modified: resp_last_mod.or_else(|| resume_meta.last_modified.take()),
            expected_total,
        };

        let bytes_done = match self
            .stream_single_stream_body(
                id,
                response,
                file,
                initial_done,
                expected_total,
                resume_meta,
                unreported_downloaded,
                cancel_rx,
                rate_limit_rx,
                events_tx,
            )
            .await
        {
            Ok(done) => done,
            Err(outcome) => return outcome,
        };

        finalize_single_stream_file(
            id,
            part_path,
            save_dir,
            safe_name,
            bytes_done,
            expected_total,
            unreported_downloaded,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_single_stream_response(
        &self,
        id: DownloadId,
        parsed: &Url,
        existing_len: u64,
        bytes_done: u64,
        resume_meta: &HttpResumeMeta,
        unreported_downloaded: u64,
        preopened_response: Option<reqwest::Response>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(reqwest::Response, bool), AttemptOutcome> {
        let (response, attempted_resume) = if let Some(resp) = preopened_response {
            (resp, false)
        } else {
            let validator = resume_meta
                .etag
                .as_deref()
                .or(resume_meta.last_modified.as_deref());
            let mut request = self.client.get(parsed.clone());
            let attempted_resume = existing_len > 0 && validator.is_some();
            if let Some(val) = validator
                && existing_len > 0
            {
                request = request
                    .header(RANGE, format!("bytes={existing_len}-"))
                    .header(IF_RANGE, val);
            }
            match send_request_cancelable(request, self.config.header_timeout, cancel_rx).await {
                SendOutcome::Response(resp) => (resp, attempted_resume),
                SendOutcome::Canceled => {
                    return Err(AttemptOutcome::Terminal(TransferEvent::Paused {
                        id,
                        bytes_done,
                        resume_meta: resume_meta.clone(),
                        downloaded_delta: unreported_downloaded,
                    }));
                }
                SendOutcome::TimedOut => {
                    return Err(AttemptOutcome::Retryable {
                        error: format!(
                            "timed out after {}s waiting for response headers",
                            self.config.header_timeout.as_secs()
                        ),
                        retry_after: None,
                    });
                }
                SendOutcome::Failed(err) => {
                    return Err(AttemptOutcome::Retryable {
                        error: format!("request failed: {err}"),
                        retry_after: None,
                    });
                }
            }
        };

        let status = response.status();
        if status.is_success() {
            return Ok((response, attempted_resume));
        }
        let err = format!("server returned HTTP {status}");
        if is_retryable_status(status) {
            return Err(AttemptOutcome::Retryable {
                error: err,
                retry_after: parse_retry_after_secs(response.headers()),
            });
        }
        Err(AttemptOutcome::Terminal(TransferEvent::Failed {
            id,
            error: err,
            downloaded_delta: unreported_downloaded,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_single_stream_body(
        &self,
        id: DownloadId,
        mut response: reqwest::Response,
        raw_file: fs::File,
        mut bytes_done: u64,
        expected_total: Option<u64>,
        resume_meta: &HttpResumeMeta,
        unreported_downloaded: &mut u64,
        cancel_rx: &mut watch::Receiver<bool>,
        rate_limit_rx: Option<&watch::Receiver<Option<u64>>>,
        events_tx: &mpsc::Sender<TransferEvent>,
    ) -> Result<u64, AttemptOutcome> {
        let mut file = BufWriter::with_capacity(SINGLE_STREAM_BUF_BYTES, raw_file);
        let mut last_tick = Instant::now();
        let mut last_flush = Instant::now();
        let mut bytes_since_tick: u64 = 0;
        let pacer = Mutex::new(SharedPacer::new());
        let mut rate_limit_rx = rate_limit_rx.cloned();

        loop {
            let chunk =
                match read_next_chunk(&mut response, self.config.stall_timeout, cancel_rx).await {
                    ChunkStep::Canceled => {
                        flush_single_stream(&mut file, id, *unreported_downloaded).await?;
                        return Err(AttemptOutcome::Terminal(TransferEvent::Paused {
                            id,
                            bytes_done,
                            resume_meta: resume_meta.clone(),
                            downloaded_delta: *unreported_downloaded,
                        }));
                    }
                    ChunkStep::Stalled => {
                        flush_single_stream(&mut file, id, *unreported_downloaded).await?;
                        return Err(AttemptOutcome::Retryable {
                            error: format!(
                                "download stalled for {}s without receiving data",
                                self.config.stall_timeout.as_secs()
                            ),
                            retry_after: None,
                        });
                    }
                    ChunkStep::StreamErr(err) => {
                        flush_single_stream(&mut file, id, *unreported_downloaded).await?;
                        return Err(AttemptOutcome::Retryable {
                            error: format!("stream interrupted: {err}"),
                            retry_after: None,
                        });
                    }
                    ChunkStep::Eof => break,
                    ChunkStep::Chunk(c) => c,
                };

            let len = chunk.as_ref().len() as u64;
            *unreported_downloaded = unreported_downloaded.saturating_add(len);
            file.write_all(chunk.as_ref()).await.map_err(|err| {
                AttemptOutcome::Terminal(TransferEvent::Failed {
                    id,
                    error: format!("disk write failed: {err}"),
                    downloaded_delta: *unreported_downloaded,
                })
            })?;
            bytes_done = bytes_done.saturating_add(len);
            bytes_since_tick = bytes_since_tick.saturating_add(len);

            if last_flush.elapsed() >= FLUSH_INTERVAL {
                flush_single_stream(&mut file, id, *unreported_downloaded).await?;
                last_flush = Instant::now();
            }

            if pace_chunk(len, &pacer, rate_limit_rx.as_mut(), cancel_rx).await {
                flush_single_stream(&mut file, id, *unreported_downloaded).await?;
                return Err(AttemptOutcome::Terminal(TransferEvent::Paused {
                    id,
                    bytes_done,
                    resume_meta: resume_meta.clone(),
                    downloaded_delta: *unreported_downloaded,
                }));
            }

            emit_single_stream_progress(
                id,
                bytes_done,
                expected_total,
                &mut last_tick,
                &mut bytes_since_tick,
                unreported_downloaded,
                events_tx,
            );
        }

        flush_single_stream(&mut file, id, *unreported_downloaded).await?;
        Ok(bytes_done)
    }
}

async fn flush_single_stream(
    file: &mut BufWriter<fs::File>,
    id: DownloadId,
    downloaded_delta: u64,
) -> Result<(), AttemptOutcome> {
    file.flush().await.map_err(|err| {
        AttemptOutcome::Terminal(TransferEvent::Failed {
            id,
            error: format!("disk flush failed: {err}"),
            downloaded_delta,
        })
    })
}

enum ChunkStep<T> {
    Chunk(T),
    Eof,
    Canceled,
    Stalled,
    StreamErr(reqwest::Error),
}

async fn read_next_chunk(
    response: &mut reqwest::Response,
    stall_timeout: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> ChunkStep<impl AsRef<[u8]> + use<>> {
    let chunk_step = loop {
        if *cancel_rx.borrow() {
            return ChunkStep::Canceled;
        }
        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return ChunkStep::Canceled;
                }
            }
            timed = tokio::time::timeout(stall_timeout, response.chunk()) => break timed,
        }
    };
    match chunk_step {
        Err(_) => ChunkStep::Stalled,
        Ok(Ok(Some(chunk))) => ChunkStep::Chunk(chunk),
        Ok(Ok(None)) => ChunkStep::Eof,
        Ok(Err(err)) => ChunkStep::StreamErr(err),
    }
}

fn header_str(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}

fn resolve_single_stream_plan(
    id: DownloadId,
    response: &reqwest::Response,
    existing_len: u64,
    attempted_resume: bool,
    unreported_downloaded: u64,
) -> Result<(bool, u64, Option<u64>), AttemptOutcome> {
    let content_len = response
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    if response.status() == StatusCode::PARTIAL_CONTENT && attempted_resume {
        let range_hdr = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        return match range_hdr.and_then(parse_content_range_start) {
            Some((start, range_total)) if start == existing_len => {
                let total =
                    range_total.or_else(|| content_len.map(|rem| existing_len.saturating_add(rem)));
                Ok((true, existing_len, total))
            }
            _ => Err(AttemptOutcome::Terminal(TransferEvent::Failed {
                id,
                downloaded_delta: unreported_downloaded,
                error: String::from(
                    "server returned 206 Partial Content with invalid Content-Range",
                ),
            })),
        };
    }
    Ok((false, 0, content_len))
}

async fn open_single_stream_file(
    part_path: &Path,
    append_mode: bool,
    pending_sidecar: Option<&Path>,
) -> Result<fs::File, String> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .append(append_mode)
        .truncate(!append_mode && pending_sidecar.is_none())
        .open(part_path)
        .await
        .map_err(|err| format!("failed to open .part file: {err}"))?;
    if let Some(sidecar) = pending_sidecar {
        // A crash before truncation must leave a marker that the preallocation has gaps.
        // Only the main sidecar is eligible for offset reuse, never the temporary file.
        let tmp = sidecar.with_extension("segs.tmp");
        if sidecar.is_dir() || tmp.is_dir() {
            return Err(String::from("a directory blocks segment metadata cleanup"));
        }
        if let Err(err) = fs::rename(sidecar, &tmp).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!("failed to retire segment metadata: {err}"));
        }
        file.set_len(0)
            .await
            .map_err(|err| format!("failed to truncate .part file: {err}"))?;
        fs::remove_file(tmp)
            .await
            .map_err(|err| format!("failed to delete obsolete segment metadata: {err}"))?;
    }
    Ok(file)
}
fn emit_single_stream_progress(
    id: DownloadId,
    bytes_done: u64,
    expected_total: Option<u64>,
    last_tick: &mut Instant,
    bytes_since_tick: &mut u64,
    unreported_downloaded: &mut u64,
    events_tx: &mpsc::Sender<TransferEvent>,
) {
    let elapsed = last_tick.elapsed();
    if elapsed < Duration::from_millis(150) {
        return;
    }
    let secs = elapsed.as_secs_f64().max(0.001);
    let speed = (*bytes_since_tick as f64 / secs) as u64;
    let delta = std::mem::take(unreported_downloaded);
    if events_tx
        .try_send(TransferEvent::Progress(TransferProgress {
            id,
            bytes_done,
            bytes_total: expected_total,
            speed_bytes_per_sec: speed,
            downloaded_delta: delta,
            is_checking: false,
        }))
        .is_err()
    {
        *unreported_downloaded = unreported_downloaded.saturating_add(delta);
    }
    *last_tick = Instant::now();
    *bytes_since_tick = 0;
}

fn promoted_identity(metadata: Option<std::fs::Metadata>, bytes: u64) -> Option<String> {
    // Missing metadata prevents automatic deletion, but a published file is still complete.
    crate::application::LocalFileCleaner::metadata_identity(&metadata?, bytes).ok()
}

async fn finalize_single_stream_file(
    id: DownloadId,
    part_path: &Path,
    save_dir: &Path,
    safe_name: &str,
    bytes_done: u64,
    expected_total: Option<u64>,
    unreported_downloaded: &mut u64,
) -> AttemptOutcome {
    if let Some(expected) = expected_total
        && bytes_done != expected
    {
        return AttemptOutcome::Retryable {
            error: format!("truncated download: expected {expected} bytes, got {bytes_done}"),
            retry_after: None,
        };
    }

    let part_owned = part_path.to_path_buf();
    let save_owned = save_dir.to_path_buf();
    let name_owned = safe_name.to_owned();
    let file = match tokio::task::spawn_blocking(move || {
        promote_part_file(&part_owned, &save_owned, &name_owned)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(error)) => {
            return AttemptOutcome::Terminal(TransferEvent::Failed {
                id,
                error,
                downloaded_delta: *unreported_downloaded,
            });
        }
        Err(err) => {
            return AttemptOutcome::Terminal(TransferEvent::Failed {
                id,
                error: format!("failed to finalize file: {err}"),
                downloaded_delta: *unreported_downloaded,
            });
        }
    };

    AttemptOutcome::Terminal(TransferEvent::Completed {
        id,
        final_path: file.path,
        http_file_identity: promoted_identity(file.metadata, bytes_done),
        bytes_total: bytes_done,
        downloaded_delta: std::mem::take(unreported_downloaded),
    })
}

enum AttemptOutcome {
    Terminal(TransferEvent),
    Retryable {
        error: String,
        retry_after: Option<Duration>,
    },
}

fn is_retryable_status(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
}

fn parse_retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.min(60)))
}

fn retry_delay(attempt: u8, base_delay: Duration, retry_after: Option<Duration>) -> Duration {
    if let Some(after) = retry_after {
        return after;
    }
    let shift = u32::from(attempt.min(4));
    base_delay.saturating_mul(1u32 << shift)
}

async fn sleep_cancelable(duration: Duration, cancel_rx: &mut watch::Receiver<bool>) -> bool {
    if duration.is_zero() {
        return *cancel_rx.borrow();
    }
    tokio::select! {
        _ = cancel_rx.changed() => *cancel_rx.borrow(),
        _ = tokio::time::sleep(duration) => false,
    }
}

struct RangeProbe {
    total_bytes: u64,
    etag: Option<String>,
    last_modified: Option<String>,
}

enum SegmentRunOutcome {
    Terminal(TransferEvent),
    FallbackSingleStream {
        checkpoint: SegmentSidecar,
        downloaded_delta: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SegmentSidecar {
    etag: Option<String>,
    last_modified: Option<String>,
    total_bytes: u64,
    segments: Vec<SegmentRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SegmentRecord {
    start: u64,
    end: u64,
    next_offset: u64,
}

// Even a damaged marker prevents a contiguous resume. Only a full-size partial and a
// committed, structurally valid checkpoint can establish previous progress.
struct PendingSidecar<'a> {
    cleanup: Option<&'a Path>,
    checkpoint: Option<SegmentSidecar>,
}

impl<'a> PendingSidecar<'a> {
    async fn inspect(path: &'a Path, part_len: Option<u64>, owned: bool) -> Option<Self> {
        let tmp = path.with_extension("segs.tmp");
        let committed = path.exists();
        if !committed && !tmp.exists() {
            return None;
        }
        // A valid temporary checkpoint may be the retired main file after a crash.
        // It establishes provenance for cleanup only, never offsets for resumption.
        let marker = if part_len.is_some() {
            read_checkpoint(if committed { path } else { &tmp }).await
        } else {
            None
        };
        Some(Self {
            cleanup: (owned || marker.is_some()).then_some(path),
            checkpoint: marker.filter(|s| committed && part_len == Some(s.total_bytes)),
        })
    }
}

async fn partial_file_len(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .await
        .ok()
        .filter(|m| m.is_file())
        .map(|m| m.len())
}

async fn saved_progress(part: &Path, pending: Option<&PendingSidecar<'_>>) -> u64 {
    match pending {
        Some(pending) => pending
            .checkpoint
            .as_ref()
            .map_or(0, SegmentSidecar::bytes_done),
        None => partial_file_len(part).await.unwrap_or(0),
    }
}

async fn read_checkpoint(path: &Path) -> Option<SegmentSidecar> {
    // A CLI download directory can contain unrelated files. Limit even a growing file.
    const MAX_CHECKPOINT_BYTES: u64 = 1024 * 1024;
    let metadata = fs::symlink_metadata(path).await.ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CHECKPOINT_BYTES {
        return None;
    }
    let file = fs::File::open(path).await.ok()?;
    let mut data = Vec::new();
    file.take(MAX_CHECKPOINT_BYTES + 1)
        .read_to_end(&mut data)
        .await
        .ok()?;
    if data.len() as u64 > MAX_CHECKPOINT_BYTES {
        return None;
    }
    serde_json::from_slice(&data)
        .ok()
        .filter(valid_segment_layout)
}

impl SegmentSidecar {
    fn bytes_done(&self) -> u64 {
        self.segments.iter().map(|s| s.next_offset - s.start).sum()
    }
}

enum SegmentWorkerOutcome {
    Done,
    Paused,
    FallbackSingleStream,
    NetworkFailed(String),
    LocalFailed(String),
}

impl SegmentWorkerOutcome {
    // A fresh GET can recover from a range request failure. It must never hide a
    // payload I/O error or a worker that failed to join.
    fn combine(self, next: Self) -> Self {
        match (self, next) {
            (Self::LocalFailed(error), _) | (_, Self::LocalFailed(error)) => {
                Self::LocalFailed(error)
            }
            (Self::FallbackSingleStream, _) | (_, Self::FallbackSingleStream) => {
                Self::FallbackSingleStream
            }
            (Self::Paused, _) | (_, Self::Paused) => Self::Paused,
            (Self::NetworkFailed(error), _) | (_, Self::NetworkFailed(error)) => {
                Self::NetworkFailed(error)
            }
            (Self::Done, Self::Done) => Self::Done,
        }
    }
}

struct SharedPacer {
    limit_bps: Option<u64>,
    window_start: Instant,
    // Each segment keeps its position in this cumulative count across rate changes.
    reserved_bytes: u64,
    // Billionths of a byte at window_start, retaining partial bytes at low rates.
    served_at_start: u128,
}

impl SharedPacer {
    const SCALE: u128 = 1_000_000_000;

    fn new() -> Self {
        Self {
            limit_bps: None,
            window_start: Instant::now(),
            reserved_bytes: 0,
            served_at_start: 0,
        }
    }

    fn served_at(&self, now: Instant) -> u128 {
        let elapsed = now.duration_since(self.window_start).as_nanos();
        self.served_at_start
            .saturating_add(elapsed.saturating_mul(u128::from(self.limit_bps.unwrap_or(0))))
    }

    fn update_limit(&mut self, limit_bps: Option<u64>, now: Instant) {
        let limit_bps = limit_bps.filter(|&limit| limit > 0);
        let reserved = u128::from(self.reserved_bytes) * Self::SCALE;
        if self.limit_bps != limit_bps {
            // Settle elapsed time at the old rate, without banking spare capacity.
            self.served_at_start = if limit_bps.is_none() || self.limit_bps.is_none() {
                reserved
            } else {
                self.served_at(now).min(reserved)
            };
            self.limit_bps = limit_bps;
            self.window_start = now;
        } else if now.duration_since(self.window_start) >= Duration::from_secs(1)
            && self.served_at(now) >= reserved
        {
            // Other segments can still have reservations beyond the first second.
            self.window_start = now;
            self.served_at_start = reserved;
        }
    }

    fn reserve(&mut self, bytes: u64) -> u64 {
        self.reserved_bytes = self.reserved_bytes.saturating_add(bytes);
        self.reserved_bytes
    }

    fn delay_until(&self, position: u64, now: Instant) -> Duration {
        let Some(rate) = self.limit_bps else {
            return Duration::ZERO;
        };
        let remaining = (u128::from(position) * Self::SCALE).saturating_sub(self.served_at(now));
        // At least one byte per second, so even u64::MAX bytes fit in Duration.
        Duration::from_nanos_u128(remaining.div_ceil(u128::from(rate)))
    }
}

async fn pace_chunk(
    bytes: u64,
    pacer: &Mutex<SharedPacer>,
    rate_limit_rx: Option<&mut watch::Receiver<Option<u64>>>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    let Some(rate_rx) = rate_limit_rx else {
        return false;
    };
    let mut position = None;
    loop {
        // Sample under the lock so a delayed segment cannot apply a stale rate.
        let delay = {
            let mut window = pacer.lock().await;
            let limit = *rate_rx.borrow_and_update();
            let now = Instant::now();
            window.update_limit(limit, now);
            let end = *position.get_or_insert_with(|| window.reserve(bytes));
            window.delay_until(end, now)
        };
        if delay.is_zero() {
            return *cancel_rx.borrow();
        }
        // Recheck even if the cap returned to its original value. Another segment
        // may have observed an intermediate change. A closed channel leaves the timer running.
        tokio::select! {
            biased;
            Ok(_) = cancel_rx.wait_for(|cancel| *cancel) => return true,
            Ok(()) = rate_rx.changed() => {},
            _ = tokio::time::sleep(delay) => return false,
        }
    }
}

enum SendOutcome {
    Response(reqwest::Response),
    Canceled,
    TimedOut,
    Failed(String),
}

async fn send_request_cancelable(
    req: reqwest::RequestBuilder,
    timeout: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> SendOutcome {
    if *cancel_rx.borrow() {
        return SendOutcome::Canceled;
    }
    tokio::select! {
        _ = cancel_rx.changed() => {
            if *cancel_rx.borrow() {
                SendOutcome::Canceled
            } else {
                SendOutcome::Failed(String::from("cancellation channel updated"))
            }
        }
        res = tokio::time::timeout(timeout, req.send()) => match res {
            Ok(Ok(resp)) => SendOutcome::Response(resp),
            Ok(Err(err)) => SendOutcome::Failed(err.to_string()),
            Err(_) => SendOutcome::TimedOut,
        },
    }
}

enum ProbeOutcome {
    Segmented(RangeProbe),
    ReuseResponse(reqwest::Response),
    RetryFresh,
    Canceled,
}

impl HttpDownloader {
    async fn probe_range_support(
        &self,
        url: &Url,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> ProbeOutcome {
        let req = self.client.get(url.clone()).header(RANGE, "bytes=0-0");
        let resp = match send_request_cancelable(req, self.config.header_timeout, cancel_rx).await {
            SendOutcome::Response(r) => r,
            SendOutcome::Canceled => return ProbeOutcome::Canceled,
            SendOutcome::TimedOut | SendOutcome::Failed(_) => return ProbeOutcome::RetryFresh,
        };
        if resp.status() != StatusCode::PARTIAL_CONTENT {
            return ProbeOutcome::ReuseResponse(resp);
        }
        let Some(range_hdr) = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        else {
            return ProbeOutcome::RetryFresh;
        };
        let Some((start, Some(total_bytes))) = parse_content_range_start(range_hdr) else {
            return ProbeOutcome::RetryFresh;
        };
        if start != 0 || total_bytes == 0 {
            return ProbeOutcome::RetryFresh;
        }
        let etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let last_modified = resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        ProbeOutcome::Segmented(RangeProbe {
            total_bytes,
            etag,
            last_modified,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_segmented(
        &self,
        id: DownloadId,
        parsed: &Url,
        save_dir: &Path,
        safe_name: &str,
        part_path: &Path,
        sidecar_path: &Path,
        checkpoint: Option<SegmentSidecar>,
        probe: &RangeProbe,
        resume_meta: &mut HttpResumeMeta,
        cancel_rx: &mut watch::Receiver<bool>,
        rate_limit_rx: Option<&watch::Receiver<Option<u64>>>,
        events_tx: &mpsc::Sender<TransferEvent>,
    ) -> SegmentRunOutcome {
        let sidecar = load_or_init_sidecar(checkpoint, part_path, probe, self.config).await;
        // Retire stale offsets before extending a missing or truncated file. A failed
        // checkpoint write must not leave zero-filled gaps eligible for reuse on retry.
        if let Err(err) = write_sidecar(sidecar_path, &sidecar).await {
            return SegmentRunOutcome::Terminal(TransferEvent::Failed {
                id,
                error: err,
                downloaded_delta: 0,
            });
        }
        if let Err(err) = ensure_preallocated_file(part_path, sidecar.total_bytes).await {
            return SegmentRunOutcome::Terminal(TransferEvent::Failed {
                id,
                error: err,
                downloaded_delta: 0,
            });
        }
        *resume_meta = HttpResumeMeta {
            etag: sidecar.etag.clone(),
            last_modified: sidecar.last_modified.clone(),
            expected_total: Some(sidecar.total_bytes),
        };
        let expected_total = sidecar.total_bytes;
        let initial_done = sidecar.bytes_done();
        let total_done = Arc::new(AtomicU64::new(initial_done));
        let net_fetched = Arc::new(AtomicU64::new(0));
        let seg_offsets: Vec<Arc<AtomicU64>> = sidecar
            .segments
            .iter()
            .map(|s| Arc::new(AtomicU64::new(s.next_offset)))
            .collect();
        let pacer = Arc::new(Mutex::new(SharedPacer::new()));
        let (worker_cancel_tx, worker_cancel_rx) = watch::channel(false);
        let mut handles = Vec::with_capacity(sidecar.segments.len());

        for (seg, offset_atom) in sidecar.segments.iter().cloned().zip(seg_offsets.iter()) {
            let downloader = self.clone();
            let url_clone = parsed.clone();
            let part_clone = part_path.to_path_buf();
            let validator = sidecar
                .etag
                .clone()
                .or_else(|| sidecar.last_modified.clone());
            let total_done_c = Arc::clone(&total_done);
            let net_fetched_c = Arc::clone(&net_fetched);
            let offset_c = Arc::clone(offset_atom);
            let pacer_c = Arc::clone(&pacer);
            let mut cancel_c = worker_cancel_rx.clone();
            let rate_c = rate_limit_rx.cloned();

            // budget-bounded: at most 8 parallel HTTP segment workers
            handles.push(tokio::spawn(async move {
                downloader
                    .run_segment_worker(
                        url_clone,
                        part_clone,
                        seg,
                        validator,
                        offset_c,
                        expected_total,
                        total_done_c,
                        net_fetched_c,
                        pacer_c,
                        &mut cancel_c,
                        rate_c,
                    )
                    .await
            }));
        }

        let mut last_reported_fetched: u64 = 0;
        let mut last_tick_bytes = initial_done;
        let mut last_tick = Instant::now();
        let mut last_sidecar_flush = Instant::now();
        let mut outcome = SegmentWorkerOutcome::Done;

        loop {
            if handles.iter().all(tokio::task::JoinHandle::is_finished) {
                break;
            }
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        outcome = SegmentWorkerOutcome::Paused;
                        let _ = worker_cancel_tx.send(true);
                        break;
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(150)) => {
                    let done = total_done.load(Ordering::Relaxed);
                    let fetched = net_fetched.load(Ordering::Relaxed);
                    let delta = fetched.saturating_sub(last_reported_fetched);
                    let secs = last_tick.elapsed().as_secs_f64().max(0.001);
                    let speed = (done.saturating_sub(last_tick_bytes) as f64 / secs) as u64;
                    if events_tx
                        .try_send(TransferEvent::Progress(TransferProgress {
                            id,
                            bytes_done: done,
                            bytes_total: Some(sidecar.total_bytes),
                            speed_bytes_per_sec: speed,
                            downloaded_delta: delta,
                            is_checking: false,
                        }))
                        .is_ok()
                    {
                        last_reported_fetched = fetched;
                    }
                    last_tick_bytes = done;
                    last_tick = Instant::now();

                    if last_sidecar_flush.elapsed() >= FLUSH_INTERVAL {
                        let snap = snapshot_sidecar(&sidecar, &seg_offsets);
                        let _ = write_sidecar(sidecar_path, &snap).await;
                        last_sidecar_flush = Instant::now();
                    }
                }
            }
        }

        for handle in handles {
            let worker = handle.await.unwrap_or_else(|err| {
                SegmentWorkerOutcome::LocalFailed(format!("segment task failed: {err}"))
            });
            outcome = outcome.combine(worker);
        }

        let final_fetched = net_fetched.load(Ordering::Relaxed);
        let unreported = final_fetched.saturating_sub(last_reported_fetched);
        let snap = snapshot_sidecar(&sidecar, &seg_offsets);

        match outcome {
            SegmentWorkerOutcome::LocalFailed(error)
            | SegmentWorkerOutcome::NetworkFailed(error) => {
                let _ = write_sidecar(sidecar_path, &snap).await;
                return SegmentRunOutcome::Terminal(TransferEvent::Failed {
                    id,
                    error,
                    downloaded_delta: unreported,
                });
            }
            SegmentWorkerOutcome::FallbackSingleStream => {
                // Preserve the flushed offsets if the fallback request fails or is canceled.
                if let Err(error) = write_sidecar(sidecar_path, &snap).await {
                    return SegmentRunOutcome::Terminal(TransferEvent::Failed {
                        id,
                        error,
                        downloaded_delta: unreported,
                    });
                }
                return SegmentRunOutcome::FallbackSingleStream {
                    checkpoint: snap,
                    downloaded_delta: unreported,
                };
            }
            SegmentWorkerOutcome::Paused => {
                let _ = write_sidecar(sidecar_path, &snap).await;
                return SegmentRunOutcome::Terminal(TransferEvent::Paused {
                    id,
                    bytes_done: total_done.load(Ordering::Relaxed),
                    resume_meta: resume_meta.clone(),
                    downloaded_delta: unreported,
                });
            }
            SegmentWorkerOutcome::Done => {}
        }

        let part_owned = part_path.to_path_buf();
        let save_owned = save_dir.to_path_buf();
        let name_owned = safe_name.to_owned();
        let file = match tokio::task::spawn_blocking(move || {
            promote_part_file(&part_owned, &save_owned, &name_owned)
        })
        .await
        {
            Ok(Ok(p)) => p,
            Ok(Err(error)) => {
                return SegmentRunOutcome::Terminal(TransferEvent::Failed {
                    id,
                    error,
                    downloaded_delta: unreported,
                });
            }
            Err(err) => {
                return SegmentRunOutcome::Terminal(TransferEvent::Failed {
                    id,
                    error: format!("failed to finalize segmented file: {err}"),
                    downloaded_delta: unreported,
                });
            }
        };
        let _ = fs::remove_file(sidecar_path).await;
        SegmentRunOutcome::Terminal(TransferEvent::Completed {
            id,
            final_path: file.path,
            http_file_identity: promoted_identity(file.metadata, sidecar.total_bytes),
            bytes_total: sidecar.total_bytes,
            downloaded_delta: unreported,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_segment_worker(
        &self,
        url: Url,
        part_path: PathBuf,
        seg: SegmentRecord,
        validator: Option<String>,
        offset_atom: Arc<AtomicU64>,
        expected_total: u64,
        total_done: Arc<AtomicU64>,
        net_fetched: Arc<AtomicU64>,
        pacer: Arc<Mutex<SharedPacer>>,
        cancel_rx: &mut watch::Receiver<bool>,
        mut rate_limit_rx: Option<watch::Receiver<Option<u64>>>,
    ) -> SegmentWorkerOutcome {
        let mut attempt: u8 = 0;
        loop {
            if *cancel_rx.borrow() {
                return SegmentWorkerOutcome::Paused;
            }
            let current = offset_atom.load(Ordering::Relaxed);
            if current > seg.end {
                return SegmentWorkerOutcome::Done;
            }

            let resp = match self
                .request_segment_response(
                    &url,
                    current,
                    seg.end,
                    validator.as_deref(),
                    expected_total,
                    &mut attempt,
                    cancel_rx,
                )
                .await
            {
                SegmentRequest::Response(r) => r,
                SegmentRequest::Retry => continue,
                SegmentRequest::Stop(outcome) => return outcome,
            };

            match self
                .stream_segment_body(
                    resp,
                    &part_path,
                    seg.end,
                    &offset_atom,
                    &total_done,
                    &net_fetched,
                    &pacer,
                    cancel_rx,
                    rate_limit_rx.as_mut(),
                )
                .await
            {
                AttemptOutcome::Terminal(TransferEvent::Completed { .. }) => {
                    return SegmentWorkerOutcome::Done;
                }
                AttemptOutcome::Terminal(TransferEvent::Paused { .. }) => {
                    return SegmentWorkerOutcome::Paused;
                }
                AttemptOutcome::Terminal(TransferEvent::Failed { error, .. }) => {
                    return SegmentWorkerOutcome::LocalFailed(error);
                }
                AttemptOutcome::Terminal(TransferEvent::Progress(_)) => {}
                AttemptOutcome::Retryable { error, retry_after } => {
                    if let Some(outcome) = self
                        .sleep_segment_retry(&mut attempt, error, retry_after, cancel_rx)
                        .await
                    {
                        return outcome;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_segment_response(
        &self,
        url: &Url,
        current: u64,
        seg_end: u64,
        validator: Option<&str>,
        expected_total: u64,
        attempt: &mut u8,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> SegmentRequest {
        let mut req = self
            .client
            .get(url.clone())
            .header(RANGE, format!("bytes={current}-{seg_end}"));
        if let Some(val) = validator {
            req = req.header(IF_RANGE, val);
        }
        let resp = match send_request_cancelable(req, self.config.header_timeout, cancel_rx).await {
            SendOutcome::Response(r) => r,
            SendOutcome::Canceled => return SegmentRequest::Stop(SegmentWorkerOutcome::Paused),
            SendOutcome::TimedOut => {
                let msg = format!(
                    "segment timed out after {}s waiting for headers",
                    self.config.header_timeout.as_secs()
                );
                return match self
                    .sleep_segment_retry(attempt, msg, None, cancel_rx)
                    .await
                {
                    Some(outcome) => SegmentRequest::Stop(outcome),
                    None => SegmentRequest::Retry,
                };
            }
            SendOutcome::Failed(err) => {
                let msg = format!("segment request failed: {err}");
                return match self
                    .sleep_segment_retry(attempt, msg, None, cancel_rx)
                    .await
                {
                    Some(outcome) => SegmentRequest::Stop(outcome),
                    None => SegmentRequest::Retry,
                };
            }
        };

        let status = resp.status();
        if matches!(
            status,
            StatusCode::FORBIDDEN
                | StatusCode::TOO_MANY_REQUESTS
                | StatusCode::OK
                | StatusCode::RANGE_NOT_SATISFIABLE
        ) {
            return SegmentRequest::Stop(SegmentWorkerOutcome::FallbackSingleStream);
        }
        if status != StatusCode::PARTIAL_CONTENT {
            if is_retryable_status(status) {
                let msg = format!("segment returned HTTP {status}");
                let retry_after = parse_retry_after_secs(resp.headers());
                return match self
                    .sleep_segment_retry(attempt, msg, retry_after, cancel_rx)
                    .await
                {
                    Some(outcome) => SegmentRequest::Stop(outcome),
                    None => SegmentRequest::Retry,
                };
            }
            return SegmentRequest::Stop(SegmentWorkerOutcome::NetworkFailed(format!(
                "segment returned HTTP {status}"
            )));
        }

        let Some(range_hdr) = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
        else {
            return SegmentRequest::Stop(SegmentWorkerOutcome::NetworkFailed(String::from(
                "segment missing Content-Range header",
            )));
        };
        if !matches!(
            parse_content_range_full(range_hdr),
            Some((s, end, Some(total))) if s == current && end >= current && total == expected_total
        ) {
            return SegmentRequest::Stop(SegmentWorkerOutcome::FallbackSingleStream);
        }
        SegmentRequest::Response(resp)
    }

    async fn sleep_segment_retry(
        &self,
        attempt: &mut u8,
        error: String,
        retry_after: Option<Duration>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Option<SegmentWorkerOutcome> {
        if *attempt >= self.config.max_retries {
            return Some(SegmentWorkerOutcome::NetworkFailed(error));
        }
        let delay = retry_delay(*attempt, self.config.retry_base_delay, retry_after);
        *attempt = attempt.saturating_add(1);
        sleep_cancelable(delay, cancel_rx)
            .await
            .then_some(SegmentWorkerOutcome::Paused)
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_segment_body(
        &self,
        mut response: reqwest::Response,
        part_path: &Path,
        seg_end: u64,
        offset_atom: &Arc<AtomicU64>,
        total_done: &Arc<AtomicU64>,
        net_fetched: &Arc<AtomicU64>,
        pacer: &Arc<Mutex<SharedPacer>>,
        cancel_rx: &mut watch::Receiver<bool>,
        mut rate_limit_rx: Option<&mut watch::Receiver<Option<u64>>>,
    ) -> AttemptOutcome {
        // Only the coordinator reports network deltas, after aggregating every worker.
        let mut cursor = offset_atom.load(Ordering::Relaxed);
        let mut raw_file = match OpenOptions::new().write(true).open(part_path).await {
            Ok(f) => f,
            Err(err) => {
                return AttemptOutcome::Terminal(TransferEvent::Failed {
                    id: DownloadId::new(0),
                    error: format!("failed to open segment file: {err}"),
                    downloaded_delta: 0,
                });
            }
        };
        if let Err(err) = raw_file.seek(SeekFrom::Start(cursor)).await {
            return AttemptOutcome::Terminal(TransferEvent::Failed {
                id: DownloadId::new(0),
                error: format!("failed to seek segment file: {err}"),
                downloaded_delta: 0,
            });
        }
        let mut writer = BufWriter::with_capacity(SEGMENT_BUF_BYTES, raw_file);
        let mut last_flush = Instant::now();

        while cursor <= seg_end {
            let chunk =
                match read_next_chunk(&mut response, self.config.stall_timeout, cancel_rx).await {
                    ChunkStep::Canceled => {
                        return pause_segment(&mut writer, offset_atom, cursor).await;
                    }
                    ChunkStep::Stalled => {
                        return retry_segment(&mut writer, offset_atom, cursor, "segment stalled")
                            .await;
                    }
                    ChunkStep::StreamErr(err) => {
                        let msg = format!("segment stream interrupted: {err}");
                        return retry_segment(&mut writer, offset_atom, cursor, msg).await;
                    }
                    ChunkStep::Eof => break,
                    ChunkStep::Chunk(c) => c,
                };

            let chunk_bytes = chunk.as_ref();
            net_fetched.fetch_add(chunk_bytes.len() as u64, Ordering::Relaxed);
            let remaining = seg_end.saturating_sub(cursor).saturating_add(1) as usize;
            let slice = &chunk_bytes[..chunk_bytes.len().min(remaining)];
            if let Err(err) = writer.write_all(slice).await {
                return AttemptOutcome::Terminal(TransferEvent::Failed {
                    id: DownloadId::new(0),
                    error: format!("segment write failed: {err}"),
                    downloaded_delta: 0,
                });
            }
            let n = slice.len() as u64;
            cursor = cursor.saturating_add(n);
            total_done.fetch_add(n, Ordering::Relaxed);
            if last_flush.elapsed() >= FLUSH_INTERVAL {
                if let Err(failure) = flush_segment(&mut writer, offset_atom, cursor).await {
                    return failure;
                }
                last_flush = Instant::now();
            }
            if pace_chunk(
                chunk_bytes.len() as u64,
                pacer,
                rate_limit_rx.as_deref_mut(),
                cancel_rx,
            )
            .await
            {
                return pause_segment(&mut writer, offset_atom, cursor).await;
            }
        }

        if let Err(failure) = flush_segment(&mut writer, offset_atom, cursor).await {
            return failure;
        }
        if cursor <= seg_end {
            return AttemptOutcome::Retryable {
                error: String::from("segment ended before expected byte range"),
                retry_after: None,
            };
        }
        AttemptOutcome::Terminal(TransferEvent::Completed {
            id: DownloadId::new(0),
            final_path: PathBuf::new(),
            http_file_identity: None,
            bytes_total: 0,
            downloaded_delta: 0,
        })
    }
}

enum SegmentRequest {
    Response(reqwest::Response),
    Retry,
    Stop(SegmentWorkerOutcome),
}

async fn flush_segment(
    writer: &mut BufWriter<fs::File>,
    offset_atom: &AtomicU64,
    cursor: u64,
) -> Result<(), AttemptOutcome> {
    writer.flush().await.map_err(|err| {
        AttemptOutcome::Terminal(TransferEvent::Failed {
            id: DownloadId::new(0),
            error: format!("segment flush failed: {err}"),
            downloaded_delta: 0,
        })
    })?;
    // A concurrent checkpoint may copy this offset as soon as it is published.
    offset_atom.store(cursor, Ordering::Relaxed);
    Ok(())
}

async fn pause_segment(
    writer: &mut BufWriter<tokio::fs::File>,
    offset_atom: &AtomicU64,
    cursor: u64,
) -> AttemptOutcome {
    if let Err(failure) = flush_segment(writer, offset_atom, cursor).await {
        return failure;
    }
    AttemptOutcome::Terminal(TransferEvent::Paused {
        id: DownloadId::new(0),
        bytes_done: cursor,
        resume_meta: HttpResumeMeta::default(),
        downloaded_delta: 0,
    })
}

async fn retry_segment(
    writer: &mut BufWriter<tokio::fs::File>,
    offset_atom: &AtomicU64,
    cursor: u64,
    error: impl Into<String>,
) -> AttemptOutcome {
    if let Err(failure) = flush_segment(writer, offset_atom, cursor).await {
        return failure;
    }
    AttemptOutcome::Retryable {
        error: error.into(),
        retry_after: None,
    }
}

fn validate_sidecar(sidecar: &SegmentSidecar, probe: &RangeProbe) -> bool {
    sidecar.total_bytes == probe.total_bytes
        && (probe.etag.is_some() || probe.last_modified.is_some())
        && sidecar.etag == probe.etag
        && sidecar.last_modified == probe.last_modified
        && valid_segment_layout(sidecar)
}

fn valid_segment_layout(sidecar: &SegmentSidecar) -> bool {
    if sidecar.segments.is_empty() || sidecar.segments.len() > 8 {
        return false;
    }
    let mut cursor = 0u64;
    for seg in &sidecar.segments {
        if seg.start != cursor || seg.start > seg.end || seg.end >= sidecar.total_bytes {
            return false;
        }
        let max_next = seg.end.saturating_add(1);
        if seg.next_offset < seg.start || seg.next_offset > max_next {
            return false;
        }
        cursor = max_next;
    }
    cursor == sidecar.total_bytes
}

async fn load_or_init_sidecar(
    checkpoint: Option<SegmentSidecar>,
    part_path: &Path,
    probe: &RangeProbe,
    config: HttpConfig,
) -> SegmentSidecar {
    if let Some(existing) = checkpoint
        && validate_sidecar(&existing, probe)
        && partial_file_len(part_path).await == Some(probe.total_bytes)
    {
        return existing;
    }

    let ranges = plan_http_segments(
        probe.total_bytes,
        config.connections,
        config.min_segment_bytes,
    );
    SegmentSidecar {
        etag: probe.etag.clone(),
        last_modified: probe.last_modified.clone(),
        total_bytes: probe.total_bytes,
        segments: ranges
            .into_iter()
            .map(|(start, end)| SegmentRecord {
                start,
                end,
                next_offset: start,
            })
            .collect(),
    }
}

fn snapshot_sidecar(base: &SegmentSidecar, offsets: &[Arc<AtomicU64>]) -> SegmentSidecar {
    let segments = base
        .segments
        .iter()
        .zip(offsets.iter())
        .map(|(seg, atom)| SegmentRecord {
            start: seg.start,
            end: seg.end,
            next_offset: atom.load(Ordering::Relaxed).min(seg.end.saturating_add(1)),
        })
        .collect();
    SegmentSidecar {
        etag: base.etag.clone(),
        last_modified: base.last_modified.clone(),
        total_bytes: base.total_bytes,
        segments,
    }
}

async fn write_sidecar(path: &Path, sidecar: &SegmentSidecar) -> Result<(), String> {
    let json = serde_json::to_vec(sidecar).map_err(|err| err.to_string())?;
    let tmp_path = path.with_extension("segs.tmp");
    fs::write(&tmp_path, json)
        .await
        .map_err(|err| format!("failed to write temp sidecar: {err}"))?;
    fs::rename(&tmp_path, path)
        .await
        .map_err(|err| format!("failed to replace sidecar atomically: {err}"))
}

async fn ensure_preallocated_file(path: &Path, total_bytes: u64) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .await
        .map_err(|err| format!("failed to open .part file: {err}"))?;
    let meta = file
        .metadata()
        .await
        .map_err(|err| format!("failed to stat .part file: {err}"))?;
    if meta.len() != total_bytes {
        file.set_len(total_bytes)
            .await
            .map_err(|err| format!("failed to preallocate .part file: {err}"))?;
    }
    Ok(())
}

/// Parses an HTTP `Content-Range` header of the form `bytes <start>-<end>/<total|*>`.
///
/// Returns `(start_byte, end_byte, optional_total_bytes)` when valid.
pub fn parse_content_range_full(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

/// Parses an HTTP `Content-Range` header of the form `bytes <start>-<end>/<total|*>`.
///
/// Returns `(start_byte, optional_total_bytes)` when valid.
pub fn parse_content_range_start(header: &str) -> Option<(u64, Option<u64>)> {
    let (start, _end, total) = parse_content_range_full(header)?;
    Some((start, total))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        use SegmentWorkerOutcome::{
            Done, FallbackSingleStream, LocalFailed, NetworkFailed, Paused,
        };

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
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nfresh",
                )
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
}
