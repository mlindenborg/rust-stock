//! Risk layer (spec §10, §11): hard sizing limits, pre-trade market checks, and
//! the circuit breaker that stops submission when the venue misbehaves.

pub mod circuit_breaker;
pub mod governor;
pub mod limits;
pub mod pre_trade;

pub use circuit_breaker::{BreakerState, CircuitBreaker};
pub use governor::{DenialReason, GovernorSnapshot, RiskGovernor};
pub use limits::{RiskLimits, RiskViolation};
pub use pre_trade::{PreTradePolicy, PreTradeRejection};
