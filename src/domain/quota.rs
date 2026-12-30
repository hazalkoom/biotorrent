//! Pure domain rules for rate limits, bandwidth quota accounting, and queue concurrency.
//!
//! All byte counters and threshold calculations use exact unsigned integers (`u64` / `u128`),
//! never floating point, so quota enforcement never drifts or overflows.

use crate::domain::{Download, DownloadId, DownloadKind, DownloadStatus, Priority};

/// Direction of payload traffic counted against bandwidth quotas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficDirection {
    /// Bytes received from remote servers or peers.
    Download,
    /// Bytes uploaded/seeded to peers.
    Upload,
}

/// Optional transfer speed cap in bytes per second.
///
/// `None` represents unlimited speed; `Some(0)` is normalized to `None` so callers cannot
/// accidentally freeze transfers by passing zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RateLimit(Option<u64>);

impl RateLimit {
    /// Creates an unlimited [`RateLimit`].
    pub const fn unlimited() -> Self {
        Self(None)
    }

    /// Creates a [`RateLimit`] capped at `bytes_per_sec` (or unlimited if `0`).
    pub const fn bytes_per_sec(bytes_per_sec: u64) -> Self {
        if bytes_per_sec == 0 {
            Self(None)
        } else {
            Self(Some(bytes_per_sec))
        }
    }

    /// Returns the speed cap in bytes per second, or `None` if unlimited.
    pub const fn as_option(self) -> Option<u64> {
        self.0
    }
}

/// User-configured monthly payload quota budget and threshold policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaPolicy {
    /// Optional monthly budget in bytes (`None` = no quota limit).
    pub monthly_limit_bytes: Option<u64>,
    /// Percentage (`1..=100`) at which [`QuotaStatus::Warning`] triggers.
    pub warning_percent: u8,
    /// Whether active transfers should automatically pause when the quota is exceeded.
    pub auto_pause_on_limit: bool,
}

impl Default for QuotaPolicy {
    fn default() -> Self {
        Self {
            monthly_limit_bytes: None,
            warning_percent: 80,
            auto_pause_on_limit: true,
        }
    }
}

/// Result of evaluating [`QuotaTracker`] against [`QuotaPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaStatus {
    /// No limit configured or usage is below the warning threshold.
    Ok,
    /// Usage reached `warning_percent` of `limit_bytes` but has not exceeded `limit_bytes`.
    Warning {
        /// Combined application payload bytes used so far.
        used_bytes: u64,
        /// Configured monthly limit in bytes.
        limit_bytes: u64,
    },
    /// Usage reached or exceeded `limit_bytes`.
    Exceeded {
        /// Combined application payload bytes used so far.
        used_bytes: u64,
        /// Configured monthly limit in bytes.
        limit_bytes: u64,
    },
}

/// Exact integer counters of application payload bytes separated by protocol and direction.
///
/// Note: these counters estimate application payload traffic and may differ from an ISP meter
/// due to TCP/TLS/tracker/DHT framing and retransmits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuotaTracker {
    /// HTTP/HTTPS payload bytes downloaded.
    pub http_down_bytes: u64,
    /// HTTP/HTTPS payload bytes uploaded.
    pub http_up_bytes: u64,
    /// BitTorrent payload bytes downloaded.
    pub torrent_down_bytes: u64,
    /// BitTorrent payload bytes uploaded/seeded.
    pub torrent_up_bytes: u64,
}

impl QuotaTracker {
    /// Adds `delta_bytes` to the appropriate protocol/direction counter using saturating math.
    pub fn record(&mut self, kind: DownloadKind, direction: TrafficDirection, delta_bytes: u64) {
        match (kind, direction) {
            (DownloadKind::Http, TrafficDirection::Download) => {
                self.http_down_bytes = self.http_down_bytes.saturating_add(delta_bytes);
            }
            (DownloadKind::Http, TrafficDirection::Upload) => {
                self.http_up_bytes = self.http_up_bytes.saturating_add(delta_bytes);
            }
            (DownloadKind::Torrent, TrafficDirection::Download) => {
                self.torrent_down_bytes = self.torrent_down_bytes.saturating_add(delta_bytes);
            }
            (DownloadKind::Torrent, TrafficDirection::Upload) => {
                self.torrent_up_bytes = self.torrent_up_bytes.saturating_add(delta_bytes);
            }
        }
    }

    /// Returns total downloaded payload bytes across HTTP and BitTorrent.
    pub const fn total_download_bytes(&self) -> u64 {
        self.http_down_bytes.saturating_add(self.torrent_down_bytes)
    }

    /// Returns total uploaded payload bytes across HTTP and BitTorrent.
    pub const fn total_upload_bytes(&self) -> u64 {
        self.http_up_bytes.saturating_add(self.torrent_up_bytes)
    }

    /// Returns combined upload + download payload bytes.
    pub const fn total_bytes(&self) -> u64 {
        self.total_download_bytes()
            .saturating_add(self.total_upload_bytes())
    }

