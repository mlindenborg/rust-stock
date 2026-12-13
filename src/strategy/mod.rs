//! Strategy layer (spec §11): qualify an event, evaluate the deterministic
//! rule set, and hand back an auditable [`RuleDecision`].
//!
//! Symbol resolution lives on `Symbol::from_str`, which is what the news feed
//! already calls. The separate `symbol_resolver` module was removed in the
//! 2026-12-13 codebase audit: a second resolution path (with alias suffixes
//! nothing asked for) whose only callers were its own tests. One way to turn a
//! ticker into a `Symbol`.

pub mod evaluator;
pub mod event_filter;
pub mod reason_codes;

pub use evaluator::{Evaluator, EvaluatorThresholds};
pub use event_filter::EventFilter;
pub use reason_codes::ReasonCode;
