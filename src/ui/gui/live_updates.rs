//! Background WebView delivery excludes unchanged file metadata and static settings.

use super::*;

use crate::domain::TorrentSizeSummary;
use crate::ui::bridge::{build_card_summary, file_progress};

#[derive(PartialEq, Eq)]
struct CardProgress {
    status: DownloadStatus,
    done: u64,
    total: Option<u64>,
    speed: u64,
    telemetry: (usize, u64),
    seeding: bool,
}

impl CardProgress {
    fn from_sent_card(card: &DesktopDownloadCardDto) -> Option<Self> {
        let status = match card.status.as_str() {
            "Queued" => DownloadStatus::Queued,
            "Checking" => DownloadStatus::Checking,
            "Downloading" => DownloadStatus::Downloading,
            "Paused" => DownloadStatus::Paused,
            "Completed" => DownloadStatus::Completed,
            "Stopped" => DownloadStatus::Stopped,
            "Failed" => DownloadStatus::Failed,
            _ => return None,
        };
        Some(Self {
            status,
            done: card.bytes_done,
            total: card.bytes_total,
            speed: card.speed_bps,
            telemetry: (card.peers, card.upload_bps),
            seeding: card.is_seeding,
        })
    }

    fn read<S: DownloadStore>(app: &DesktopApp<S>, dl: &Download) -> Self {
        let seeding = app.is_seeding(dl);
        Self {
            status: dl.status(),
            done: dl.bytes_done(),
            total: dl.bytes_total(),
            speed: if dl.is_active() {
                dl.speed_bytes_per_sec()
            } else {
                0
            },
            seeding,
            telemetry: if dl.is_active() || seeding {
                app.torrent_telemetry
                    .get(&dl.id())
                    .copied()
                    .unwrap_or_default()
            } else {
                (0, 0)
            },
        }
    }
}

struct TrackedCard {
    id: DownloadId,
    sizes: Option<TorrentSizeSummary>,
    progress: CardProgress,
}

struct ProgressBaseline {
    section: String,
    query: String,
    selected: Option<DownloadId>,
    pending_torrent_hash: Option<String>,
    drop_import_pending: bool,
    cards: Vec<TrackedCard>,
}

