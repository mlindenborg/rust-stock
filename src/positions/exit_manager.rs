//! Exit policy (spec §8, §11 `positions/exit_manager.rs`).
//!
//! Entries are the interesting part of the strategy, but exits are what keep the
//! POC inside its five-minute holding target. Everything here is a fixed rule:
//! a hit condition and the reason it was hit, nothing adaptive.

use chrono::{DateTime, Utc};

use crate::model::{Position, Quote};

/// Why an exit was triggered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    MaxHoldingTime,
    StopLoss,
    TakeProfit,
    SignalFlip,
    Manual,
}

impl ExitReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxHoldingTime => "MAX_HOLDING_TIME",
            Self::StopLoss => "STOP_LOSS",
            Self::TakeProfit => "TAKE_PROFIT",
            Self::SignalFlip => "SIGNAL_FLIP",
            Self::Manual => "MANUAL",
        }
    }
}

impl std::fmt::Display for ExitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fixed exit rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExitManager {
    max_holding_secs: u64,
    stop_loss_pct: Option<f64>,
    take_profit_pct: Option<f64>,
}

impl ExitManager {
    /// Holding-time-only policy: what the spec requires by default.
    #[must_use]
    pub fn holding_time_only(max_holding_secs: u64) -> Self {
        Self {
            max_holding_secs,
            stop_loss_pct: None,
            take_profit_pct: None,
        }
    }

    #[must_use]
    pub fn with_stop_loss_pct(mut self, pct: f64) -> Self {
        self.stop_loss_pct = Some(pct);
        self
    }

    #[must_use]
    pub fn with_take_profit_pct(mut self, pct: f64) -> Self {
        self.take_profit_pct = Some(pct);
        self
    }

    /// The holding target, for diagnostics and tests.
    #[must_use]
    pub const fn max_holding_secs(&self) -> u64 {
        self.max_holding_secs
    }

    /// Evaluate the exit, returning the first rule that fires.
    #[must_use]
    pub fn should_exit(
        &self,
        position: &Position,
        quote: Option<&Quote>,
        now: &DateTime<Utc>,
    ) -> Option<ExitReason> {
        if position.is_over_holding_target(now, self.max_holding_secs) {
            return Some(ExitReason::MaxHoldingTime);
        }

        let quote = quote?;
        let move_pct =
            ((quote.bid_price - position.avg_entry_price) / position.avg_entry_price) * 100.0;

        if self.stop_loss_pct.is_some_and(|stop| move_pct <= -stop) {
            return Some(ExitReason::StopLoss);
        }
        if self.take_profit_pct.is_some_and(|take| move_pct >= take) {
            return Some(ExitReason::TakeProfit);
        }
        None
    }
}

impl Default for ExitManager {
    /// 300 seconds, no price stops — exactly `config/risk.toml`'s defaults.
    fn default() -> Self {
        Self::holding_time_only(300)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::market_data::InMemoryQuoteProvider;
    use crate::model::{OrderSide, Symbol};

    fn position(entry: f64, age_secs: i64) -> Position {
        Position {
            symbol: Symbol("NOVO-B"),
            side: OrderSide::Buy,
            quantity: 10,
            avg_entry_price: entry,
            entry_time: Utc::now() - chrono::Duration::seconds(age_secs),
            triggered_by: "test".into(),
        }
    }

    #[test]
    fn holding_time_is_the_only_default_rule() {
        let manager = ExitManager::default();
        assert_eq!(
            manager.should_exit(&position(100.0, 60), None, &Utc::now()),
            None
        );
        assert_eq!(
            manager.should_exit(&position(100.0, 400), None, &Utc::now()),
            Some(ExitReason::MaxHoldingTime)
        );
    }

    #[test]
    fn price_stops_fire_in_both_directions() {
        let manager = ExitManager::holding_time_only(300)
            .with_stop_loss_pct(2.0)
            .with_take_profit_pct(5.0);
        // A quote has to be present for a price rule to fire.
        assert_eq!(
            manager.should_exit(&position(100.0, 10), None, &Utc::now()),
            None
        );

        // 10% below entry -> stop loss
        let down = InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 90.0);
        assert_eq!(
            manager.should_exit(&position(100.0, 10), Some(&down), &Utc::now()),
            Some(ExitReason::StopLoss)
        );

        // 10% above entry -> take profit
        let up = InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 110.0);
        assert_eq!(
            manager.should_exit(&position(100.0, 10), Some(&up), &Utc::now()),
            Some(ExitReason::TakeProfit)
        );

        // 1% move is inside both bands
        let flat = InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 101.0);
        assert_eq!(
            manager.should_exit(&position(100.0, 10), Some(&flat), &Utc::now()),
            None
        );
    }

    #[test]
    fn holding_time_outranks_price_rules() {
        let manager = ExitManager::holding_time_only(300).with_stop_loss_pct(2.0);
        let crashing = InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 1.0);
        assert_eq!(
            manager.should_exit(&position(100.0, 400), Some(&crashing), &Utc::now()),
            Some(ExitReason::MaxHoldingTime)
        );
    }
}
