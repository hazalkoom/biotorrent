//! Single-stream HTTP/HTTPS download adapter with validated `Range` resume.
//!
//! Safety & correctness invariants:
//! - Only `http` and `https` URLs are accepted.
//! - Payloads stream directly to a `<filename>.part` file (never buffered in RAM).
//! - Resume sends `Range` + `If-Range` only when a validator (`ETag` or `Last-Modified`) is known.
//! - If the server returns `200 OK` (range ignored / validator changed), `.part` is truncated and
//!   restarted from byte 0 so incompatible bytes are never appended.
//! - Completed `.part` files are promoted atomically via [`resolve_non_colliding_path`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{
    CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER,
};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::sync::{mpsc, watch};
use url::Url;

use crate::domain::network::validate_proxy_url;
use crate::domain::{DownloadId, resolve_non_colliding_path, sanitize_filename};

const SINGLE_STREAM_BUF_BYTES: usize = 512 * 1024;
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);

/// Tuning options controlling HTTP/HTTPS stability, retries, and segmented downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpConfig {
    /// Maximum parallel `Range` connections for large files (`1..=8`).
    pub connections: u8,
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
            stall_timeout: Duration::from_secs(30),
            max_retries: 5,
            retry_base_delay: Duration::from_secs(1),
            min_segment_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Validators and expected total size persisted across pause/resume cycles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpResumeMeta {
    /// HTTP `ETag` header from the initial response, used for `If-Range` verification.
    pub etag: Option<String>,
    /// HTTP `Last-Modified` header fallback when `ETag` is absent.
    pub last_modified: Option<String>,
    /// Expected total payload size in bytes, if reported by the server.
    pub expected_total: Option<u64>,
}

/// Live transfer progress snapshot emitted from a background worker to the UI/application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferProgress {
    /// Local task identifier.
    pub id: DownloadId,
    /// Total payload bytes written to the `.part` file or verified on disk so far.
    pub bytes_done: u64,
    /// Expected total bytes if known.
    pub bytes_total: Option<u64>,
    /// Instantaneous transfer rate in bytes per second.
    pub speed_bytes_per_sec: u64,
    /// Actual network payload bytes received since the previous event (never pre-existing disk bytes).
    pub downloaded_delta: u64,
    /// True while verifying existing pieces on disk before transferring.
    pub is_checking: bool,
}

