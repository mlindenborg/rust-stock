//! Orders (spec §8).

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Symbol;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum OrderSide {
    Buy,
    Sell,
}

impl OrderSide {
    #[inline]
    #[must_use]
    pub fn opposite(self) -> Self {
        match self {
            Self::Buy => Self::Sell,
            Self::Sell => Self::Buy,
        }
    }
}

impl fmt::Display for OrderSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Buy => "BUY",
            Self::Sell => "SELL",
        };
        f.write_str(s)
    }
}

/// Order type. `Limit` carries an `f64`, so like [`crate::RuleDecision`] this
/// enum derives `PartialEq` and deliberately not `Eq`.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum OrderType {
    Market,
    Limit { limit_price: f64 },
}

impl fmt::Display for OrderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Market => f.write_str("MARKET"),
            Self::Limit { limit_price } => write!(f, "LIMIT@{limit_price}"),
        }
    }
}

/// Lifecycle of an order, mirroring `orders.status` in `migrations/001_init.sql`.
///
/// The transitions themselves live in `positions::state_machine`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum OrderStatus {
    PendingNew,
    Acknowledged,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
}

impl fmt::Display for OrderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::PendingNew => "PENDING_NEW",
            Self::Acknowledged => "ACKNOWLEDGED",
            Self::PartiallyFilled => "PARTIALLY_FILLED",
            Self::Filled => "FILLED",
            Self::Cancelled => "CANCELLED",
            Self::Rejected => "REJECTED",
        };
        f.write_str(s)
    }
}

impl OrderStatus {
    /// Whether the order can still change quantity.
    #[inline]
    #[must_use]
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::PendingNew | Self::Acknowledged | Self::PartiallyFilled
        )
    }
}

/// An order the engine hands to the broker.
///
/// `id` is generated client-side and doubles as the idempotency key, so a
/// reconnect that re-sends the same order cannot double-fill it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Order {
    pub id: Uuid,
    pub symbol: Symbol,
    pub side: OrderSide,
    pub r#type: OrderType,
    pub quantity: u32,
    pub triggered_by: String,
    pub created_at: DateTime<Utc>,
}

impl Order {
    /// Notional value of the order at the given reference price.
    #[inline]
    #[must_use]
    pub fn notional(&self, price: f64) -> f64 {
        f64::from(self.quantity) * price
    }
}

/// Acknowledgement returned by a broker after submission.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrderAck {
    pub order_id: Uuid,
    pub broker_order_id: Option<String>,
    pub accepted: bool,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sides_flip_and_render_stably() {
        assert_eq!(OrderSide::Buy.opposite(), OrderSide::Sell);
        assert_eq!(OrderSide::Sell.to_string(), "SELL");
        assert_eq!(
            OrderType::Limit { limit_price: 12.5 }.to_string(),
            "LIMIT@12.5"
        );
    }
}
