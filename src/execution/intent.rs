//! What the decision stage hands to the execution task (handover 2 T6, story
//! SS-49).
//!
//! An [`Intent`] is a fully-formed order plus the notional the governor has
//! already reserved against it. Nothing in this type is decided: the sizing, the
//! limit price, the idempotent order id and the capital reservation all happen
//! in the decision stage, before anything is sent. The execution task's whole
//! job is to carry the order to the venue and report back what the venue said.
//!
//! ## Why the notional travels with the order
//!
//! The ack tells the decision stage how much filled, and only the decision stage
//! knows how much capital was reserved for the whole order. Sending the notional
//! alongside is what lets one place release exactly the unfilled part of a
//! reservation instead of guessing it from a price that may have moved.
//!
//! ## Why priority is a field, not a channel
//!
//! Two channels would make the ordering a property of which queue happened to
//! wake the worker first. One lane field on one intent type makes it a property
//! of the drain order, which is what the ticket asks to be provable.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{Order, OrderAck};

/// Which of the two queues an intent belongs to.
///
/// The ordering matters: an exit frees capital and closes a position, and an
/// entry consumes both. Under contention the exit goes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Lane {
    /// Closing a position. Drains first.
    Exit,
    /// Opening a position.
    Entry,
}

impl Lane {
    /// The stable name stored in audit and metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exit => "exit",
            Self::Entry => "entry",
        }
    }
}

/// One order, decided and reserved, on its way to the venue.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Intent {
    /// The order as the decision stage formed it, with its deterministic id.
    pub order: Order,
    /// Notional the governor reserved against this order.
    ///
    /// Travels with the order so the ack path can release exactly the unfilled
    /// fraction without recomputing a price that may have moved.
    pub notional: f64,
    /// Which queue this intent came from.
    pub lane: Lane,
}

/// What the venue said, on its way back to the decision stage.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Ack {
    /// The venue's acknowledgement, unchanged.
    pub ack: OrderAck,
    /// The notional that was reserved against the order this acks.
    pub notional: f64,
    /// Which queue the intent came from, carried through so the decision stage
    /// applies the right branch without re-deriving it from the order side.
    pub lane: Lane,
    /// Why a submission produced no ack at all, when it did not.
    ///
    /// A venue error is a real outcome and is reported as one rather than being
    /// swallowed: the decision stage needs it to break the circuit and to return
    /// the reservation.
    pub error: Option<String>,
}

impl Ack {
    /// An ack for a submission the venue accepted.
    #[must_use]
    pub const fn accepted(ack: OrderAck, notional: f64, lane: Lane) -> Self {
        Self {
            ack,
            notional,
            lane,
            error: None,
        }
    }

    /// An ack for a venue that answered and refused (SS-46).
    ///
    /// The venue looked at the order and said no, so nothing was bought and
    /// nothing is at risk: the reservation is safe to release.
    /// venue never answered, so the order may have been accepted and the cash
    /// must stay held (SS-46). `error` records which of the two this was.
    #[must_use]
    pub fn refused(order_id: Uuid, notional: f64, lane: Lane, message: String) -> Self {
        Self {
            ack: OrderAck {
                order_id,
                broker_order_id: None,
                accepted: false,
                filled_quantity: 0,
                fill_price: None,
                message: message.clone(),
            },
            notional,
            lane,
            error: None,
        }
    }

    /// An ack for a venue that never answered (SS-46).
    ///
    /// A timeout or a transport error: the order may or may not exist, so the
    /// cash must stay held.
    #[must_use]
    pub fn unanswered(order_id: Uuid, notional: f64, lane: Lane, message: String) -> Self {
        Self {
            ack: OrderAck {
                order_id,
                broker_order_id: None,
                accepted: false,
                filled_quantity: 0,
                fill_price: None,
                message: message.clone(),
            },
            notional,
            lane,
            error: Some(message),
        }
    }

    #[must_use]
    pub const fn is_accepted(&self) -> bool {
        self.error.is_none() && self.ack.accepted
    }

    /// Whether the venue answered and refused: nothing was bought, so the
    /// reservation is safe to give back.
    #[must_use]
    pub const fn is_venue_refusal(&self) -> bool {
        self.error.is_none() && !self.ack.accepted
    }

    /// Whether the venue never answered: the order may or may not exist.
    ///
    /// The case SS-46 documents as keep-the-reservation - releasing it would
    /// let a second order spend cash the first may still occupy.
    #[must_use]
    pub const fn is_unanswered(&self) -> bool {
        self.error.is_some()
    }
}
