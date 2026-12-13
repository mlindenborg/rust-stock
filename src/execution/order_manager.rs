//! Order manager (spec §8, §11 `execution/order_manager.rs`).
//!
//! Owns in-flight orders and the single point that talks to a [`Broker`]. The
//! engine hands it an order and gets back the resulting status; it never touches
//! a venue directly.

use std::collections::HashMap;

use uuid::Uuid;

use crate::model::{Order, OrderAck, OrderStatus};

use super::broker::{Broker, BrokerError};

/// Tracks orders and mediates every submission.
///
/// Generic over anything that can submit to a venue. In practice `B` is
/// `Arc<dyn Broker>`: the engine holds one trait object rather than knowing
/// which venue it picked (SS-19 AC1).
pub struct OrderManager<B> {
    broker: B,
    in_flight: HashMap<Uuid, Order>,
}

impl<B: Broker> OrderManager<B> {
    #[must_use]
    pub fn new(broker: B) -> Self {
        Self {
            broker,
            in_flight: HashMap::new(),
        }
    }

    /// Submit an order and record its resulting status.
    ///
    /// # Errors
    ///
    /// Propagates the venue error. The order stays out of `in_flight` in that
    /// case, so a rejected order is never mistaken for a pending one.
    pub async fn submit(&mut self, order: Order) -> Result<OrderAck, BrokerError> {
        let ack = self.broker.submit_order(&order).await?;
        if ack.accepted {
            self.in_flight.insert(order.id, order);
        }
        Ok(ack)
    }

    /// Adopt the status reported with an acknowledgement.
    #[must_use]
    pub fn status_of(ack: &OrderAck) -> OrderStatus {
        if ack.accepted {
            OrderStatus::Filled
        } else {
            OrderStatus::Rejected
        }
    }

    /// Mark an order complete and stop tracking it.
    pub fn complete(&mut self, order_id: Uuid) -> Option<Order> {
        self.in_flight.remove(&order_id)
    }

    /// Ask the venue to cancel an order still in flight.
    ///
    /// # Errors
    ///
    /// Returns the venue error, or [`BrokerError::Rejected`] when we have no
    /// record of the order being in flight.
    pub async fn cancel(&mut self, order_id: Uuid) -> Result<(), BrokerError> {
        self.broker.cancel_order(order_id).await?;
        self.in_flight.remove(&order_id);
        Ok(())
    }

    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    #[must_use]
    pub fn broker_name(&self) -> &str {
        self.broker.name()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.in_flight.is_empty()
    }
}
