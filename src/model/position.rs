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
        (now - self.entry_time).num_seconds() as f64
    }

    /// Whether the position has exceeded the configured holding target
    /// (spec: 5 minutes).
    #[inline]
    #[must_use]
    pub fn is_over_holding_target(&self, now: &DateTime<Utc>, max_secs: u64) -> bool {
        self.holding_duration_secs(now) > max_secs as f64
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn holding_target_is_respected() {
            let entry = Utc::now() - chrono::Duration::seconds(400);
            let pos = Position {
                symbol: Symbol::AAPL,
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
}