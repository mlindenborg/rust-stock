//! Market data: quotes and trades (spec §7).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::Symbol;

/// A top-of-book quote for a symbol.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Quote {
    pub symbol: Symbol,
    pub bid_price: f64,
    pub ask_price: f64,
    pub bid_size: u32,
    pub ask_size: u32,
    /// Previous session close, when the provider supplies it. Used by the
    /// "don't chase" gate in the evaluator.
    pub previous_close: Option<f64>,
    pub timestamp: DateTime<Utc>,
}

impl Quote {
    /// Bid/ask spread in dollars.
    #[inline]
    #[must_use]
    pub fn spread(&self) -> f64 {
        self.ask_price - self.bid_price
    }

    /// Mid price.
    #[inline]
    #[must_use]
    pub fn mid_price(&self) -> f64 {
        (self.bid_price + self.ask_price) / 2.0
    }

    /// Spread as a percentage of the mid price; `0.0` when the book is empty.
    #[inline]
    #[must_use]
    pub fn spread_pct(&self) -> f64 {
        let mid = self.mid_price();
        if mid <= 0.0 {
            return 0.0;
        }
        (self.spread() / mid) * 100.0
    }

    /// Percentage move of the ask above the previous close.
    ///
    /// Returns `None` when no previous close is available.
    #[inline]
    #[must_use]
    pub fn ask_move_pct(&self) -> Option<f64> {
        let prev = self.previous_close?;
        if prev == 0.0 {
            return None;
        }
        Some(((self.ask_price - prev) / prev.abs()) * 100.0)
    }
}

/// A single trade print off the market-data feed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Trade {
    pub symbol: Symbol,
    pub price: f64,
    pub size: u32,
    pub timestamp: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(bid: f64, ask: f64, prev: Option<f64>) -> Quote {
        Quote {
            symbol: Symbol("NOVO-B"),
            bid_price: bid,
            ask_price: ask,
            bid_size: 100,
            ask_size: 100,
            previous_close: prev,
            timestamp: Utc::now(),
        }
    }

    #[test]
    fn spread_and_mid_are_derived() {
        let q = quote(99.0, 101.0, None);
        assert_eq!(q.spread(), 2.0);
        assert_eq!(q.mid_price(), 100.0);
        assert_eq!(q.spread_pct(), 2.0);
    }

    #[test]
    fn ask_move_pct_needs_a_previous_close() {
        assert!(quote(1.0, 1.0, None).ask_move_pct().is_none());
        assert!(quote(1.0, 1.0, Some(0.0)).ask_move_pct().is_none());
        assert_eq!(quote(98.0, 103.0, Some(100.0)).ask_move_pct(), Some(3.0));
    }
}
