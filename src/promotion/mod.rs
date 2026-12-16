//! Shadow mode, the promotion gate and one-switch rollback (addendum 2
//! section 2.10, story SS-35 / ticket L11).
//!
//! Replay improvement is not evidence of live improvement. That sentence is the
//! whole reason this module exists. A candidate that beats the baselines on a
//! held-out window has earned the right to be watched, not the right to trade.
//!
//! ## The three gates, in order
//!
//! 1. Replay: net-P&L improvement over the best baseline on the held-out
//!    walk-forward period, with confidence intervals (L6).
//! 2. Bias: every section 2.9 test clean for the candidate version (L9).
//! 3. Shadow: candidate decisions, logged without trading, consistent with
//!    replay within a pre-declared tolerance over a minimum number of events.
//!
//! The latency gate is recorded rather than evaluated here: scorer p50/p99 under
//! a 20-events-in-1-second burst belongs to the serving stack (L7, L10), and a
//! gate that cannot measure its own input reports that it could not run.
//!
//! ## What the gate is allowed to conclude
//!
//! Three outcomes, and only three. Promoted. Held, with the reason. Or no
//! profitable subset found - which section 2.10 says is a valid result and must
//! be reported plainly. There is deliberately no fourth outcome for a candidate
//! that nearly passed: a near miss is a hold.
//!
//! ## Why nothing here touches the engine
//!
//! Section 2.11 forbids wiring a learned scorer into the current serial loop,
//! and T6 (SS-49) is the ticket that decouples decision from execution. So this
//! module is written to be driven by a harness now and by the engine once T6
//! lands, and every piece of it is testable without either.

pub mod gate;
pub mod rollback;
pub mod shadow;

pub use gate::{GateOutcome, PromotionGate, PromotionThresholds, PromotionVerdict};
pub use rollback::{BackendSelection, LiveBackend, RollbackEntry};
pub use shadow::{ShadowComparison, ShadowLog, ShadowMode, ShadowRecord};
