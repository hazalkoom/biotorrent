//! Shared bandwidth pacing across concurrent HTTP streams and segments.

use std::time::{Duration, Instant};

use tokio::sync::{Mutex, watch};

pub(super) struct SharedPacer {
    limit_bps: Option<u64>,
    pub(super) window_start: Instant,
    // Each segment keeps its position in this cumulative count across rate changes.
    pub(super) reserved_bytes: u64,
    // Billionths of a byte at window_start, retaining partial bytes at low rates.
    served_at_start: u128,
}

impl SharedPacer {
    const SCALE: u128 = 1_000_000_000;

    pub(super) fn new() -> Self {
        Self {
            limit_bps: None,
            window_start: Instant::now(),
            reserved_bytes: 0,
            served_at_start: 0,
        }
    }

    pub(super) fn served_at(&self, now: Instant) -> u128 {
        let elapsed = now.duration_since(self.window_start).as_nanos();
        self.served_at_start
            .saturating_add(elapsed.saturating_mul(u128::from(self.limit_bps.unwrap_or(0))))
    }

    pub(super) fn update_limit(&mut self, limit_bps: Option<u64>, now: Instant) {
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

    pub(super) fn reserve(&mut self, bytes: u64) -> u64 {
        self.reserved_bytes = self.reserved_bytes.saturating_add(bytes);
        self.reserved_bytes
    }

    pub(super) fn delay_until(&self, position: u64, now: Instant) -> Duration {
        let Some(rate) = self.limit_bps else {
            return Duration::ZERO;
        };
        let remaining = (u128::from(position) * Self::SCALE).saturating_sub(self.served_at(now));
        // At least one byte per second, so even u64::MAX bytes fit in Duration.
        Duration::from_nanos_u128(remaining.div_ceil(u128::from(rate)))
    }
}

pub(super) async fn pace_chunk(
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