    /// Evaluates current usage against `policy` using overflow-safe `u128` arithmetic.
    pub fn evaluate(&self, policy: &QuotaPolicy) -> QuotaStatus {
        let Some(limit_bytes) = policy.monthly_limit_bytes else {
            return QuotaStatus::Ok;
        };
        if limit_bytes == 0 {
            return QuotaStatus::Exceeded {
                used_bytes: self.total_bytes(),
                limit_bytes,
            };
        }

        let used_bytes = self.total_bytes();
        if used_bytes >= limit_bytes {
            return QuotaStatus::Exceeded {
                used_bytes,
                limit_bytes,
            };
        }

        let warn_pct = u128::from(policy.warning_percent.clamp(1, 100));
        if u128::from(used_bytes) * 100 >= u128::from(limit_bytes) * warn_pct {
            return QuotaStatus::Warning {
                used_bytes,
                limit_bytes,
            };
        }

        QuotaStatus::Ok
    }

    /// Resets all four byte counters to zero (e.g. on monthly rollover or manual reset).
    pub fn reset(&mut self) {
        self.http_down_bytes = 0;
        self.http_up_bytes = 0;
        self.torrent_down_bytes = 0;
        self.torrent_up_bytes = 0;
    }
}

/// Queue concurrency policy selecting which `Queued` tasks should start next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueuePolicy {
    max_concurrent: usize,
}

impl Default for QueuePolicy {
    fn default() -> Self {
        Self { max_concurrent: 3 }
    }
}

impl QueuePolicy {
    /// Creates a [`QueuePolicy`] allowing at least `1` concurrent active download.
    pub fn new(max_concurrent: usize) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
        }
    }

    /// Returns the configured maximum number of simultaneous active downloads.
    pub const fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    /// Selects up to `max_concurrent - active_count` queued [`DownloadId`]s ordered by
    /// priority (`High > Normal > Low`) and then by ascending `id`.
    pub fn next_to_start(&self, downloads: &[Download]) -> Vec<DownloadId> {
        self.next_ready_to_start(downloads, |_| true)
    }

    /// Filter waiting tasks before assigning slots, still counting every active download.
    pub(crate) fn next_ready_to_start(
        &self,
        downloads: &[Download],
        ready: impl Fn(&Download) -> bool,
    ) -> Vec<DownloadId> {
        let active_count = downloads
            .iter()
            .filter(|d| {
                matches!(
                    d.status(),
                    DownloadStatus::Downloading | DownloadStatus::Checking
                )
            })
            .count();
        let available_slots = self.max_concurrent.saturating_sub(active_count);
        if available_slots == 0 {
            return Vec::new();
        }

        let mut queued: Vec<&Download> = downloads
            .iter()
            .filter(|d| {
                d.status() == DownloadStatus::Queued && !d.has_invalid_saved_partial() && ready(d)
            })
            .collect();

        queued.sort_by(|a, b| {
            priority_rank(b.priority())
                .cmp(&priority_rank(a.priority()))
                .then_with(|| a.id().as_u64().cmp(&b.id().as_u64()))
        });

        queued
            .into_iter()
            .take(available_slots)
            .map(Download::id)
            .collect()
    }
}

const fn priority_rank(priority: Priority) -> u8 {
    match priority {
        Priority::Low => 0,
        Priority::Normal => 1,
        Priority::High => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limit_treats_zero_as_unlimited() {
        assert_eq!(RateLimit::unlimited().as_option(), None);
        assert_eq!(RateLimit::bytes_per_sec(0).as_option(), None);
        assert_eq!(RateLimit::bytes_per_sec(1024).as_option(), Some(1024));
    }

    #[test]
    fn quota_tracker_separates_protocols_and_evaluates_thresholds() {
        let mut tracker = QuotaTracker::default();
        tracker.record(DownloadKind::Http, TrafficDirection::Download, 600);
        tracker.record(DownloadKind::Torrent, TrafficDirection::Upload, 200);

        assert_eq!(tracker.total_download_bytes(), 600);
        assert_eq!(tracker.total_upload_bytes(), 200);
        assert_eq!(tracker.total_bytes(), 800);

        let policy = QuotaPolicy {
            monthly_limit_bytes: Some(1000),
            warning_percent: 80,
            auto_pause_on_limit: true,
        };
        assert_eq!(
            tracker.evaluate(&policy),
            QuotaStatus::Warning {
                used_bytes: 800,
                limit_bytes: 1000
            }
        );

        tracker.record(DownloadKind::Torrent, TrafficDirection::Download, 250);
        assert_eq!(
            tracker.evaluate(&policy),
            QuotaStatus::Exceeded {
                used_bytes: 1050,
                limit_bytes: 1000
            }
        );

        tracker.reset();
        assert_eq!(tracker.total_bytes(), 0);
        assert_eq!(tracker.evaluate(&policy), QuotaStatus::Ok);
    }

    #[test]
    fn queue_policy_picks_highest_priority_and_respects_concurrency() {
        let mut d1 = Download::new(DownloadId::new(1), "low.iso", DownloadKind::Http).expect("ok");
        d1.set_priority(Priority::Low);

        let mut d2 = Download::new(DownloadId::new(2), "high.iso", DownloadKind::Http).expect("ok");
        d2.set_priority(Priority::High);

        let mut d3 =
            Download::new(DownloadId::new(3), "active.iso", DownloadKind::Http).expect("ok");
        d3.start().expect("start");

        let d4 = Download::new(DownloadId::new(4), "normal.iso", DownloadKind::Http).expect("ok");

        let policy = QueuePolicy::new(2);
        // 1 already active out of max 2 => 1 slot open => should pick d2 (High).
        assert_eq!(
            policy.next_to_start(&[d1, d2, d3, d4]),
            vec![DownloadId::new(2)]
        );
    }
}
