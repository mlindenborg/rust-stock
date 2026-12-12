//! Strategy layer (spec §11): qualify an event, resolve its symbol, evaluate the
//! deterministic rule set, and hand back an auditable [`RuleDecision`].

pub mod evaluator;
pub mod event_filter;
pub mod reason_codes;
pub mod symbol_resolver;

pub use evaluator::{Evaluator, EvaluatorThresholds};
pub use event_filter::EventFilter;
pub use reason_codes::ReasonCode;
pub use symbol_resolver::{resolve_symbol, resolve_symbols_in_text};
