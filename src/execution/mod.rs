//! Execution layer (spec §8, §11): the broker seam, in-flight order tracking,
//! and the idempotency that stops a reconnect from double-filling.
//!
//! `broker_adapter` was removed in the 2026-12-13 codebase audit: its
//! `BrokerAdapter` trait had one impl (`PassthroughAdapter`) and no caller, and
//! spec §11 already provides the provider seam as `execution::Broker`. Add a
//! second adapter with a real caller, or not at all.

pub mod broker;
pub mod executor;
pub mod idempotency;
pub mod intent;
pub mod order_manager;
pub mod virtual_exchange;

pub use broker::{Broker, BrokerError, PaperBroker};
pub use executor::{ExecutionHandle, ExecutionTask};
pub use idempotency::IdempotencyLog;
pub use intent::{Ack, Intent, Lane};
pub use order_manager::OrderManager;
pub use virtual_exchange::{Fill, ReactionDirection, Rng, VirtualExchange, VirtualExchangeConfig};
