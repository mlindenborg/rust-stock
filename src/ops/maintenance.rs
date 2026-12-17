//! The IB Gateway maintenance window (SS-61).
//!
//! IB Gateway restarts once a day by design and asks for a fresh two-factor
//! login about once a week. The window is the operator's declared "nobody is
//! trading now" period around those events, expressed in UTC and possibly
//! crossing midnight.
//!
//! The engine treats the window as a **gate on new positions only**. Open
//! positions and their exits keep running: a maintenance window must never
//! strand an open position, and the runbook's quiet-period check is on *new*
//! entries, not on unwinding.

use chrono::{DateTime, Timelike, Utc};

use crate::config::MaintenanceConfig;

/// A parsed maintenance window, ready to be asked "are we inside it?".
///
/// The bounds are minute-of-day in UTC. A window is `[start, end)` in
/// minute-of-day terms, and when `start > end` it wraps midnight — which is the
/// case the daily restart needs, since IB Gateway's restart lands in the small
/// hours when the EU venues are closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaintenanceWindow {
    enabled: bool,
    start_min: u32,
    end_min: u32,
}

impl MaintenanceWindow {
    /// Build a window from the config section.
    ///
    /// The bounds are re-parsed here rather than trusted from
    /// [`MaintenanceConfig::to_minutes`], because this type is built directly
    /// in tests and by the engine from an already-validated config, and a
    /// silently-dropped unparseable bound would widen the window to "always".
    ///
    /// # Errors
    ///
    /// Returns the raw bound text via [`crate::config::ConfigValidationError`]'s
    /// contract when it is not `HH:MM`.
    pub fn from_config(config: &MaintenanceConfig) -> Result<Self, String> {
        let (start, end) = config.to_minutes().map_err(|_| {
            format!(
                "maintenance window bounds {:?}..{:?} are not HH:MM UTC",
                config.start_utc, config.end_utc
            )
        })?;
        Ok(Self {
            enabled: config.enabled,
            start_min: start,
            end_min: end,
        })
    }

    /// A window that never blocks anything.
    #[must_use]
    pub const fn never() -> Self {
        Self {
            enabled: false,
            start_min: 0,
            end_min: 0,
        }
    }

    /// A window that blocks new positions at every minute.
    ///
    /// The fail-closed value for "the bounds are unusable and we do not know
    /// when it is safe to trade". Expressed as the full day `00:00..24:00`,
    /// which the comparisons below read as always-inside. `24:00` is not
    /// reachable from parsing (`parse` rejects hour 24), so this can only ever
    /// be built deliberately.
    #[must_use]
    pub const fn always() -> Self {
        Self {
            enabled: true,
            start_min: 0,
            end_min: 1440,
        }
    }

    /// Whether new positions are blocked at `now`.
    ///
    /// A window whose start equals its end is treated as empty rather than
    /// "all day": `HH:MM..HH:MM` is the natural way to write "no window", and
    /// treating it as midnight-wrapping would stop trading at every hour
    /// boundary.
    #[must_use]
    pub fn blocks_new_positions(&self, now: DateTime<Utc>) -> bool {
        if !self.enabled {
            return false;
        }
        let minute = minute_of_day(now);
        if self.start_min == self.end_min {
            return false;
        }
        if self.start_min < self.end_min {
            minute >= self.start_min && minute < self.end_min
        } else {
            // Wraps midnight: inside from `start` to end-of-day, or from
            // start-of-day to `end`.
            minute >= self.start_min || minute < self.end_min
        }
    }

    /// Seconds until the window opens, or `None` when it is closed or the
    /// window has no closure (start == end).
    ///
    /// Used to tell the operator when trading will resume, so the log line is
    /// an answer rather than just "blocked".
    #[must_use]
    pub fn secs_until_open(&self, now: DateTime<Utc>) -> Option<i64> {
        if !self.enabled || self.start_min == self.end_min {
            return None;
        }
        // A window with no opening inside it (the full day) has nothing to
        // wait for; reporting a negative delay would read as "already open".
        if i64::from(self.end_min) - i64::from(self.start_min) >= 1440 {
            return None;
        }
        let now_m = i64::from(minute_of_day(now));
        let start = i64::from(self.start_min);
        if self.start_min < self.end_min {
            return Some((start - now_m) * 60);
        }
        // Wrapping window: distance to the next `start`, forward in time.
        if now_m >= start {
            // Already past today's start: the next open is tomorrow's start.
            Some((start + 1440 - now_m) * 60)
        } else {
            Some((start - now_m) * 60)
        }
    }

    /// The window bounds as `(start, end)` minute-of-day, for logs and tests.
    #[must_use]
    pub const fn bounds(&self) -> (u32, u32) {
        (self.start_min, self.end_min)
    }

    /// Whether this window is enforced at all.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }
}

/// Minute of day in UTC for `dt`, ignoring seconds.
fn minute_of_day(dt: DateTime<Utc>) -> u32 {
    dt.hour() * 60 + dt.minute()
}

