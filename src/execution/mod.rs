//! Execution layer (spec §8, §11): the broker seam, the provider adapter seam,
//! in-flight order tracking, and the idempotency that stops a reconnect from
//! double-filling.

pub mod broker;
pub mod broker_adapter;
pub mod idempotency;
pub mod order_manager;

pub use broker::{Broker, BrokerError, PaperBroker};
pub use broker_adapter::{BrokerAdapter, PassthroughAdapter, VenueRef};
pub use idempotency::IdempotencyLog;
pub use order_manager::OrderManager;
