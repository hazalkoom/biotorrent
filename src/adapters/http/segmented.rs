//! Multi-range segmented HTTP downloader and cancelable request helpers.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio::sync::{Mutex, mpsc, watch};
use url::Url;

use crate::domain::{
    DownloadId, HttpResumeMeta, TransferEvent, TransferProgress, promote_part_file,
};

use super::pacing::{SharedPacer, pace_chunk};
use super::sidecar::{
    RangeProbe, SegmentRecord, SegmentSidecar, ensure_preallocated_file, load_or_init_sidecar,
    snapshot_sidecar, write_sidecar,
};
use super::{
    AttemptOutcome, ChunkStep, FLUSH_INTERVAL, HttpDownloader, SEGMENT_BUF_BYTES,
    is_retryable_status, parse_content_range_full, parse_content_range_start,
    parse_retry_after_secs, promoted_identity, read_next_chunk, retry_delay, sleep_cancelable,
};

pub(super) enum SegmentRunOutcome {
    Terminal(TransferEvent),
    FallbackSingleStream {
        checkpoint: SegmentSidecar,
        downloaded_delta: u64,
    },
}

pub(super) enum SegmentWorkerOutcome {
    Done,
    Paused,
    FallbackSingleStream,
    NetworkFailed(String),
    LocalFailed(String),
}

impl SegmentWorkerOutcome {
    // A fresh GET can recover from a range request failure. It must never hide a
    // payload I/O error or a worker that failed to join.
    pub(super) fn combine(self, next: Self) -> Self {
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

pub(super) enum SendOutcome {
    Response(reqwest::Response),
    Canceled,
    TimedOut,
    Failed(String),
}

pub(super) async fn send_request_cancelable(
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

pub(super) enum ProbeOutcome {
    Segmented(RangeProbe),
    ReuseResponse(reqwest::Response),
    RetryFresh,
    Canceled,
}

impl HttpDownloader {
    pub(super) async fn probe_range_support(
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
    pub(super) async fn download_segmented(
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
    pub(super) async fn stream_segment_body(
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

pub(super) async fn flush_segment(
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

pub(super) async fn pause_segment(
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

pub(super) async fn retry_segment(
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
