//! Pure domain rules for time-based schedules and BitTorrent seeding policy.
//!
//! All schedule evaluation is deterministic and takes `(weekday, local_time)` as explicit
//! inputs so overnight windows, midnight rollovers, and Sunday->Monday boundaries can be
//! unit-tested without sleeping or reading the OS clock.

use std::fmt;

/// Bitmask covering all seven days of the week (`Mon`..`Sun`).
pub const ALL_WEEKDAYS: u8 = 0b0111_1111;

/// Day of the week for schedule bitmask matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weekday {
    /// Monday (`1 << 0`).
    Mon,
    /// Tuesday (`1 << 1`).
    Tue,
    /// Wednesday (`1 << 2`).
    Wed,
    /// Thursday (`1 << 3`).
    Thu,
    /// Friday (`1 << 4`).
    Fri,
    /// Saturday (`1 << 5`).
    Sat,
    /// Sunday (`1 << 6`).
    Sun,
}

impl Weekday {
    /// Returns the bitmask bit for this weekday (`1 << 0`..`1 << 6`).
    pub const fn bit(self) -> u8 {
        match self {
            Self::Mon => 1 << 0,
            Self::Tue => 1 << 1,
            Self::Wed => 1 << 2,
            Self::Thu => 1 << 3,
            Self::Fri => 1 << 4,
            Self::Sat => 1 << 5,
            Self::Sun => 1 << 6,
        }
    }

    /// Returns the preceding weekday (used when an overnight window crosses midnight).
    pub const fn previous(self) -> Self {
        match self {
            Self::Mon => Self::Sun,
            Self::Tue => Self::Mon,
            Self::Wed => Self::Tue,
            Self::Thu => Self::Wed,
            Self::Fri => Self::Thu,
            Self::Sat => Self::Fri,
            Self::Sun => Self::Sat,
        }
    }
}

/// Wall-clock local time (`00:00`..`23:59`) with 1-minute resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalTime {
    hour: u8,
    minute: u8,
}

impl LocalTime {
    /// Creates a [`LocalTime`] if `hour < 24` and `minute < 60`.
    pub const fn new(hour: u8, minute: u8) -> Option<Self> {
        if hour < 24 && minute < 60 {
            Some(Self { hour, minute })
        } else {
            None
        }
    }

    /// Converts minutes since midnight (`0..1440`) into [`LocalTime`].
    pub const fn from_minutes(total_minutes: u16) -> Option<Self> {
        if total_minutes < 24 * 60 {
            Some(Self {
                hour: (total_minutes / 60) as u8,
                minute: (total_minutes % 60) as u8,
            })
        } else {
            None
        }
    }

    /// Returns total minutes elapsed since `00:00`.
    pub const fn minutes_since_midnight(self) -> u16 {
        (self.hour as u16) * 60 + (self.minute as u16)
    }

    /// Returns the hour (`0..=23`).
    pub const fn hour(self) -> u8 {
        self.hour
    }

    /// Returns the minute (`0..=59`).
    pub const fn minute(self) -> u8 {
        self.minute
    }
}

impl fmt::Display for LocalTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// Transfer policy applied when a [`ScheduleRule`] window is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleAction {
    /// Transfers run normally (subject to global limits).
    Allow,
    /// Pause all active transfers during this window.
    Pause,
    /// Cap download/upload speeds during this window.
    Limited {
        /// Optional download cap in bytes per second.
        download_bps: Option<u64>,
        /// Optional upload cap in bytes per second.
        upload_bps: Option<u64>,
    },
}

/// User-configured time window and rate/pause action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleRule {
    /// Unique local rule identifier (`0` before persistence assigns an ID).
    pub id: u64,
    /// Human-readable label (e.g. `"Night Owl"`).
    pub name: String,
    /// Disabled rules are stored but ignored during evaluation.
    pub enabled: bool,
    /// Bitmask of [`Weekday`] bits (`ALL_WEEKDAYS` = every day).
    pub weekdays_mask: u8,
    /// Window start time (inclusive).
    pub start: LocalTime,
    /// Window end time (exclusive). If `start > end`, the window crosses midnight.
    pub end: LocalTime,
    /// Action to apply while inside `[start, end)`.
    pub action: ScheduleAction,
}

