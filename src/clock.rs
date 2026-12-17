//! Monotonic clock (spec §11, §9).
//!
//! Two clocks, two jobs, and mixing them is a bug:
//!
//! - Wall clock (`chrono::Utc::now()`) stamps events, and is subject to NTP
//!   stepping and slewing.
//! - This module stamps *durations*, using `std::time::Instant`. NTP cannot move
//!   it, so a latency percentile never shows a negative or wildly wrong number
//!   because the host clock was corrected mid-run.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// A monotonic timestamp. Cheap to copy, and never goes backwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mono(Instant);

impl Mono {
    #[must_use]
    pub fn now() -> Self {
        Self(Instant::now())
    }

    /// Elapsed nanoseconds since `earlier`.
    ///
    /// Used where microsecond resolution would round to zero — the benchmark
    /// rig's harness floor is a fraction of a microsecond, and reporting 0 us
    /// there would hide the only number that says the rig can be trusted.
    #[must_use]
    pub fn nanos_since(&self, earlier: Mono) -> u64 {
        self.0
            .saturating_duration_since(earlier.0)
            .as_nanos()
            .try_into()
            .unwrap_or(u64::MAX)
    }

    /// Elapsed milliseconds since `earlier`.
    ///
    /// Saturates at zero rather than going negative, which is what a corrected
    /// wall clock would do.
    #[must_use]
    pub fn millis_since(&self, earlier: Mono) -> f64 {
        self.0.saturating_duration_since(earlier.0).as_secs_f64() * 1_000.0
    }

    /// Elapsed microseconds since `earlier`, as [`u64`] for the audit table.
    #[must_use]
    pub fn micros_since(&self, earlier: Mono) -> u64 {
        self.0
            .saturating_duration_since(earlier.0)
            .as_micros()
            .try_into()
            .unwrap_or(u64::MAX)
    }
}

impl Default for Mono {
    fn default() -> Self {
        Self::now()
    }
}

/// Wall-clock timestamp in milliseconds since the Unix epoch.
///
/// Used for `t_receive` (spec §16) — the local wall clock when an event arrives.
/// Subject to NTP stepping/slewing; never use for duration math.
#[must_use]
pub fn wall_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time before Unix epoch")
        .as_millis() as i64
}

/// Verdict of a clock-drift check against a reference source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DriftVerdict {
    /// Drift is within the allowed tolerance.
    Ok,
    /// Clock is slewing (drifting continuously) beyond tolerance.
    Drifting { drift_ms: f64 },
    /// Clock stepped (jumped) backward or forward beyond tolerance.
    Stepped { step_back_ms: f64 },
}

/// Assess whether the local clock has drifted or stepped relative to a reference.
///
/// `local_ms` — local wall clock reading (e.g. from `wall_now_ms()`).
/// `reference_ms` — trusted reference reading (e.g. from NTP or a GPS source).
/// `tolerance_ms` — maximum allowed absolute difference before flagging.
pub fn assess_drift(local_ms: f64, reference_ms: f64, tolerance_ms: f64) -> DriftVerdict {
    let diff = local_ms - reference_ms;
    if diff.abs() <= tolerance_ms {
        return DriftVerdict::Ok;
    }
    // A large negative diff suggests the clock stepped backward.
    if diff < -tolerance_ms {
        DriftVerdict::Stepped {
            step_back_ms: diff.abs(),
        }
    } else {
        // A large positive diff suggests slewing forward.
        DriftVerdict::Drifting { drift_ms: diff }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn monotonic_time_only_moves_forward() {
        let start = Mono::now();
        let later = Mono::now();
        assert!(later >= start);
        assert!(later.millis_since(start) >= 0.0);
        assert!(later.millis_since(start) < 60_000.0);
    }

    #[test]
    fn elapsed_saturates_instead_of_going_negative() {
        let earlier = Mono::now();
        let later = Mono::now();
        assert_eq!(earlier.micros_since(later), 0);
        assert_eq!(earlier.millis_since(later), 0.0);
    }

    #[test]
    fn wall_now_ms_returns_epoch_milliseconds() {
        let ms = wall_now_ms();
        assert!(ms > 1_700_000_000_000); // After year 2023
        let parsed = chrono::DateTime::from_timestamp_millis(ms).expect("must parse");
        assert!(parsed <= Utc::now());
    }

    #[test]
    fn drift_is_judged_separately_for_slewing_and_stepping() {
        assert_eq!(assess_drift(0.0, 0.0, 50.0), DriftVerdict::Ok);
        assert_eq!(assess_drift(40.0, 0.0, 50.0), DriftVerdict::Ok);

        match assess_drift(200.0, 0.0, 50.0) {
            DriftVerdict::Drifting { drift_ms } => assert_eq!(drift_ms, 200.0),
            other => panic!("expected drifting, got {other:?}"),
        }

        match assess_drift(-500.0, 0.0, 50.0) {
            DriftVerdict::Stepped { step_back_ms } => assert_eq!(step_back_ms, 500.0),
            other => panic!("expected stepped, got {other:?}"),
        }
    }
}
