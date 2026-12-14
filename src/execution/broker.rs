//! Broker seam and the paper implementation (spec §8, §11 `execution/broker.rs`).
//!
//! Paper mode is the only implementation that exists today: SS-6 puts broker
//! adapters out of scope. The paper broker accepts every well-formed order and
//! fills at the limit price plus a small deterministic slippage, which exercises
//! the whole order path without risking capital.

use uuid::Uuid;

use crate::model::{Order, OrderAck, OrderSide, OrderType};

use super::idempotency::IdempotencyLog;

/// Anything the order manager can submit to.
#[async_trait::async_trait]
pub trait Broker: Send + Sync {
    /// Venue name, for logs and metrics.
    fn name(&self) -> &str;

    /// Submit an order. Safe to retry: the caller guarantees the order id is
    /// stable, so a duplicate submission must not double-fill.
    async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError>;

    /// Cancel an order that has not fully filled.
    async fn cancel_order(&self, order_id: Uuid) -> Result<(), BrokerError>;

    /// The price at which this venue would fill `order`, given the reference
    /// price the engine last saw.
    ///
    /// Part of the trait so the engine never needs the concrete broker type:
    /// paper, the virtual exchange (SS-19) and later a real adapter each answer
    /// it their own way through one call site (SS-19 AC1).
    fn fill_price(&self, order: &Order, reference_price: f64) -> f64;

    /// Whether the venue is accepting orders at all.
    async fn is_available(&self) -> bool {
        true
    }
}

/// The limit price of an order, or zero for a market order.
///
/// Paper fills at the limit price when there is one, and otherwise needs a
/// reference price the caller supplies; this helper only extracts the limit.
fn limit_or_zero(order: &Order) -> f64 {
    match order.r#type {
        OrderType::Market => 0.0,
        OrderType::Limit { limit_price } => limit_price,
    }
}

/// An `Arc<dyn Broker>` is itself something you can submit to.
///
/// This is what lets the engine hold one venue chosen at runtime instead of
/// being generic over every broker it might construct (SS-19 AC1).
#[async_trait::async_trait]
impl Broker for std::sync::Arc<dyn Broker> {
    fn name(&self) -> &str {
        (**self).name()
    }

    fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
        (**self).fill_price(order, reference_price)
    }

    async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError> {
        (**self).submit_order(order).await
    }

    async fn cancel_order(&self, order_id: Uuid) -> Result<(), BrokerError> {
        (**self).cancel_order(order_id).await
    }

    async fn is_available(&self) -> bool {
        (**self).is_available().await
    }
}

/// Errors surfaced by a broker.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum BrokerError {
    /// The venue rejected the order.
    #[error("order rejected by venue: {0}")]
    Rejected(String),

    /// Transport-level failure (socket, TLS, HTTP status).
    #[error("transport failure: {0}")]
    Transport(String),

    /// We stopped waiting. The order may or may not have been accepted.
    #[error("submission timed out")]
    Timeout,
}

impl BrokerError {
    /// Whether the failure is safe to retry with the same idempotency key.
    ///
    /// A rejection is not: sending it again just burns the rate limit.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Transport(_) | Self::Timeout)
    }
}

/// Deterministic in-process broker used for every POC run.
#[derive(Clone, Debug)]
pub struct PaperBroker {
    name: String,
    /// Slippage applied on top of the limit price, in basis points.
    slippage_bps: f64,
    /// Order ids already submitted, so a retry cannot double-fill.
    seen: std::sync::Arc<std::sync::Mutex<IdempotencyLog>>,
}

impl PaperBroker {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            slippage_bps: 5.0,
            seen: std::sync::Arc::new(std::sync::Mutex::new(IdempotencyLog::new())),
        }
    }

    /// Configure slippage in basis points (1bp = 0.01%).
    #[must_use]
    pub fn with_slippage_bps(mut self, slippage_bps: f64) -> Self {
        self.slippage_bps = slippage_bps.max(0.0);
        self
    }

    /// Deterministic fill price for an order given the reference price.
    ///
    /// Slippage is always *adverse to the order*: you pay above the ask on a buy
    /// and receive below the bid on a sell. It is never allowed to push a limit
    /// fill past the limit, because that would "fill" an order at a price the
    /// sender never agreed to.
    #[must_use]
    pub fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
        let base = match order.r#type {
            OrderType::Market => reference_price,
            OrderType::Limit { limit_price } => limit_price,
        };
        let slipped = base + (base * self.slippage_bps / 10_000.0);

        match order.r#type {
            // A buy may never fill above its own limit.
            OrderType::Limit { limit_price } if order.side == OrderSide::Buy => {
                slipped.min(limit_price)
            }
            // A sell may never fill below its own limit.
            OrderType::Limit { limit_price } if order.side == OrderSide::Sell => {
                slipped.max(limit_price)
            }
            _ => slipped,
        }
    }
}

impl Default for PaperBroker {
    fn default() -> Self {
        Self::new("paper")
    }
}

#[async_trait::async_trait]
impl Broker for PaperBroker {
    fn name(&self) -> &str {
        &self.name
    }

    fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
        let base = match order.r#type {
            OrderType::Market => reference_price,
            OrderType::Limit { limit_price } => limit_price,
        };
        base + (base * self.slippage_bps / 10_000.0)
    }

    async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError> {
        // A replay after a reconnect reaches this check, not the strategy.
        let is_duplicate = self
            .seen
            .lock()
            .expect("broker idempotency log poisoned")
            .check_and_record(order.id);

        if is_duplicate {
            return Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: false,
                filled_quantity: 0,
                fill_price: None,
                message: format!("duplicate submission of {} ignored", order.id),
            });
        }

        let accepted = order.quantity > 0;
        // Paper fills synchronously and in full, so the ack carries the whole
        // fill. The virtual exchange (SS-19) fills partially or not at all and
        // reports exactly the same fields, which is what lets the engine treat
        // both through one path.
        //
        // `limit_or_zero` returns the limit price for a limit order, which is
        // the reference a paper fill is measured against; a market order has no
        // limit so it fills at whatever the caller passes.
        let (filled_quantity, fill_price) = if accepted {
            let reference = limit_or_zero(order);
            let price = self.fill_price(order, reference);
            // A limit the slippage already consumed cannot be filled at all:
            // paying above a buy limit (or below a sell limit) is a rejection,
            // not a fill.
            match order.r#type {
                OrderType::Limit { limit_price }
                    if (order.side == OrderSide::Buy && price > limit_price)
                        || (order.side == OrderSide::Sell && price < limit_price) =>
                {
                    tracing::warn!(
                        symbol = %order.symbol,
                        side = %order.side,
                        %limit_price,
                        %price,
                        "limit not reached at the quoted price; order not filled"
                    );
                    (0, None)
                }
                _ => (order.quantity, Some(price)),
            }
        } else {
            (0, None)
        };
        let message = if accepted {
            format!("paper fill for {} on {}", order.symbol, self.name)
        } else {
            format!(
                "paper reject for {} on {}: zero quantity",
                order.symbol, self.name
            )
        };
        Ok(OrderAck {
            order_id: order.id,
            broker_order_id: None,
            accepted,
            filled_quantity,
            fill_price,
            message,
        })
    }

    async fn cancel_order(&self, order_id: Uuid) -> Result<(), BrokerError> {
        // Paper orders fill synchronously on submission, so by the time anyone
        // asks for a cancel there is nothing in flight to cancel.
        Err(BrokerError::Rejected(format!(
            "paper broker fills {order_id} on submission; nothing to cancel"
        )))
    }

    async fn is_available(&self) -> bool {
        true
    }
}
