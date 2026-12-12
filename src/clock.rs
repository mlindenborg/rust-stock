//! Monotonic clock (spec §11, §9).
//!
//! Two clocks, two jobs, and mixing them is a bug:
//!
//! - Wall clock (`chrono::Utc::now()`) stamps events, and is subject to NTP
//!   stepping and slewing.
//! - This module stamps *durations*, using `std::time::Instant`. NTP cannot move
//!   it, so a latency percentile never shows a negative or wildly wrong number
//!   because the host clock was corrected mid-run.

use std::time::Instant;

/// A monotonic timestamp. Cheap to copy, and never goes backwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mono(Instant);

impl Mono {
    #[must_use]
    pub fn now() -> Self {
        Self(Instant::now())
    }

    /// Elapsed milliseconds since `earlier`.
    ///
    /// Saturates at zero rather than going negative, which is what a corrected
    /// wall clock would do.
    #[must_use]
    pub fn millis_since(&self, earlier: Mono) -> f64 {
        self.0
            .saturating_duration_since(earlier.0)
            .as_secs_f64()
            * 1_000.0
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

#[cfg(test)]
mod tests {
    use super::*;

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
}