//! Schedule evaluation, quota enforcement, VPN kill-switch, and speed-limit policies.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use jiff::{ZonedDateTime, civil::Weekday as ClockWeekday};

use crate::adapters::torrent::{MIN_TORRENT_RATE_BPS, torrent_rate_too_low};
use crate::application::{DownloadStore, UiPreferences};
use crate::domain::network::{
    ConnectionConfig, KillSwitchDecision, NetworkInterfaceInfo, NetworkPolicy,
};
use crate::domain::quota::QuotaStatus;
use crate::domain::schedule::{
    ALL_WEEKDAYS, LocalTime, ScheduleAction, ScheduleRule, SeedingPolicy, Weekday,
};
use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, format_bytes};

use super::DesktopApp;
use super::torrent_worker::TorrentControls;

pub(super) const SCHEDULE_CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub(super) const SCHEDULE_PAUSE_MESSAGE: &str = "Transfers paused by active schedule.";

pub(super) fn effective_limits(
    prefs: &UiPreferences,
    action: ScheduleAction,
) -> (Option<u64>, Option<u64>) {
    let (down, up) = match action {
        ScheduleAction::Limited {
            download_bps,
            upload_bps,
        } => (download_bps, upload_bps),
        ScheduleAction::Allow | ScheduleAction::Pause => (None, None),
    };
    (
        min_optional_limit(prefs.download_limit_bps, down),
        min_optional_limit(prefs.upload_limit_bps, up),
    )
}

pub(super) fn torrent_rate_error(
    down: Option<u64>,
    up: Option<u64>,
    uploads_enabled: bool,
    http_tasks: u64,
) -> Option<&'static str> {
    if uploads_enabled && torrent_rate_too_low(up) {
        Some(
            "Torrent upload requires at least 16 KiB/s. Raise the limit or change the schedule before resuming.",
        )
    } else if torrent_rate_too_low(down) {
        Some(
            "Torrent download requires at least 16 KiB/s. Raise the limit or change the schedule before resuming.",
        )
    } else if down.is_some_and(|bps| bps > 0 && bps < MIN_TORRENT_RATE_BPS + http_tasks) {
        Some(
            "Torrent download requires 16 KiB/s plus 1 B/s per active HTTP download. Raise the limit or pause HTTP downloads before resuming.",
        )
    } else {
        None
    }
}

// Returns the per-HTTP-task and session-wide torrent caps after blocked torrents
// have been paused. Zero disables throttling, so every HTTP task needs 1 B/s.
fn download_shares(
    limit: Option<u64>,
    http_tasks: u64,
    torrent_active: bool,
) -> (Option<u64>, Option<u64>) {
    let Some(limit) = limit else {
        return (None, None);
    };
    if !torrent_active {
        return (Some((limit / http_tasks.max(1)).max(1)), Some(limit));
    }
    let equal = limit / (http_tasks + 1);
    if http_tasks > 0 && equal < MIN_TORRENT_RATE_BPS {
        let http_share = (limit - MIN_TORRENT_RATE_BPS) / http_tasks;
        (Some(http_share), Some(MIN_TORRENT_RATE_BPS))
    } else {
        (Some(equal), Some(equal))
    }
}