/// Events emitted by [`HttpDownloader::download`] over a bounded `mpsc` channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferEvent {
    /// Throttled progress update during an active transfer.
    Progress(TransferProgress),
    /// Transfer finished, passed length verification, and moved to `final_path`.
    Completed {
        /// Local task identifier.
        id: DownloadId,
        /// Final non-colliding destination path.
        final_path: PathBuf,
        /// Total bytes written to the final file.
        bytes_total: u64,
        /// Final unreported network payload delta in bytes.
        downloaded_delta: u64,
    },
    /// Transfer was paused via cancellation signal; `.part` file is preserved for resume.
    Paused {
        /// Local task identifier.
        id: DownloadId,
        /// Bytes safely flushed to `.part`.
        bytes_done: u64,
        /// Validators to send on the next resume attempt.
        resume_meta: HttpResumeMeta,
        /// Final unreported network payload delta in bytes.
        downloaded_delta: u64,
    },
    /// Transfer failed due to invalid URL, HTTP error status, I/O error, or truncated body.
    Failed {
        /// Local task identifier.
        id: DownloadId,
        /// Sanitized user-visible error message.
        error: String,
    },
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
            .redirect(reqwest::redirect::Policy::limited(10))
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
    /// When `rate_limit_rx` yields `Some(limit_bps)`, the worker paces chunk reads using a
    /// sliding pacing window while keeping cancellation (`cancel_rx`) instantaneous via
    /// `tokio::select!`.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_with_limit(
        &self,
        id: DownloadId,
        url: &str,
        save_dir: &Path,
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
                };
            }
            Err(err) => {
                return TransferEvent::Failed {
                    id,
                    error: format!("invalid URL: {err}"),
                };
            }
        };

        if let Err(err) = fs::create_dir_all(save_dir).await {
            return TransferEvent::Failed {
                id,
                error: format!("failed to create save directory: {err}"),
            };
        }

        let safe_name = sanitize_filename(suggested_name);
        let part_path = save_dir.join(format!("{safe_name}.part"));
        let mut current_meta = resume_meta;
        let mut unreported_downloaded: u64 = 0;
        let mut attempt: u8 = 0;

        loop {
            match self
                .single_stream_attempt(
                    id,
                    &parsed,
                    save_dir,
                    &safe_name,
                    &part_path,
                    &mut current_meta,
                    &mut unreported_downloaded,
                    cancel_rx,
                    rate_limit_rx,
                    events_tx,
                )
                .await
            {
                AttemptOutcome::Terminal(ev) => return ev,
                AttemptOutcome::Retryable { error, retry_after } => {
                    if attempt >= self.config.max_retries {
                        return TransferEvent::Failed { id, error };
                    }
                    let delay = retry_delay(attempt, self.config.retry_base_delay, retry_after);
                    attempt = attempt.saturating_add(1);
                    if sleep_cancelable(delay, cancel_rx).await {
                        let flushed = fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0);
                        return TransferEvent::Paused {
                            id,
                            bytes_done: flushed,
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
        resume_meta: &mut HttpResumeMeta,
        unreported_downloaded: &mut u64,
        cancel_rx: &mut watch::Receiver<bool>,
        rate_limit_rx: Option<&watch::Receiver<Option<u64>>>,
        events_tx: &mpsc::Sender<TransferEvent>,
    ) -> AttemptOutcome {
        let existing_len = fs::metadata(part_path).await.map(|m| m.len()).unwrap_or(0);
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

        let mut response = match request.send().await {
            Ok(resp) => resp,
            Err(err) => {
                return AttemptOutcome::Retryable {
                    error: format!("request failed: {err}"),
                    retry_after: None,
                };
            }
        };

        let status = response.status();
        if !status.is_success() {
            let err = format!("server returned HTTP {status}");
            if is_retryable_status(status) {
                return AttemptOutcome::Retryable {
                    error: err,
                    retry_after: parse_retry_after_secs(response.headers()),
                };
            }
            return AttemptOutcome::Terminal(TransferEvent::Failed { id, error: err });
        }

        let resp_etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let resp_last_mod = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let content_len = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        let (append_mode, mut bytes_done, expected_total) =
            if status == StatusCode::PARTIAL_CONTENT && attempted_resume {
                let range_hdr = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok());
                match range_hdr.and_then(parse_content_range_start) {
                    Some((start, range_total)) if start == existing_len => {
                        let total = range_total
                            .or_else(|| content_len.map(|rem| existing_len.saturating_add(rem)));
                        (true, existing_len, total)
                    }
                    _ => {
                        return AttemptOutcome::Terminal(TransferEvent::Failed {
                            id,
                            error: String::from(
                                "server returned 206 Partial Content with invalid Content-Range",
                            ),
                        });
                    }
                }
            } else {
                // Either fresh download or server returned 200 OK (range ignored / resource changed).
                // Truncate `.part` to avoid appending incompatible bytes.
                (false, 0, content_len)
            };

        let raw_file = match OpenOptions::new()
            .create(true)
            .write(true)
            .append(append_mode)
            .truncate(!append_mode)
            .open(part_path)
            .await
        {
            Ok(f) => f,
            Err(err) => {
                return AttemptOutcome::Terminal(TransferEvent::Failed {
                    id,
                    error: format!("failed to open .part file: {err}"),
                });
            }
        };
        let mut file = BufWriter::with_capacity(SINGLE_STREAM_BUF_BYTES, raw_file);

        *resume_meta = HttpResumeMeta {
            etag: resp_etag.or_else(|| resume_meta.etag.take()),
            last_modified: resp_last_mod.or_else(|| resume_meta.last_modified.take()),
            expected_total,
        };

        let mut last_tick = Instant::now();
        let mut last_flush = Instant::now();
        let mut bytes_since_tick: u64 = 0;
        let mut pace_start = Instant::now();
        let mut bytes_in_pace_window: u64 = 0;

        loop {
            if *cancel_rx.borrow() {
                let _ = file.flush().await;
                return AttemptOutcome::Terminal(TransferEvent::Paused {
                    id,
                    bytes_done,
                    resume_meta: resume_meta.clone(),
                    downloaded_delta: *unreported_downloaded,
                });
            }

            let chunk_step = tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        let _ = file.flush().await;
                        return AttemptOutcome::Terminal(TransferEvent::Paused {
                            id,
                            bytes_done,
                            resume_meta: resume_meta.clone(),
                            downloaded_delta: *unreported_downloaded,
                        });
                    }
                    continue;
                }
                timed = tokio::time::timeout(self.config.stall_timeout, response.chunk()) => timed,
            };

            let chunk_res = match chunk_step {
                Ok(res) => res,
                Err(_) => {
                    let _ = file.flush().await;
                    return AttemptOutcome::Retryable {
                        error: format!(
                            "download stalled for {}s without receiving data",
                            self.config.stall_timeout.as_secs()
                        ),
                        retry_after: None,
                    };
                }
            };

            match chunk_res {
                Ok(Some(chunk)) => {
                    if let Err(err) = file.write_all(&chunk).await {
                        return AttemptOutcome::Terminal(TransferEvent::Failed {
                            id,
                            error: format!("disk write failed: {err}"),
                        });
                    }
                    let len = chunk.len() as u64;
                    bytes_done = bytes_done.saturating_add(len);
                    bytes_since_tick = bytes_since_tick.saturating_add(len);
                    *unreported_downloaded = unreported_downloaded.saturating_add(len);
                    bytes_in_pace_window = bytes_in_pace_window.saturating_add(len);

                    if last_flush.elapsed() >= FLUSH_INTERVAL {
                        if let Err(err) = file.flush().await {
                            return AttemptOutcome::Terminal(TransferEvent::Failed {
                                id,
                                error: format!("disk flush failed: {err}"),
                            });
                        }
                        last_flush = Instant::now();
                    }

                    if let Some(limit_bps) = rate_limit_rx.and_then(|rx| *rx.borrow())
                        && limit_bps > 0
                    {
                        let target =
                            Duration::from_secs_f64(bytes_in_pace_window as f64 / limit_bps as f64);
                        let elapsed_pace = pace_start.elapsed();
                        if target > elapsed_pace
                            && sleep_cancelable(target - elapsed_pace, cancel_rx).await
                        {
                            let _ = file.flush().await;
                            return AttemptOutcome::Terminal(TransferEvent::Paused {
                                id,
                                bytes_done,
                                resume_meta: resume_meta.clone(),
                                downloaded_delta: *unreported_downloaded,
                            });
                        }
                        if pace_start.elapsed() >= Duration::from_secs(1) {
                            pace_start = Instant::now();
                            bytes_in_pace_window = 0;
                        }
                    }

                    let elapsed = last_tick.elapsed();
                    if elapsed >= Duration::from_millis(150) {
                        let secs = elapsed.as_secs_f64().max(0.001);
                        let speed = (bytes_since_tick as f64 / secs) as u64;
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
                        last_tick = Instant::now();
                        bytes_since_tick = 0;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = file.flush().await;
                    return AttemptOutcome::Retryable {
                        error: format!("stream interrupted: {err}"),
                        retry_after: None,
                    };
                }
            }
        }

        if let Err(err) = file.flush().await {
            return AttemptOutcome::Terminal(TransferEvent::Failed {
                id,
                error: format!("failed to flush file: {err}"),
            });
        }
        drop(file);

        if let Some(expected) = expected_total
            && bytes_done != expected
        {
            return AttemptOutcome::Retryable {
                error: format!("truncated download: expected {expected} bytes, got {bytes_done}"),
                retry_after: None,
            };
        }

        let final_path = resolve_non_colliding_path(save_dir, safe_name);
        if let Err(err) = fs::rename(part_path, &final_path).await {
            return AttemptOutcome::Terminal(TransferEvent::Failed {
                id,
                error: format!("failed to finalize file: {err}"),
            });
        }

        AttemptOutcome::Terminal(TransferEvent::Completed {
            id,
            final_path,
            bytes_total: bytes_done,
            downloaded_delta: std::mem::take(unreported_downloaded),
        })
    }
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
/// Returns `(start_byte, optional_total_bytes)` when valid.
pub fn parse_content_range_start(header: &str) -> Option<(u64, Option<u64>)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_str, _end_str) = range_part.split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    Some((start, total))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