impl ProgressBaseline {
    fn from_snapshot(snapshot: &DesktopSnapshot) -> Option<Self> {
        let cards = snapshot
            .downloads
            .iter()
            .map(|card| {
                Some(TrackedCard {
                    id: DownloadId::new(card.id),
                    sizes: card.selected_bytes.zip(card.full_bytes).map(
                        |(selected_bytes, full_bytes)| TorrentSizeSummary {
                            selected_bytes,
                            full_bytes,
                            ..TorrentSizeSummary::default()
                        },
                    ),
                    progress: CardProgress::from_sent_card(card)?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            section: snapshot.active_section.clone(),
            query: snapshot.search_query.clone(),
            selected: snapshot.selected_id.map(DownloadId::new),
            pending_torrent_hash: snapshot
                .pending_torrent
                .as_ref()
                .map(|torrent| torrent.info_hash.clone()),
            drop_import_pending: snapshot.drop_import_pending,
            cards,
        })
    }

    fn progress<S: DownloadStore>(&self, app: &DesktopApp<S>) -> Option<ProgressSnapshot> {
        if self.section != app.active_section
            || self.query != app.search_query
            || self.selected != app.selected_id
            || self.pending_torrent_hash.as_deref()
                != app
                    .pending_torrent
                    .as_ref()
                    .map(|torrent| torrent.info_hash.as_str())
            || self.drop_import_pending != app.pending_drop.is_some()
        {
            return None;
        }
        let visible: Vec<_> = app.visible_downloads().collect();
        if visible.len() != self.cards.len()
            || visible.iter().zip(&self.cards).any(|(dl, old)| {
                dl.id() != old.id || old.sizes.is_some() != app.torrent_files.contains_key(&dl.id())
            })
        {
            return None;
        }
        let downloads = visible
            .into_iter()
            .zip(&self.cards)
            .filter_map(|(dl, old)| {
                let current = CardProgress::read(app, dl);
                (current != old.progress).then(|| {
                    let rev = app
                        .artwork_revisions
                        .get(&dl.id())
                        .copied()
                        .unwrap_or_default();
                    DesktopDownloadCardDto {
                        card: build_card_summary(
                            dl,
                            old.sizes,
                            current.telemetry,
                            format!("artwork/{}?v={rev}", dl.id().as_u64()),
                        ),
                        is_seeding: current.seeding,
                    }
                })
            })
            .collect();
        let mut file_updates = Vec::new();
        for (id, previous) in &app.changed_file_progress {
            if !self.cards.iter().any(|card| card.id == *id) {
                continue;
            }
            let Some(entries) = app.torrent_files.get(id) else {
                continue;
            };
            let current = app.torrent_file_progress.get(id).map(Vec::as_slice);
            for entry in entries {
                let (done_bytes, progress_percent, state) = file_progress(entry, current);
                if file_progress(entry, previous.as_deref())
                    != (done_bytes, progress_percent, state)
                {
                    file_updates.push(FileProgressUpdate {
                        download_id: id.as_u64(),
                        index: entry.index,
                        done_bytes,
                        progress_percent,
                        state,
                    });
                }
            }
        }
        Some(ProgressSnapshot {
            metrics: app.live_metrics(),
            downloads,
            file_updates,
        })
    }

    fn acknowledge(&mut self, patch: &ProgressSnapshot) -> Option<()> {
        for update in &patch.downloads {
            let card = self
                .cards
                .iter_mut()
                .find(|card| card.id.as_u64() == update.id)?;
            card.progress = CardProgress::from_sent_card(update)?;
        }
        Some(())
    }
}

#[derive(Serialize)]
struct FileProgressUpdate {
    download_id: u64,
    index: usize,
    done_bytes: u64,
    progress_percent: f32,
    state: &'static str,
}

#[derive(Serialize)]
struct ProgressSnapshot {
    #[serde(flatten)]
    metrics: LiveMetrics,
    downloads: Vec<DesktopDownloadCardDto>,
    file_updates: Vec<FileProgressUpdate>,
}

#[derive(Serialize)]
pub(super) struct LiveMetrics {
    pub(super) counts: SectionCountsDto,
    pub(super) total_download_bps: u64,
    pub(super) total_upload_bps: u64,
    pub(super) total_peers: usize,
    pub(super) month_downloaded_bytes: u64,
    pub(super) quota_warning: Option<String>,
    pub(super) speed_history: Vec<u64>,
    pub(super) last_error: Option<String>,
    pub(super) status_message: Option<String>,
    pub(super) rate_limit_bps: Option<u64>,
    pub(super) upload_limit_bps: Option<u64>,
    pub(super) active_listen_port: Option<u16>,
}

impl<S: DownloadStore> DesktopApp<S> {
    pub(super) fn visible_downloads(&self) -> impl Iterator<Item = &Download> {
        let query = self.search_query.trim().to_ascii_lowercase();
        self.service.list_downloads().iter().filter(move |dl| {
            (if self.active_section == "seeding" {
                self.is_seeding(dl)
            } else {
                section_matches(&self.active_section, dl.status())
            }) && (query.is_empty() || dl.name().to_ascii_lowercase().contains(&query))
        })
    }

    pub(super) fn live_metrics(&self) -> LiveMetrics {
        let all = self.service.list_downloads();
        let mut counts = compute_counts(all);
        counts.seeding = all.iter().filter(|dl| self.is_seeding(dl)).count();
        let total_download_bps = all.iter().map(Download::speed_bytes_per_sec).sum();
        let (total_upload_bps, total_peers) = all
            .iter()
            .filter(|dl| dl.is_active() || self.is_seeding(dl))
            .filter_map(|dl| self.torrent_telemetry.get(&dl.id()))
            .fold((0u64, 0usize), |(up_acc, peers_acc), &(peers, up)| {
                (up_acc.saturating_add(up), peers_acc.saturating_add(peers))
            });
        let quota_warning = match self.service.quota_status() {
            QuotaStatus::Warning {
                used_bytes,
                limit_bytes,
            }
            | QuotaStatus::Exceeded {
                used_bytes,
                limit_bytes,
            } => Some(format!(
                "{} / {}",
                format_bytes(used_bytes),
                format_bytes(limit_bytes)
            )),
            QuotaStatus::Ok => None,
        };
        LiveMetrics {
            counts,
            total_download_bps,
            total_upload_bps,
            total_peers,
            quota_warning,
            month_downloaded_bytes: self.service.quota().total_bytes(),
            speed_history: self.speed_history.iter().copied().collect(),
            last_error: self.last_error.clone(),
            status_message: self.status_message.clone(),
            rate_limit_bps: *self.rate_limit_tx.borrow(),
            upload_limit_bps: self.torrent_controls.borrow().up,
            active_listen_port: self
                .torrent_adapter
                .get()
                .and_then(TorrentAdapter::listen_port),
        }
    }
}

/// One bounded baseline per WebView, containing scalar progress and cached file sizes.
#[derive(Default)]
pub(super) struct ProgressDelivery {
    baseline: Option<ProgressBaseline>,
    pub(super) retry: bool,
    failures: u8,
}

impl ProgressDelivery {
    fn send<S: DownloadStore>(
        &mut self,
        app: &DesktopApp<S>,
        full: bool,
        mut inject: impl FnMut(&str) -> Result<(), String>,
    ) -> Result<(), String> {
        if full {
            self.failures = 0;
        }
        let progress = if full {
            None
        } else {
            self.baseline.as_ref().and_then(|old| old.progress(app))
        };
        let (callback, json, full_baseline) = match &progress {
            Some(patch) => ("__biotorrentProgress", serde_json::to_string(patch), None),
            None => {
                let snapshot = app.snapshot();
                let baseline = ProgressBaseline::from_snapshot(&snapshot);
                (
                    "__biotorrentUpdate",
                    serde_json::to_string(&snapshot),
                    baseline,
                )
            }
        };
        let result = json
            .map_err(|error| error.to_string())
            .and_then(|json| inject(&format!("window.{callback}({json});")));
        match result {
            Ok(()) => {
                // Worker completion can change during injection. Remember only values
                // included in this submission so a later tick still sees the change.
                if let Some(patch) = &progress {
                    if self
                        .baseline
                        .as_mut()
                        .and_then(|baseline| baseline.acknowledge(patch))
                        .is_none()
                    {
                        self.baseline = None;
                    }
                } else {
                    self.baseline = full_baseline;
                }
                self.retry = false;
                self.failures = 0;
                Ok(())
            }
            Err(error) => {
                self.baseline = None;
                // Bound idle retries. A new command or transfer event can try again.
                self.failures = self.failures.saturating_add(1).min(3);
                self.retry = self.failures < 3;
                Err(error)
            }
        }
    }
}

pub(super) fn push_state<S: DownloadStore>(
    app: &mut DesktopApp<S>,
    webview: &wry::WebView,
    delivery: &mut ProgressDelivery,
    full: bool,
) {
    if let Err(error) = delivery.send(app, full, |script| {
        webview
            .evaluate_script(script)
            .map_err(|error| error.to_string())
    }) {
        app.last_error = Some(format!("WebView state delivery failed: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::InMemoryStore;
    use serde_json::Value;

    type App = DesktopApp<InMemoryStore>;
    fn fixture() -> (App, DownloadId) {
        let mut service = AppService::new(InMemoryStore::new());
        let id = service
            .add_download("Synthetic", DownloadKind::Torrent)
            .expect("add");
        service.start_download(id).expect("start");
        let mut app = DesktopApp::new(service);
        app.torrent_files.insert(
            id,
            [2, 7]
                .into_iter()
                .map(|index| TorrentFileEntry {
                    index,
                    relative_path: format!("part-{index}.bin"),
                    length_bytes: 100,
                    selected: true,
                })
                .collect(),
        );
        app.active_cancels.insert(id, watch::channel(false).0);
        (app, id)
    }
    fn send(delivery: &mut ProgressDelivery, app: &App, full: bool) -> (bool, Value) {
        let mut script = String::new();
        delivery
            .send(app, full, |s| {
                script = s.to_owned();
                Ok(())
            })
            .expect("delivery");
        let full = script.starts_with("window.__biotorrentUpdate(");
        let json = script
            .split_once('(')
            .expect("callback")
            .1
            .strip_suffix(");")
            .expect("end");
        (full, serde_json::from_str(json).expect("JSON"))
    }
    fn advance(app: &mut App, id: DownloadId, done: u64) {
        assert!(
            app.service
                .apply_transfer_event(&TransferEvent::Progress(TransferProgress {
                    id,
                    bytes_done: done,
                    bytes_total: Some(200),
                    speed_bytes_per_sec: 10,
                    downloaded_delta: 0,
                    is_checking: false,
                }))
        );
    }

    #[test]
    fn baselines_record_sent_seeding_values_even_when_the_worker_state_differs() {
        let (app, _) = fixture();
        let mut snapshot = app.snapshot();
        snapshot.downloads[0].is_seeding = true;
        let mut baseline = ProgressBaseline::from_snapshot(&snapshot).expect("known status");
        assert!(baseline.cards[0].progress.seeding);
        let mut patch = baseline.progress(&app).expect("same structure");
        assert!(!patch.downloads[0].is_seeding);
        // The submitted patch can differ from the worker state by acknowledgment time.
        patch.downloads[0].is_seeding = true;
        baseline.acknowledge(&patch).expect("known card");
        assert!(baseline.cards[0].progress.seeding);
        let next = baseline.progress(&app).expect("same structure");
        assert_eq!(next.downloads.len(), 1);
        assert!(!next.downloads[0].is_seeding);
    }

    #[test]
    fn sent_statuses_round_trip_and_unknown_statuses_require_a_full_baseline() {
        let (app, _) = fixture();
        let mut snapshot = app.snapshot();
        for status in [
            DownloadStatus::Queued,
            DownloadStatus::Checking,
            DownloadStatus::Downloading,
            DownloadStatus::Paused,
            DownloadStatus::Completed,
            DownloadStatus::Stopped,
            DownloadStatus::Failed,
        ] {
            snapshot.downloads[0].card.status = status.to_string();
            let baseline = ProgressBaseline::from_snapshot(&snapshot).expect("known status");
            assert_eq!(baseline.cards[0].progress.status, status);
        }
        snapshot.downloads[0].card.status = "FutureStatus".into();
        assert!(ProgressBaseline::from_snapshot(&snapshot).is_none());
        let mut baseline = ProgressBaseline::from_snapshot(&app.snapshot()).expect("baseline");
        let mut patch = baseline.progress(&app).expect("patch");
        patch.downloads = snapshot.downloads;
        assert!(baseline.acknowledge(&patch).is_none());
    }

    #[test]
    fn import_flag_changes_require_full_delivery_without_a_preview() {
        let (mut app, _) = fixture();
        app.runtime = Some(super::super::tests::manual_runtime());
        app.os_paths.data_dir = std::env::temp_dir().join(format!(
            "biotorrent-rejected-drop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let mut delivery = ProgressDelivery::default();
        assert!(send(&mut delivery, &app, false).0);
        app.drop_torrent("sample.torrent".into(), b"invalid metadata".to_vec());
        let (full, reading) = send(&mut delivery, &app, false);
        assert!(full, "starting an import must update the frontend guard");
        assert_eq!(reading["drop_import_pending"], true);
        assert!(reading["pending_torrent"].is_null());

        let deadline = Instant::now() + Duration::from_secs(5);
        while app.pending_drop.is_some() {
            app.drain_drop_events();
            assert!(Instant::now() < deadline, "import worker did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
        let (full, rejected) = send(&mut delivery, &app, false);
        assert!(full, "a rejected import must release the frontend guard");
        assert_eq!(rejected["drop_import_pending"], false);
        assert!(rejected["pending_torrent"].is_null());
        assert!(app.last_error.is_some());
        assert!(!app.os_paths.data_dir.exists());
    }

    #[test]
    fn preview_changes_require_full_delivery_when_a_tick_consumes_the_worker_event() {
        let (mut app, _) = fixture();
        let mut delivery = ProgressDelivery::default();
        assert!(send(&mut delivery, &app, false).0);
        app.pending_torrent = Some(PendingTorrentDto {
            path: "/synthetic/import.torrent".into(),
            name: "sample".into(),
            info_hash: "ab".repeat(20),
            total_bytes: 1,
            files: Vec::new(),
        });
        let (full, preview) = send(&mut delivery, &app, false);
        assert!(full, "a background tick must deliver the imported preview");
        assert_eq!(preview["pending_torrent"]["name"], "sample");
        app.cancel_pending_torrent();
        let (full, canceled) = send(&mut delivery, &app, false);
        assert!(full, "the same tick path must deliver cancellation");
        assert!(canceled["pending_torrent"].is_null());
    }

    #[test]
    fn a_newly_resolved_file_list_forces_one_full_update() {
        let (mut app, id) = fixture();
        let files = app.torrent_files.remove(&id).unwrap();
        let mut delivery = ProgressDelivery::default();
        assert!(send(&mut delivery, &app, true).0);
        app.torrent_files.insert(id, files);
        let (full, state) = send(&mut delivery, &app, false);
        assert!(full);
        assert_eq!(state["downloads"][0]["files"].as_array().unwrap().len(), 2);
        assert!(!send(&mut delivery, &app, false).0);
    }

    #[test]
    fn progress_omits_static_state_and_only_sends_changed_cards_and_files() {
        let (mut app, id) = fixture();
        let mut delivery = ProgressDelivery::default();
        assert!(send(&mut delivery, &app, false).0);
        advance(&mut app, id, 50);
        let sample = vec![0, 0, 20, 0, 0, 0, 0, 30];
        app.telemetry_tx
            .try_send(TorrentTelemetry::Sample(id, 3, 11, sample))
            .expect("telemetry");
        assert!(app.drain_transfer_events());
        let (full, patch) = send(&mut delivery, &app, false);
        assert!(!full);
        assert_eq!(patch["downloads"].as_array().expect("cards").len(), 1);
        assert_eq!(patch["downloads"][0]["files"], serde_json::json!([]));
        assert_eq!(patch["downloads"][0]["bytes_done"], 50);
        assert_eq!(patch["file_updates"].as_array().expect("files").len(), 2);
        for update in patch["file_updates"].as_array().expect("files") {
            assert!(update.get("relative_path").is_none());
        }
        for field in [
            "save_dir",
            "schedules",
            "detected_interfaces",
            "pending_torrent",
            "network_policy",
            "artwork_picker",
            "revealed_source_url",
        ] {
            assert!(patch.get(field).is_none(), "{field}");
        }
        let snapshot = serde_json::to_value(app.snapshot()).expect("full");
        for field in [
            "counts",
            "total_download_bps",
            "total_upload_bps",
            "total_peers",
            "quota_warning",
            "month_downloaded_bytes",
            "speed_history",
        ] {
            assert_eq!(patch[field], snapshot[field], "{field}");
        }
        let mut summary = snapshot["downloads"][0].clone();
        summary["files"] = serde_json::json!([]);
        assert_eq!(patch["downloads"][0], summary);
        app.drain_transfer_events();
        let (_, unchanged) = send(&mut delivery, &app, false);
        assert_eq!(unchanged["downloads"], serde_json::json!([]));
        assert_eq!(unchanged["file_updates"], serde_json::json!([]));
        assert!(app.changed_file_progress.is_empty());
    }

    #[test]
    fn file_samples_coalesce_and_short_nonempty_vectors_reset_missing_entries() {
        let (mut app, id) = fixture();
        app.torrent_file_progress
            .insert(id, vec![0, 0, 20, 0, 0, 0, 0, 40]);
        let mut delivery = ProgressDelivery::default();
        send(&mut delivery, &app, true);
        app.telemetry_tx
            .try_send(TorrentTelemetry::Sample(id, 0, 0, vec![0, 0, 60]))
            .expect("first");
        app.telemetry_tx
            .try_send(TorrentTelemetry::Sample(id, 0, 0, vec![0, 0, 100]))
            .expect("second");
        app.drain_transfer_events();
        let (_, patch) = send(&mut delivery, &app, false);
        let files = patch["file_updates"].as_array().expect("files");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["index"], 2);
        assert_eq!(files[0]["done_bytes"], 100);
        assert_eq!(files[0]["state"], "completed");
        assert_eq!(files[1]["index"], 7);
        assert_eq!(files[1]["done_bytes"], 0);
        app.telemetry_tx
            .try_send(TorrentTelemetry::Sample(id, 0, 0, vec![]))
            .expect("empty");
        app.drain_transfer_events();
        let (_, patch) = send(&mut delivery, &app, false);
        assert_eq!(patch["file_updates"], serde_json::json!([]));
        assert_eq!(app.torrent_file_progress[&id], vec![0, 0, 100]);
    }

    #[test]
    fn same_status_byte_changes_and_completion_are_delivered() {
        let (mut app, id) = fixture();
        let mut delivery = ProgressDelivery::default();
        send(&mut delivery, &app, true);
        for done in [10, 20] {
            advance(&mut app, id, done);
            let (_, patch) = send(&mut delivery, &app, false);
            assert_eq!(patch["downloads"][0]["bytes_done"], done);
            assert_eq!(patch["downloads"][0]["status"], "Downloading");
        }
        assert!(app.service.apply_transfer_event(&TransferEvent::Completed {
            id,
            final_path: "synthetic".into(),
            http_file_identity: None,
            bytes_total: 200,
            downloaded_delta: 0,
        }));
        let (_, patch) = send(&mut delivery, &app, false);
        assert_eq!(patch["downloads"][0]["status"], "Completed");
        assert_eq!(patch["downloads"][0]["speed_bps"], 0);
        // A stopped seeder retains Completed. Its seeding bit still invalidates a card.
        delivery.baseline.as_mut().expect("baseline").cards[0]
            .progress
            .seeding = true;
        assert_eq!(
            send(&mut delivery, &app, false).1["downloads"][0]["is_seeding"],
            false
        );
    }

    #[test]
    fn hidden_or_reordered_downloads_and_selection_changes_fall_back_to_full() {
        let (mut app, id) = fixture();
        let mut delivery = ProgressDelivery::default();
        send(&mut delivery, &app, true);
        app.active_section = "active".into();
        assert!(send(&mut delivery, &app, false).0);
        app.service.pause_download(id).expect("pause");
        let (full, snapshot) = send(&mut delivery, &app, false);
        assert!(full);
        assert_eq!(snapshot["downloads"], serde_json::json!([]));
        app.active_section = "all".into();
        send(&mut delivery, &app, true);
        app.selected_id = None;
        assert!(send(&mut delivery, &app, false).0);
        app.service
            .add_download("New", DownloadKind::Http)
            .expect("add");
        assert!(send(&mut delivery, &app, false).0);
        delivery
            .baseline
            .as_mut()
            .expect("baseline")
            .cards
            .reverse();
        assert!(send(&mut delivery, &app, false).0);
        app.search_query = "absent".into();
        assert!(send(&mut delivery, &app, false).0);
    }

    #[test]
    fn persistent_failure_stops_idle_retry_after_three_attempts() {
        let (app, _) = fixture();
        let mut delivery = ProgressDelivery::default();
        for attempt in 1..=3 {
            assert!(
                delivery
                    .send(&app, false, |_| Err("unavailable".into()))
                    .is_err()
            );
            assert_eq!(delivery.retry, attempt < 3);
        }
        assert!(send(&mut delivery, &app, true).0);
        assert_eq!(delivery.failures, 0);
    }

    #[test]
    fn failed_delivery_invalidates_baseline_and_retries_full_without_source_replay() {
        let (mut app, id) = fixture();
        let mut delivery = ProgressDelivery::default();
        send(&mut delivery, &app, true);
        advance(&mut app, id, 10);
        assert!(
            delivery
                .send(&app, false, |_| Err("synthetic delivery failure".into()))
                .is_err()
        );
        assert!(delivery.retry);
        assert!(delivery.baseline.is_none());
        let (full, snapshot) = send(&mut delivery, &app, false);
        assert!(full);
        assert!(!delivery.retry);
        assert_eq!(snapshot["revealed_source_url"], Value::Null);
        app.revealed_source_url = Some("https://example.invalid/one-shot".into());
        let (_, patch) = send(&mut delivery, &app, false);
        assert!(patch.get("revealed_source_url").is_none());
    }
}
