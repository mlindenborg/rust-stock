//! Provider adapter seam (spec §11 `execution/broker_adapter.rs`).
//!
//! SS-6 puts broker implementations explicitly out of scope, so this file exists
//! only to fix the seam the broker epic fills in. It is the translation layer
//! between our domain [`Order`] and the provider's wire format, kept separate so
//! the engine never learns a venue's field names.
//!
//! When the broker is chosen (spec §5, §17), implement this trait and pass it to
//! [`super::order_manager::OrderManager`] instead of
//! [`super::broker::PaperBroker`].

use serde_json::Value;

use crate::model::{Order, OrderStatus};

use super::broker::BrokerError;

/// Where a venue tags its orders and versions its protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VenueRef<'a> {
    pub venue: &'a str,
    pub api_version: &'a str,
}

/// Translation between the domain order model and one provider's wire format.
pub trait BrokerAdapter: Send + Sync {
    /// Identifier of the venue this adapter speaks to.
    fn venue(&self) -> VenueRef<'_>;

    /// Render an order as the provider's request body.
    ///
    /// # Errors
    ///
    /// Returns [`BrokerError::Rejected`] when the order cannot be expressed in
    /// the venue's schema (for example a market type the venue does not offer).
    fn to_request(&self, order: &Order) -> Result<Value, BrokerError>;

    /// Interpret a venue response as a lifecycle status.
    ///
    /// Unknown statuses map to [`OrderStatus::Acknowledged`] rather than being
    /// invented, so an upstream rename degrades gracefully instead of silently
    /// reporting fills.
    fn to_status(&self, response: &Value) -> OrderStatus;
}

/// Default implementation over [`Order`]'s own `Serialize`.
///
/// Good enough to develop against while the venue is undecided; replaced per
/// provider once one is picked.
#[derive(Debug, Default)]
pub struct PassthroughAdapter;

impl BrokerAdapter for PassthroughAdapter {
    fn venue(&self) -> VenueRef<'_> {
        VenueRef {
            venue: "unselected",
            api_version: "0",
        }
    }

    fn to_request(&self, order: &Order) -> Result<Value, BrokerError> {
        serde_json::to_value(order)
            .map_err(|err| BrokerError::Rejected(format!("cannot encode order: {err}")))
    }

    fn to_status(&self, _response: &Value) -> OrderStatus {
        OrderStatus::Acknowledged
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{OrderSide, OrderType, Symbol};
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    fn order() -> Order {
        Order {
            id: Uuid::nil(),
            symbol: Symbol::AAPL,
            side: OrderSide::Buy,
            r#type: OrderType::Limit { limit_price: 195.5 },
            quantity: 10,
            triggered_by: "test".into(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn passthrough_encoding_preserves_the_domain_fields() {
        let body = PassthroughAdapter
            .to_request(&order())
            .expect("must encode");
        assert_eq!(body["symbol"], json!("AAPL"));
        assert_eq!(body["side"], json!("Buy"));
        assert_eq!(body["quantity"], json!(10));
        assert_eq!(body["type"], json!({"Limit": {"limit_price": 195.5}}));
    }

    #[test]
    fn unknown_venue_responses_do_not_report_fills() {
        let adapter = PassthroughAdapter;
        assert_eq!(
            adapter.to_status(&json!({"status": "???"})),
            OrderStatus::Acknowledged
        );
    }
}
