//! Positions (spec §8).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{OrderSide, Symbol};

/// An open position with entry tracking.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Position {
    pub symbol: Symbol,
    pub side: OrderSide,
    pub quantity: u32,
    pub avg_entry_price: f64,
    pub entry_time: DateTime<Utc>,
    pub triggered_by: String,
}

impl Position {
    #[inline]
    #[must_use]
    pub fn holding_duration_secs(&self, now: &DateTime<Utc>) -> f64 {
        (*now - self.entry_time).num_seconds() as f64
    }

    /// Whether the position has reached the configured holding target
    /// (spec: 5 minutes).
    ///
    /// **`>=`, and it is load-bearing.** The deadline structure (SS-50) sleeps
    /// until `entry_time + max_holding`, so the instant it wakes is *exactly*
    /// the target. With `>` that instant is not over target, `should_exit`
    /// returns `None`, and the engine spins forever on a deadline it has already
    /// reached — found by `an_injected_clock_drives_the_deadline`, which pinned
    /// the clock to the exact deadline and hung.
    ///
    /// The unit tests could never catch it: they use ages of 10 s and 400 s
    /// against targets of 300 s and 600 s, never the boundary itself.
    #[inline]
    #[must_use]
    pub fn is_over_holding_target(&self, now: &DateTime<Utc>, max_secs: u64) -> bool {
        self.holding_duration_secs(now) >= max_secs as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boundary itself, which nothing else covered.
    ///
    /// A position held for *exactly* the target must be over it, because that is
    /// the instant the deadline structure wakes at. With `>` the deadline fires,
    /// `should_exit` returns `None`, and the engine retries a deadline it has
    /// already reached — forever. `an_injected_clock_drives_the_deadline` hung
    /// on exactly this before the fix.
    #[test]
    fn exactly_the_target_is_over_the_target() {
        let position = Position {
            symbol: Symbol("NOVO-B"),
            side: OrderSide::Buy,
            quantity: 1,
            avg_entry_price: 100.0,
            entry_time: Utc::now() - chrono::Duration::seconds(300),
            triggered_by: "boundary".into(),
        };

        let exactly_at_target = position.entry_time + chrono::Duration::seconds(300);
        assert!(
            position.is_over_holding_target(&exactly_at_target, 300),
            "one second short must not be over"
        );

        let one_short = position.entry_time + chrono::Duration::seconds(299);
        assert!(
            !position.is_over_holding_target(&one_short, 300),
            "one second short must not be over"
        );
    }

    /// A target of zero closes immediately, for the same boundary reason.
    #[test]
    fn a_zero_target_closes_immediately() {
        let position = Position {
            symbol: Symbol("NOVO-B"),
            side: OrderSide::Buy,
            quantity: 1,
            avg_entry_price: 100.0,
            entry_time: Utc::now(),
            triggered_by: "zero".into(),
        };

        assert!(position.is_over_holding_target(&Utc::now(), 0));
    }

    #[test]
    fn holding_target_is_respected() {
        let entry = Utc::now() - chrono::Duration::seconds(400);
        let pos = Position {
            symbol: Symbol("NOVO-B"),
            side: OrderSide::Buy,
            quantity: 1,
            avg_entry_price: 100.0,
            entry_time: entry,
            triggered_by: "test".into(),
        };
        assert!(pos.is_over_holding_target(&Utc::now(), 300));
        assert!(!pos.is_over_holding_target(&Utc::now(), 600));
    }
}
