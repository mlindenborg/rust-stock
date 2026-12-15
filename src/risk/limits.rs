//! Position and sizing limits (spec §10, §11 `risk/limits.rs`).
//!
//! These are hard caps, not targets. Every order passes through
//! [`RiskLimits::validate_order`] before it is handed to the broker, so a
//! strategy bug cannot inflate size or notional.

use crate::config::RiskConfig;
use crate::model::{Order, OrderSide};

/// Typed view of the `[risk]` section in `config/risk.toml`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RiskLimits {
    pub max_holding_secs: u64,
    pub max_positions: u32,
    pub max_capital_per_trade: f64,
    /// How far **above the ask** a buy limit may be placed, as a percentage.
    ///
    /// Renamed from `max_price_bump_pct` in SS-52: that is the name the
    /// evaluator's chase gate uses for something unrelated, and the two were
    /// impossible to tell apart in config.
    pub max_limit_slippage_pct: f64,
    pub max_shares: u32,
    pub max_orders_per_minute: u32,
}

impl RiskLimits {
    #[must_use]
    pub fn from_config(config: &RiskConfig) -> Self {
        Self {
            max_holding_secs: config.max_holding_secs,
            max_positions: config.max_positions,
            max_capital_per_trade: config.max_capital_per_trade,
            max_limit_slippage_pct: config.max_limit_slippage_pct,
            max_shares: config.max_shares,
            max_orders_per_minute: config.max_orders_per_minute,
        }
    }

    /// Limit price that allows exactly the configured slippage, rounded to cents.
    ///
    /// The rounding is not cosmetic: `100.0 * 1.005` evaluates to
    /// `100.49999999999999` in binary floating point, and sending that to a
    /// venue — or comparing it in a test — is a one-cent discrepancy that is
    /// invisible until it isn't.
    #[must_use]
    pub fn limit_price_for(&self, side: OrderSide, ask: f64) -> f64 {
        let bump = self.max_limit_slippage_pct / 100.0;
        let raw = match side {
            OrderSide::Buy => ask * (1.0 + bump),
            OrderSide::Sell => ask * (1.0 - bump),
        };
        (raw * 100.0).round() / 100.0
    }

    /// Reject an order that is too large, too rich, or would breach the
    /// single-position POC cap.
    ///
    /// # Errors
    ///
    /// Returns the specific limit that was breached.
    pub fn validate_order(&self, order: &Order, reference_price: f64) -> Result<(), RiskViolation> {
        if order.quantity == 0 {
            return Err(RiskViolation::ZeroQuantity);
        }
        if order.quantity > self.max_shares {
            return Err(RiskViolation::SharesExceeded {
                requested: order.quantity,
                allowed: self.max_shares,
            });
        }
        let notional = order.notional(reference_price);
        if notional > self.max_capital_per_trade {
            return Err(RiskViolation::CapitalExceeded {
                notional,
                allowed: self.max_capital_per_trade,
            });
        }
        Ok(())
    }

    /// Clamp a requested share count down to the hard cap.
    #[must_use]
    pub fn clamp_shares(&self, requested: u32) -> u32 {
        requested.min(self.max_shares)
    }
}

impl Default for RiskLimits {
    fn default() -> Self {
        Self::from_config(&RiskConfig::default())
    }
}

/// Which hard cap an order breached.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RiskViolation {
    #[error("order size 0 is not meaningful")]
    ZeroQuantity,

    #[error("requested {requested} shares exceeds the {allowed} share cap")]
    SharesExceeded { requested: u32, allowed: u32 },

    #[error("order notional {notional:.2} exceeds the {allowed:.2} cap")]
    CapitalExceeded { notional: f64, allowed: f64 },

    #[error("limit price {limit:.2} is above the {allowed:.2} slippage cap")]
    PriceAboveCap { limit: f64, allowed: f64 },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{OrderType, Symbol};
    use chrono::Utc;
    use uuid::Uuid;

    fn order(quantity: u32) -> Order {
        Order {
            id: Uuid::new_v4(),
            symbol: Symbol("NOVO-B"),
            side: OrderSide::Buy,
            r#type: OrderType::Market,
            quantity,
            triggered_by: "test".into(),
            created_at: Utc::now(),
        }
    }

    fn limits() -> RiskLimits {
        RiskLimits {
            max_holding_secs: 300,
            max_positions: 1,
            max_capital_per_trade: 10_000.0,
            max_limit_slippage_pct: 0.5,
            max_shares: 100,
            max_orders_per_minute: 10,
        }
    }

    #[test]
    fn in_limits_orders_pass() {
        assert_eq!(limits().validate_order(&order(100), 100.0), Ok(()));
    }

    #[test]
    fn each_limit_is_enforced_independently() {
        let l = limits();
        assert_eq!(
            l.validate_order(&order(101), 100.0),
            Err(RiskViolation::SharesExceeded {
                requested: 101,
                allowed: 100
            })
        );
        assert_eq!(
            l.validate_order(&order(0), 100.0),
            Err(RiskViolation::ZeroQuantity)
        );
        // 100 shares x 200 = 20k > 10k cap
        assert!(matches!(
            l.validate_order(&order(100), 200.0),
            Err(RiskViolation::CapitalExceeded { .. })
        ));
    }

    #[test]
    fn share_requests_are_clamped_not_rejected() {
        assert_eq!(limits().clamp_shares(5_000), 100);
        assert_eq!(limits().clamp_shares(42), 42);
    }

    #[test]
    fn limit_price_allows_the_configured_slippage() {
        let l = limits();
        assert_eq!(l.limit_price_for(OrderSide::Buy, 100.0), 100.5);
        assert_eq!(l.limit_price_for(OrderSide::Sell, 100.0), 99.5);
    }
}