/// A UTC `HH:MM` timestamp for tests.
#[cfg(test)]
fn utc_at(hour: u32, minute: u32) -> DateTime<Utc> {
    chrono::DateTime::parse_from_rfc3339(&format!("2026-12-16T{hour:02}:{minute:02}:00+00:00"))
        .expect("test timestamp")
        .with_timezone(&chrono::Utc)
}

#[cfg(test)]
fn window(start: &str, end: &str) -> MaintenanceWindow {
    let config = MaintenanceConfig {
        enabled: true,
        start_utc: start.into(),
        end_utc: end.into(),
    };
    MaintenanceWindow::from_config(&config).expect("valid test bounds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disabled_window_blocks_nothing() {
        let w = MaintenanceWindow::never();
        assert!(!w.blocks_new_positions(utc_at(0, 0)));
        assert!(!w.blocks_new_positions(utc_at(23, 45)));
        assert!(!w.is_enabled());
    }

    #[test]
    fn a_same_day_window_blocks_inside_and_not_outside() {
        // 09:00..17:00 UTC, the EU continuous session.
        let w = window("09:00", "17:00");

        assert!(
            w.blocks_new_positions(utc_at(9, 0)),
            "start bound is inclusive"
        );
        assert!(w.blocks_new_positions(utc_at(12, 30)));
        assert!(
            !w.blocks_new_positions(utc_at(17, 0)),
            "end bound is exclusive"
        );
        assert!(!w.blocks_new_positions(utc_at(8, 59)));
        assert!(!w.blocks_new_positions(utc_at(17, 30)));
    }

    #[test]
    fn a_window_crossing_midnight_covers_both_wrapped_parts() {
        // The daily gateway restart: 23:30 UTC to 00:20 UTC.
        let w = window("23:30", "00:20");

        assert!(w.blocks_new_positions(utc_at(23, 30)), "start is inclusive");
        assert!(w.blocks_new_positions(utc_at(23, 59)));
        assert!(
            w.blocks_new_positions(utc_at(0, 0)),
            "after midnight is inside"
        );
        assert!(
            w.blocks_new_positions(utc_at(0, 19)),
            "minute before the end"
        );
        assert!(!w.blocks_new_positions(utc_at(0, 20)), "end is exclusive");
        assert!(!w.blocks_new_positions(utc_at(12, 0)), "midday is outside");
        assert!(!w.blocks_new_positions(utc_at(23, 29)));
    }

    #[test]
    fn an_empty_window_never_blocks() {
        // start == end is the natural way to write "no window"; treating it as
        // midnight-wrapping would stop trading at every hour boundary.
        let w = window("09:00", "09:00");
        assert!(!w.blocks_new_positions(utc_at(9, 0)));
        assert!(!w.blocks_new_positions(utc_at(0, 0)));
    }

    #[test]
    fn secs_until_open_is_forward_in_time_across_midnight() {
        let w = window("23:30", "00:20");

        // 23:30 -> the window itself; the next open is tomorrow 23:30, 24h away.
        assert_eq!(w.secs_until_open(utc_at(23, 30)), Some(24 * 3600));

        // 12:00 -> the same day 23:30, 11.5h away.
        assert_eq!(w.secs_until_open(utc_at(12, 0)), Some(11 * 3600 + 1800));

        // Inside the wrapped part (00:10) the window is open, so "until open"
        // is tomorrow 23:30.
        assert_eq!(w.secs_until_open(utc_at(0, 10)), Some(23 * 3600 + 1200));

        assert_eq!(
            MaintenanceWindow::never().secs_until_open(utc_at(12, 0)),
            None
        );
    }

    #[test]
    fn an_unparseable_bound_refuses_rather_than_guessing() {
        let config = MaintenanceConfig {
            enabled: true,
            start_utc: "half past eleven".into(),
            end_utc: "00:20".into(),
        };
        assert!(MaintenanceWindow::from_config(&config).is_err());

        // Out-of-range values are refused too: 25:00 is not a time.
        let config = MaintenanceConfig {
            enabled: true,
            start_utc: "25:00".into(),
            end_utc: "00:20".into(),
        };
        assert!(MaintenanceWindow::from_config(&config).is_err());

        // A missing colon is not a time either.
        let config = MaintenanceConfig {
            enabled: true,
            start_utc: "2330".into(),
            end_utc: "0020".into(),
        };
        assert!(MaintenanceWindow::from_config(&config).is_err());
    }

    #[test]
    fn a_seconds_bearing_bound_is_accepted_with_seconds_dropped() {
        // A stray ":00" that arrives from a copy-pasted log line must not break
        // the window; the second field is parsed and then ignored.
        let config = MaintenanceConfig {
            enabled: true,
            start_utc: "23:30:00".into(),
            end_utc: "00:20:45".into(),
        };
        let w = MaintenanceWindow::from_config(&config).expect("bounds with seconds parse");
        assert_eq!(w.bounds(), (23 * 60 + 30, 20));
        assert!(w.blocks_new_positions(utc_at(23, 45)));
        assert!(!w.blocks_new_positions(utc_at(0, 21)));
    }

    #[test]
    fn bounds_are_reported_for_logs() {
        let w = window("23:30", "00:20");
        assert_eq!(w.bounds(), (23 * 60 + 30, 20));
    }
}
