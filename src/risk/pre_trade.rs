//! Pre-trade safety checks (spec §10, §11 `risk/pre_trade.rs`).
//!
//! Run after sizing and immediately before submission: a wide spread or a stale
//! quote means the price the rules saw is no longer the price we would pay, so
//! the order is skipped rather than filled into an unknown market.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::PreTradeConfig;
use crate::model::{Quote, Symbol};

/// Typed view of the `[pre_trade]` section in `config/strategy.toml`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreTradePolicy {
    pub max_spread_pct: f64,
    pub max_quote_age_ms: i64,
    pub min_fill_ratio: f64,
}

impl PreTradePolicy {
    #[must_use]
    pub fn from_config(config: &PreTradeConfig) -> Self {
        Self {
            max_spread_pct: config.max_spread_pct,
            max_quote_age_ms: config.max_quote_age_ms,
            min_fill_ratio: config.min_fill_ratio,
        }
    }

    /// Decide whether the order may proceed given the current quote.
    ///
    /// # Errors
    ///
    /// Returns the specific rejection when the quote is too wide or too old.
    pub fn check(
        &self,
        quote: &Quote,
        now: &DateTime<Utc>,
    ) -> Result<(), PreTradeRejection> {
        let spread_pct = quote.spread_pct();
        if spread_pct > self.max_spread_pct {
            return Err(PreTradeRejection::SpreadTooWide {
                symbol: quote.symbol,
                spread_pct,
            });
        }
        let age_ms = (now - quote.timestamp).num_milliseconds();
        if age_ms > self.max_quote_age_ms {
            return Err(PreTradeRejection::QuoteStale {
                symbol: quote.symbol,
                age_ms,
            });
        }
        Ok(())
    }

    /// Whether a paper fill ratio is acceptable.
    #[must_use]
    pub fn accepts_fill(&self, filled: u32, requested: u32) -> bool {
        if requested == 0 {
            return false;
        }
        f64::from(filled) / f64::from(requested) >= self.min_fill_ratio
    }
}

impl Default for PreTradePolicy {
    fn default() -> Self {
        Self::from_config(&PreTradeConfig::default())
    }
}

/// Why a pre-trade check failed.
///
/// The cap itself is deliberately not embedded: it lives in the config, and
/// duplicating it here would let the message drift from the rule.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PreTradeRejection {
    #[error("spread on {symbol} is {spread_pct:.2}% of mid, above the configured cap")]
    SpreadTooWide { symbol: Symbol, spread_pct: f64 },

    #[error("quote for {symbol} is {age_ms}ms old, above the configured staleness cap")]
    QuoteStale { symbol: Symbol, age_ms: i64 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::market_data::InMemoryQuoteProvider;
    use crate::model::Symbol;

    #[test]
    fn a_tight_fresh_quote_passes() {
        let policy = PreTradePolicy::default();
        let quote = InMemoryQuoteProvider::mock_quote(Symbol::AAPL, 200.0);
        assert_eq!(policy.check(&quote, &Utc::now()), Ok(()));
    }

    #[test]
    fn a_wide_spread_is_rejected() {
        let policy = PreTradePolicy::default();
        let mut quote = InMemoryQuoteProvider::mock_quote(Symbol::AAPL, 100.0);
        quote.ask_price = 110.0; // 4.8% spread vs the 0.5% cap
        assert!(matches!(
            policy.check(&quote, &Utc::now()),
            Err(PreTradeRejection::SpreadTooWide { .. })
        ));
    }

    #[test]
    fn a_stale_quote_is_rejected() {
        let policy = PreTradePolicy::default();
        let mut quote = InMemoryQuoteProvider::mock_quote(Symbol::AAPL, 100.0);
        quote.timestamp = Utc::now() - chrono::Duration::seconds(2);
        assert!(matches!(
            policy.check(&quote, &Utc::now()),
            Err(PreTradeRejection::QuoteStale { .. })
        ));
    }

    #[test]
    fn partial_fills_are_measured_against_the_ratio_floor() {
        let policy = PreTradePolicy::default();
        assert!(policy.accepts_fill(80, 100));
        assert!(!policy.accepts_fill(70, 100));
        assert!(!policy.accepts_fill(0, 0));
    }
}