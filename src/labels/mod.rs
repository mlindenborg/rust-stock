//! Net-return labels for the local scorer (addendum 2 §2.8, story SS-29 / L5).
//!
//! The teaching signal is **what actually happened** in a simulated trade, not
//! another LLM's opinion. This module takes the quote history a replay produced
//! and the event that qualified, simulates the trade the strategy would have
//! made, and records the net result.
//!
//! ## Why the numbers matter more than the plumbing
//!
//! §2.8 is emphatic about how the label is computed, because every shortcut
//! here makes a model that evaluates well and loses money live:
//!
//! - **Enter at the ask after measured latency**, not at the event's price.
//! - **Exit at the bid** at the earlier of stop, take-profit or the deadline.
//! - **Subtract fees and slippage.**
//! - Record a `would_not_have_filled` flag rather than dropping the row.
//!
//! ## What "measured latency" means here
//!
//! The replay harness cannot know a provider's latency — that is T4's
//! measurement, and it has not run. So the builder takes the entry latency as an
//! **input**, in milliseconds, and records it on every row. A label built with a
//! guessed latency is still auditable: you can see what was assumed. A label
//! built with an assumed latency *baked in and forgotten* is not.

pub mod builder;

pub use builder::{
    CostAssumptions, DatasetEvent, EventQuotes, LabelAssumptions, LabelError, LabelStats,
    NetReturnLabel, build_dataset, build_label,
};