fn min_optional_limit(user: Option<u64>, schedule: Option<u64>) -> Option<u64> {
    match (
        user.filter(|&rate| rate > 0),
        schedule.filter(|&rate| rate > 0),
    ) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

pub(super) fn schedule_time(now: ZonedDateTime) -> Option<(Weekday, LocalTime)> {
    // Jiff represents an undetected system zone as an unknown zone with a UTC offset.
    if now.time_zone().is_unknown() {
        return None;
    }
    let weekday = match now.weekday() {
        ClockWeekday::Monday => Weekday::Mon,
        ClockWeekday::Tuesday => Weekday::Tue,
        ClockWeekday::Wednesday => Weekday::Wed,
        ClockWeekday::Thursday => Weekday::Thu,
        ClockWeekday::Friday => Weekday::Fri,
        ClockWeekday::Saturday => Weekday::Sat,
        ClockWeekday::Sunday => Weekday::Sun,
    };
    let time = LocalTime::new(now.hour() as u8, now.minute() as u8)?;
    Some((weekday, time))
}

impl<S: DownloadStore> DesktopApp<S> {
    pub fn enforce_kill_switch_with_interfaces(&mut self, interfaces: &[NetworkInterfaceInfo]) {
        if let KillSwitchDecision::Block { reason } = self.service.evaluate_kill_switch(interfaces)
        {
            self.pause_all_active();
            self.last_error = Some(reason.clone());
            self.status_message = Some(reason);
        }
    }

    /// Pauses active transfers when the monthly quota is exceeded and auto-pause is enabled.
    pub fn enforce_quota_policy(&mut self) {
        if !self.service.quota_policy().auto_pause_on_limit {
            return;
        }
        if let QuotaStatus::Exceeded {
            used_bytes,
            limit_bytes,
        } = self.service.quota_status()
        {
            self.pause_all_active();
            self.last_error = Some(format!(
                "Monthly quota reached ({} / {}); active transfers paused.",
                format_bytes(used_bytes),
                format_bytes(limit_bytes)
            ));
        }
    }

    /// Enforces configured schedule rules for the given `(weekday, time)`.
    ///
    /// Applies runtime speed caps without overwriting the user's persisted [`UiPreferences`] so
    /// leaving a `Limited` window restores the user's own limits automatically.
    pub fn enforce_schedule_at(&mut self, weekday: Weekday, time: LocalTime) {
        self.active_schedule_action = self.service.evaluate_schedule(weekday, time);
        if self.active_schedule_action == ScheduleAction::Pause {
            if self.has_active_transfers() {
                self.pause_all_active();
                self.status_message = Some(SCHEDULE_PAUSE_MESSAGE.to_owned());
            }
        } else if self.status_message.as_deref() == Some(SCHEDULE_PAUSE_MESSAGE) {
            self.status_message = None;
        }
        self.apply_effective_limits();
    }

    pub(super) fn active_download_counts(&self) -> (u64, bool) {
        let mut http_tasks = 0_u64;
        let mut torrent_active = false;
        for dl in self.service.list_downloads() {
            // A seeder still has a cancel handle, and a cancellation can precede
            // the domain transition. Count only downloads with both signals.
            if !dl.is_active() || !self.active_cancels.contains_key(&dl.id()) {
                continue;
            }
            match dl.kind() {
                DownloadKind::Http => http_tasks += 1,
                DownloadKind::Torrent => torrent_active = true,
            }
        }
        (http_tasks, torrent_active)
    }

    pub(super) fn torrent_start_rate_error(&self) -> Option<&'static str> {
        let (down, up) =
            effective_limits(self.service.ui_preferences(), self.active_schedule_action);
        let uploads = self.service.connection_config().allow_upload_and_seeding;
        let http_tasks = down.map_or(0, |_| self.active_download_counts().0);
        torrent_rate_error(down, up, uploads, http_tasks)
    }

    pub(super) fn apply_effective_limits(&mut self) {
        let (global_down, up) =
            effective_limits(self.service.ui_preferences(), self.active_schedule_action);
        let (http_tasks, torrent_active) =
            global_down.map_or((0, false), |_| self.active_download_counts());
        // Pending connection settings apply only to the next torrent session.
        let saved_uploads = self.service.connection_config().allow_upload_and_seeding;
        let live_uploads = self
            .torrent_adapter
            .get()
            .map_or(saved_uploads, |adapter| !adapter.is_upload_disabled());
        let live_error = torrent_rate_error(global_down, up, live_uploads, http_tasks);
        let queued_error = torrent_rate_error(global_down, up, saved_uploads, http_tasks);
        if live_error.is_some() || queued_error.is_some() {
            // Signal cancellation before publishing blocked controls, so a worker
            // finishing initialization cannot fail and discard a later resume.
            let seed_error = torrent_rate_error(None, up, live_uploads, 0);
            self.pause_limited_torrents(live_error, queued_error, seed_error);
        }

        let (http_down, down) = download_shares(
            global_down,
            http_tasks,
            torrent_active && live_error.is_none(),
        );
        // The HTTP share can change while the torrent session stays at its floor.
        if *self.rate_limit_tx.borrow() != http_down {
            self.rate_limit_tx.send_replace(http_down);
        }
        let previous = *self.torrent_controls.borrow();
        if previous.down == down && previous.up == up {
            return;
        }
        self.torrent_controls.send_replace(TorrentControls {
            down,
            up,
            seeding: self.service.seeding_policy(),
        });
        if let Some(adapter) = self.torrent_adapter.get() {
            if previous.down != down && !torrent_rate_too_low(down) {
                adapter.set_download_limit(down);
            }
            if previous.up != up && live_uploads && !torrent_rate_too_low(up) {
                adapter.set_upload_limit(up);
            }
        }
    }

    pub(super) fn pause_limited_torrents(
        &mut self,
        live_error: Option<&str>,
        queued_error: Option<&str>,
        seed_error: Option<&str>,
    ) {
        // A resume waiting for an old worker to exit is also a future start.
        if let Some(reason) = queued_error {
            let pending_torrents: HashSet<DownloadId> = self
                .service
                .list_downloads()
                .iter()
                .filter(|dl| {
                    dl.kind() == DownloadKind::Torrent
                        && self.pending_manual_starts.contains(&dl.id())
                })
                .map(Download::id)
                .collect();
            if !pending_torrents.is_empty() {
                self.pending_manual_starts
                    .retain(|id| !pending_torrents.contains(id));
                self.last_error = Some(reason.to_owned());
            }
        }
        let mut affected = Vec::new();
        for dl in self.service.list_downloads() {
            if dl.kind() != DownloadKind::Torrent {
                continue;
            }
            let error = match dl.status() {
                DownloadStatus::Queued => queued_error,
                DownloadStatus::Completed if self.is_seeding(dl) => seed_error,
                _ if dl.is_active() => live_error,
                _ => None,
            };
            if let Some(error) = error {
                affected.push((dl.id(), dl.status(), error));
            }
        }
        let mut pause_error = None;
        for (id, status, reason) in affected {
            // The caller rebalances once for the entire batch of cancellations.
            self.request_cancel(id);
            self.last_error = Some(reason.to_owned());
            if status != DownloadStatus::Completed
                && let Err(err) = self.service.pause_download(id)
            {
                pause_error = Some(format!("{reason} Failed to pause torrent: {err}"));
            }
        }
        if pause_error.is_some() {
            self.last_error = pause_error;
        }
    }

    pub(super) fn refresh_schedule(&mut self) {
        self.next_schedule_check = self
            .service
            .schedules()
            .iter()
            .any(|rule| rule.enabled)
            .then(|| Instant::now() + SCHEDULE_CHECK_INTERVAL);
        if self.next_schedule_check.is_none()
            && self.active_schedule_action == ScheduleAction::Allow
        {
            return;
        }
        if let Some((weekday, time)) = ZonedDateTime::try_from(std::time::SystemTime::now())
            .ok()
            .and_then(schedule_time)
        {
            self.enforce_schedule_at(weekday, time);
        } else {
            self.last_error = Some(String::from("Invalid local time for schedule evaluation."));
        }
    }

    pub(super) fn schedule_allows_start(&mut self) -> bool {
        self.refresh_schedule();
        if self.active_schedule_action == ScheduleAction::Pause {
            self.status_message = Some(SCHEDULE_PAUSE_MESSAGE.to_owned());
            return false;
        }
        true
    }

    pub(super) fn update_quota_policy(
        &mut self,
        monthly_limit_bytes: Option<u64>,
        auto_pause_on_limit: bool,
    ) {
        let mut policy = self.service.quota_policy().clone();
        policy.monthly_limit_bytes = monthly_limit_bytes;
        policy.auto_pause_on_limit = auto_pause_on_limit;
        if self.service.set_quota_policy(policy) {
            self.sample_torrent_payload();
            self.enforce_quota_policy();
            self.status_message = Some(String::from("Quota policy updated."));
        }
    }

    pub(super) fn update_seeding_policy(&mut self, raw: &str) {
        let policy = if raw == "stop_on_completion" {
            SeedingPolicy::StopOnCompletion
        } else {
            SeedingPolicy::SeedUntilStopped
        };
        if self.service.set_seeding_policy(policy) {
            self.torrent_controls
                .send_modify(|current| current.seeding = policy);
            if policy == SeedingPolicy::StopOnCompletion {
                self.stop_seeders();
            }
        }
    }

    pub(super) fn finish_schedule_edit(&mut self, saved: bool) {
        if saved {
            self.refresh_schedule();
        } else {
            self.last_error = Some(
                self.service
                    .take_storage_error()
                    .unwrap_or_else(|| String::from("Schedule no longer exists.")),
            );
        }
    }

    pub(super) fn add_schedule_preset(&mut self, preset: &str) {
        let (name, start, end, action) = match preset {
            "night_owl" => ("Night Owl", 23, 6, ScheduleAction::Allow),
            "work_hours" => (
                "Work Hours",
                9,
                17,
                ScheduleAction::Limited {
                    download_bps: Some(500 * 1024),
                    upload_bps: None,
                },
            ),
            "evening_peak" => ("Evening Peak", 19, 23, ScheduleAction::Pause),
            _ => {
                self.last_error = Some(String::from("Unknown schedule preset."));
                return;
            }
        };
        let (Some(start), Some(end)) = (LocalTime::new(start, 0), LocalTime::new(end, 0)) else {
            self.last_error = Some(String::from("Invalid schedule preset hours."));
            return;
        };
        let id = self.service.add_schedule(ScheduleRule {
            id: 0,
            name: name.to_owned(),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start,
            end,
            action,
        });
        self.finish_schedule_edit(id != 0);
    }

    pub(super) fn apply_network_policy(
        &mut self,
        kill_switch_enabled: bool,
        required_interface: String,
        proxy_url: Option<String>,
        disable_dht_on_proxy: bool,
    ) {
        let policy = NetworkPolicy {
            kill_switch_enabled,
            required_interface: Some(required_interface),
            proxy_url: proxy_url.or_else(|| self.service.network_policy().proxy_url.clone()),
            disable_dht_on_proxy,
        };
        if let Err(err) = self.service.set_network_policy(policy) {
            self.last_error = Some(err);
            return;
        }
        self.downloader = Self::http_downloader(&self.service).ok();
        self.rebuild_artwork_resolver();
        self.torrent_adapter_stale = true;
        self.maybe_reset_stale_torrent_adapter();
        if !self.torrent_adapter_stale {
            self.status_message = Some(String::from("Network privacy policy saved."));
        } else {
            self.status_message = Some(String::from(
                "Policy saved. Pause active torrents to apply new binding/proxy.",
            ));
        }
    }

    pub(super) fn apply_connection_config(&mut self, config: ConnectionConfig) {
        if let Err(err) = self.service.set_connection_config(config) {
            self.last_error = Some(err);
            return;
        }
        self.downloader = Self::http_downloader(&self.service).ok();
        if !self.service.connection_config().allow_upload_and_seeding {
            self.stop_seeders();
        }
        self.torrent_adapter_stale = true;
        self.maybe_reset_stale_torrent_adapter();
        if !self.torrent_adapter_stale {
            self.status_message = Some(String::from("Speed & connection settings saved."));
        } else {
            self.status_message = Some(String::from(
                "Settings saved. Pause active torrents to apply new listener/upload settings.",
            ));
        }
    }
}
