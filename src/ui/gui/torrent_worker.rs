//! Background `librqbit` torrent worker loop, telemetry, and metadata restoration.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::adapters::torrent::{TorrentAdapter, inspect_torrent_bytes};
use crate::application::{AppService, DownloadStore};
use crate::domain::schedule::SeedingPolicy;
use crate::domain::{
    Download, DownloadId, DownloadKind, HttpResumeMeta, TorrentFileEntry, TransferEvent,
    TransferProgress,
};

use super::DesktopApp;
use super::policies::torrent_rate_error;

pub(super) type TorrentTelemetry = (DownloadId, usize, u64, Vec<u64>);
pub(super) type ResolvedTorrentMeta = (DownloadId, String, Vec<TorrentFileEntry>);

#[derive(Clone, Copy)]
pub(super) struct TorrentControls {
    pub(super) down: Option<u64>,
    pub(super) up: Option<u64>,
    pub(super) seeding: SeedingPolicy,
}

// A cancellation request does not release a session. Keep the worker until it
// has acknowledged the request, including during asynchronous magnet lookup.
pub(super) struct TorrentWorker {
    pub(super) task: tokio::task::JoinHandle<Result<(), String>>,
    pub(super) action: TorrentAction,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TorrentAction {
    Transfer,
    RemoveAfterPause { delete_files: bool },
    Removing,
}

pub fn compute_smooth_torrent_bytes(
    base_verified: u64,
    fetched_bytes: u64,
    verified_now: u64,
    bytes_total: u64,
    is_checking: bool,
    finished: bool,
) -> u64 {
    if finished {
        return bytes_total.max(verified_now);
    }
    if is_checking {
        return verified_now;
    }
    let smooth = base_verified
        .saturating_add(fetched_bytes)
        .max(verified_now);
    if bytes_total > 0 {
        smooth.min(bytes_total.saturating_sub(1))
    } else {
        smooth
    }
}

fn emit_torrent_progress(
    id: DownloadId,
    snap: &crate::adapters::torrent::TorrentStatsSnapshot,
    live_base_verified: &mut Option<u64>,
    events_tx: &mpsc::Sender<TransferEvent>,
) -> u64 {
    let poll_ms = if snap.is_checking {
        *live_base_verified = None;
        150
    } else {
        250
    };
    let base = if snap.is_checking {
        snap.bytes_done
    } else {
        *live_base_verified
            .get_or_insert_with(|| snap.bytes_done.saturating_sub(snap.fetched_bytes))
    };
    let display_done = compute_smooth_torrent_bytes(
        base,
        snap.fetched_bytes,
        snap.bytes_done,
        snap.bytes_total,
        snap.is_checking,
        snap.finished,
    );
    let speed = if snap.is_checking {
        0
    } else {
        snap.download_speed_bps
    };
    let _ = events_tx.try_send(TransferEvent::Progress(TransferProgress {
        id,
        bytes_done: display_done,
        bytes_total: (snap.bytes_total > 0).then_some(snap.bytes_total),
        speed_bytes_per_sec: speed,
        downloaded_delta: 0,
        is_checking: snap.is_checking,
    }));
    poll_ms
}

async fn finish_torrent_download(
    adapter: &TorrentAdapter,
    id: DownloadId,
    final_path: &Path,
    controls: &watch::Receiver<TorrentControls>,
    events_tx: &mpsc::Sender<TransferEvent>,
    bytes_total: u64,
) -> Result<bool, String> {
    let stop = adapter.is_upload_disabled()
        || controls.borrow().seeding == SeedingPolicy::StopOnCompletion;
    if stop {
        adapter.pause(id).await?;
    }
    let event = TransferEvent::Completed {
        id,
        http_file_identity: None,
        final_path: final_path.to_path_buf(),
        bytes_total,
        downloaded_delta: 0,
    };
    if events_tx.send(event).await.is_err() && !stop {
        adapter.pause(id).await?;
        return Ok(true);
    }
    Ok(stop)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn poll_torrent_loop(
    adapter: TorrentAdapter,
    id: DownloadId,
    final_path: PathBuf,
    controls: watch::Receiver<TorrentControls>,
    mut cancel_rx: watch::Receiver<bool>,
    telemetry_tx: mpsc::Sender<TorrentTelemetry>,
    events_tx: mpsc::Sender<TransferEvent>,
    mut pending_meta: Option<(mpsc::Sender<ResolvedTorrentMeta>, String)>,
) -> Result<(), String> {
    let mut completed = false;
    let mut cancelled = *cancel_rx.borrow();
    let mut live_base_verified: Option<u64> = None;
    loop {
        if cancelled || (completed && controls.borrow().seeding == SeedingPolicy::StopOnCompletion)
        {
            adapter.pause(id).await?;
            if !completed
                && let Some(snap) = adapter.stats_snapshot(id)
                && !snap.is_checking
            {
                let _ = events_tx
                    .send(TransferEvent::Paused {
                        id,
                        bytes_done: snap.bytes_done,
                        resume_meta: HttpResumeMeta::default(),
                        downloaded_delta: 0,
                    })
                    .await;
            }
            return Ok(());
        }
        let mut poll_ms = 250;
        let Some(snap) = adapter.stats_snapshot(id) else {
            return Err(String::from("Torrent handle unavailable."));
        };
        if let Some((tx, name)) = pending_meta.take() {
            if let Some(entries) = adapter.file_entries(id).filter(|e| !e.is_empty()) {
                let _ = tx.try_send((id, name, entries));
            } else {
                pending_meta = Some((tx, name));
            }
        }
        let _ = telemetry_tx.try_send((
            id,
            snap.peers_live,
            snap.upload_speed_bps,
            snap.file_progress.clone(),
        ));
        if !completed {
            poll_ms = emit_torrent_progress(id, &snap, &mut live_base_verified, &events_tx);
            if snap.finished
                && !snap.is_checking
                && finish_torrent_download(
                    &adapter,
                    id,
                    &final_path,
                    &controls,
                    &events_tx,
                    snap.bytes_total,
                )
                .await?
            {
                return Ok(());
            }
            if snap.finished && !snap.is_checking {
                completed = true;
            }
        }
        tokio::select! {
            _ = cancel_rx.changed() => cancelled = true,
            _ = tokio::time::sleep(Duration::from_millis(poll_ms)) => {}
        }
    }
}

type RestoredMeta = (
    HashMap<DownloadId, Vec<TorrentFileEntry>>,
    HashMap<DownloadId, HttpResumeMeta>,
    HashMap<DownloadId, String>,
    Option<String>,
);

fn restore_torrent_files<S: DownloadStore>(
    service: &AppService<S>,
    dl: &Download,
    first_error: &mut Option<String>,
) -> Option<Vec<TorrentFileEntry>> {
    let id = dl.id();
    let mut entries = dl
        .source_url()
        .filter(|src| !src.starts_with("magnet:?"))
        .and_then(|src| std::fs::read(src).ok())
        .and_then(|bytes| inspect_torrent_bytes(&bytes).ok())
        .map(|meta| meta.files)
        .or_else(|| match service.load_torrent_files(id) {
            Ok(files) => files,
            Err(err) => {
                first_error.get_or_insert(err);
                None
            }
        })?;
    match service.load_torrent_selection(id) {
        Ok(Some(selected)) => {
            for entry in &mut entries {
                entry.selected = selected.contains(&entry.index);
            }
        }
        Ok(None) => {}
        Err(err) => {
            first_error.get_or_insert(err);
        }
    }
    Some(entries)
}

pub(super) fn restore_persisted_metadata<S: DownloadStore>(
    service: &AppService<S>,
) -> RestoredMeta {
    let mut torrent_files = HashMap::new();
    let mut resume_meta = HashMap::new();
    let mut titles = HashMap::new();
    let mut first_error = None;
    for dl in service.list_downloads() {
        let id = dl.id();
        titles.insert(id, dl.name().to_owned());
        match dl.kind() {
            DownloadKind::Http if !dl.has_valid_http_partial() => {}
            DownloadKind::Http => match service.load_resume_meta(id) {
                Ok(Some(meta)) => {
                    resume_meta.insert(id, meta);
                }
                Ok(None) => {}
                Err(err) => {
                    first_error.get_or_insert(err);
                }
            },
            DownloadKind::Torrent => {
                if let Some(entries) = restore_torrent_files(service, dl, &mut first_error) {
                    torrent_files.insert(id, entries);
                }
            }
        }
    }
    (torrent_files, resume_meta, titles, first_error)
}

impl<S: DownloadStore> DesktopApp<S> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_torrent_worker(
        &mut self,
        id: DownloadId,
        source: String,
        name: String,
        save_dir: PathBuf,
        mut cancel_rx: watch::Receiver<bool>,
        events_tx: mpsc::Sender<TransferEvent>,
        runtime: &tokio::runtime::Handle,
    ) {
        let cell = Arc::clone(&self.torrent_adapter);
        let telemetry_tx = self.telemetry_tx.clone();
        let resolved_meta_tx = self.resolved_meta_tx.clone();
        let conn_config = self.service.connection_config();
        let controls = self.torrent_controls.subscribe();
        let network_policy = self.service.network_policy().clone();
        let only_files: Option<Vec<usize>> = self.torrent_files.get(&id).map(|entries| {
            entries
                .iter()
                .filter(|entry| entry.selected)
                .map(|entry| entry.index)
                .collect()
        });
        let task = runtime.spawn(async move {
            let adapter = tokio::select! {
                biased;
                _ = cancel_rx.changed() => return Ok(()),
                result = cell.get_or_try_init(|| TorrentAdapter::with_policies(
                    save_dir.clone(), false, &network_policy, &conn_config,
                )) => result?.clone(),
            };
            {
                // Initialization can span a settings edit. Serialize this initial
                // application with changes to the effective limits on the UI thread.
                let limits = controls.borrow();
                if *cancel_rx.borrow() {
                    return Ok(());
                }
                let uploads = !adapter.is_upload_disabled();
                if let Some(error) = torrent_rate_error(limits.down, limits.up, uploads, 0) {
                    return Err(error.to_owned());
                }
                adapter.set_download_limit(limits.down);
                if uploads {
                    adapter.set_upload_limit(limits.up);
                }
            }
            let is_magnet = source.starts_with("magnet:?");
            let mut sent_resolved_meta = !is_magnet;
            let start = async {
                if adapter.is_managed(id) {
                    if let Some(ref selected) = only_files {
                        adapter.update_selected_files(id, selected).await?;
                    }
                    adapter.resume(id).await
                } else if is_magnet {
                    let meta = adapter.add_magnet(id, &source, only_files).await?;
                    let entries = adapter.file_entries(id).unwrap_or(meta.files);
                    if !entries.is_empty() {
                        sent_resolved_meta = true;
                        let _ = resolved_meta_tx.try_send((id, meta.name, entries));
                    }
                    Ok(())
                } else {
                    adapter
                        .add_torrent_file(id, Path::new(&source), only_files)
                        .await
                        .map(|_| ())
                }
            };
            tokio::select! {
                biased;
                _ = cancel_rx.changed() => return Ok(()),
                result = start => result?,
            }
            poll_torrent_loop(
                adapter,
                id,
                save_dir.join(&name),
                controls,
                cancel_rx,
                telemetry_tx,
                events_tx,
                (!sent_resolved_meta).then_some((resolved_meta_tx, name)),
            )
            .await
        });
        self.torrent_workers.insert(
            id,
            TorrentWorker {
                task,
                action: TorrentAction::Transfer,
            },
        );
    }

    pub(super) fn finish_torrent_worker(&mut self, id: DownloadId) {
        let Some(worker) = self.torrent_workers.remove(&id) else {
            return;
        };
        self.active_cancels.remove(&id);
        self.torrent_telemetry.remove(&id);
        // Only called for finished handles, after draining their final events.
        let Some(runtime) = &self.runtime else {
            return;
        };
        let result = runtime
            .block_on(worker.task)
            .map_err(|err| format!("Torrent task failed: {err}"))
            .and_then(|outcome| outcome);
        if let Err(error) = result {
            self.pending_manual_starts.remove(&id);
            if worker.action == TorrentAction::Transfer {
                self.service.apply_transfer_event(&TransferEvent::Failed {
                    id,
                    error: error.clone(),
                    downloaded_delta: 0, // Torrent usage comes from session counters.
                });
            }
            self.last_error = Some(error);
            return;
        }
        match worker.action {
            TorrentAction::Transfer => {}
            TorrentAction::RemoveAfterPause { delete_files } => {
                self.remove_download(id, delete_files)
            }
            TorrentAction::Removing => self.finish_removal(id, false),
        }
    }

    pub(super) fn drain_torrent_telemetry(&mut self) -> bool {
        let mut saw_event = false;
        while let Ok((id, peers, up_bps, file_progress)) = self.telemetry_rx.try_recv() {
            if !self.active_cancels.contains_key(&id) {
                continue;
            }
            self.torrent_telemetry.insert(id, (peers, up_bps));
            if !file_progress.is_empty() {
                self.changed_file_progress
                    .entry(id)
                    .or_insert_with(|| self.torrent_file_progress.remove(&id));
                self.torrent_file_progress.insert(id, file_progress);
            }
            saw_event = true;
        }
        saw_event
    }

    pub(super) fn drain_resolved_torrent_metadata(&mut self) -> bool {
        let mut saw_event = false;
        while let Ok((id, resolved_name, mut entries)) = self.resolved_meta_rx.try_recv() {
            if !self
                .service
                .list_downloads()
                .iter()
                .any(|dl| dl.id() == id && dl.kind() == DownloadKind::Torrent)
            {
                continue;
            }
            let saved_selection: Option<Vec<usize>> = self
                .torrent_files
                .get(&id)
                .map(|existing| {
                    existing
                        .iter()
                        .filter(|e| e.selected)
                        .map(|e| e.index)
                        .collect()
                })
                .or_else(|| self.service.load_torrent_selection(id).ok().flatten());
            if let Some(selected) = saved_selection {
                for entry in &mut entries {
                    entry.selected = selected.contains(&entry.index);
                }
            }
            self.service
                .apply_resolved_torrent_metadata(id, Some(&resolved_name), &entries);
            self.torrent_files.insert(id, entries);
            self.sync_artwork_title(id);
            if self.auto_fetch_artwork {
                self.spawn_artwork_fetch(id, false);
            }
            saw_event = true;
        }
        saw_event
    }
}