impl ScheduleRule {
    /// Returns `true` if this rule is enabled and `(weekday, time)` falls inside its window.
    ///
    /// Overnight windows (`start > end`, e.g. `23:00` -> `06:00`) match:
    /// - `time >= start` when `weekday` is in `weekdays_mask`, OR
    /// - `time < end` when `weekday.previous()` is in `weekdays_mask`.
    pub fn matches(&self, weekday: Weekday, time: LocalTime) -> bool {
        if !self.enabled {
            return false;
        }
        if self.start <= self.end {
            (self.weekdays_mask & weekday.bit()) != 0 && time >= self.start && time < self.end
        } else {
            let started_today = (self.weekdays_mask & weekday.bit()) != 0 && time >= self.start;
            let continued_from_yesterday =
                (self.weekdays_mask & weekday.previous().bit()) != 0 && time < self.end;
            started_today || continued_from_yesterday
        }
    }
}

/// Evaluates `rules` in order and returns the first matching enabled rule's [`ScheduleAction`],
/// defaulting to [`ScheduleAction::Allow`] when no rule matches.
pub fn evaluate_schedules(
    rules: &[ScheduleRule],
    weekday: Weekday,
    time: LocalTime,
) -> ScheduleAction {
    rules
        .iter()
        .find(|rule| rule.matches(weekday, time))
        .map(|rule| rule.action)
        .unwrap_or(ScheduleAction::Allow)
}

/// Post-completion BitTorrent seeding behavior.
///
/// The policy defaults to seeding until manually stopped. Actual uploads still require
/// `ConnectionConfig::allow_upload_and_seeding` to be enabled in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeedingPolicy {
    /// Continue seeding after download finishes until the user pauses/stops it (default).
    #[default]
    SeedUntilStopped,
    /// Automatically pause the torrent as soon as all selected pieces finish.
    StopOnCompletion,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(h: u8, m: u8) -> LocalTime {
        LocalTime::new(h, m).expect("valid time")
    }

    #[test]
    fn same_day_schedule_matches_half_open_interval() {
        let rule = ScheduleRule {
            id: 1,
            name: String::from("Work Hours"),
            enabled: true,
            weekdays_mask: Weekday::Mon.bit() | Weekday::Tue.bit(),
            start: t(9, 0),
            end: t(17, 0),
            action: ScheduleAction::Limited {
                download_bps: Some(500 * 1024),
                upload_bps: None,
            },
        };

        assert!(rule.matches(Weekday::Mon, t(9, 0)));
        assert!(rule.matches(Weekday::Mon, t(16, 59)));
        assert!(!rule.matches(Weekday::Mon, t(17, 0)));
        assert!(!rule.matches(Weekday::Wed, t(12, 0)));
    }

    #[test]
    fn overnight_schedule_crosses_midnight_and_sunday_rollover() {
        let rule = ScheduleRule {
            id: 2,
            name: String::from("Sunday Night"),
            enabled: true,
            weekdays_mask: Weekday::Sun.bit(),
            start: t(23, 0),
            end: t(6, 0),
            action: ScheduleAction::Allow,
        };

        assert!(rule.matches(Weekday::Sun, t(23, 30)));
        assert!(rule.matches(Weekday::Mon, t(2, 0)));
        assert!(!rule.matches(Weekday::Mon, t(6, 0)));
        assert!(!rule.matches(Weekday::Sun, t(2, 0)));
    }

    #[test]
    fn disabled_rule_never_matches_and_first_match_wins() {
        let disabled = ScheduleRule {
            id: 1,
            name: String::from("Disabled Pause"),
            enabled: false,
            weekdays_mask: ALL_WEEKDAYS,
            start: t(0, 0),
            end: t(23, 59),
            action: ScheduleAction::Pause,
        };
        let active = ScheduleRule {
            id: 2,
            name: String::from("Active Limit"),
            enabled: true,
            weekdays_mask: ALL_WEEKDAYS,
            start: t(18, 0),
            end: t(23, 0),
            action: ScheduleAction::Limited {
                download_bps: Some(1024),
                upload_bps: None,
            },
        };

        assert_eq!(
            evaluate_schedules(&[disabled, active], Weekday::Fri, t(20, 0)),
            ScheduleAction::Limited {
                download_bps: Some(1024),
                upload_bps: None
            }
        );
        assert_eq!(
            evaluate_schedules(&[], Weekday::Fri, t(20, 0)),
            ScheduleAction::Allow
        );
        assert_eq!(SeedingPolicy::default(), SeedingPolicy::SeedUntilStopped);
    }
}
