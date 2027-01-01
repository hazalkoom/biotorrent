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

use std::path::Path;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER,
};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, mpsc, watch};
use url::Url;

use crate::domain::network::{screen_remote_http_url, validate_proxy_url};
use crate::domain::{DownloadId, promote_part_file, sanitize_filename};
pub use crate::domain::{HttpResumeMeta, TransferEvent, TransferProgress};

mod pacing;
mod segmented;
mod sidecar;

use pacing::{SharedPacer, pace_chunk};
use segmented::{ProbeOutcome, SegmentRunOutcome, SendOutcome, send_request_cancelable};
#[cfg(test)]
use segmented::{SegmentWorkerOutcome, pause_segment, retry_segment};
use sidecar::{PendingSidecar, partial_file_len, saved_progress};
#[cfg(test)]
use sidecar::{RangeProbe, SegmentRecord, validate_sidecar};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};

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
mod tests;
