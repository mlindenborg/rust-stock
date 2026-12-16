//! The baselines any model has to beat (addendum 2 §2.8, story SS-30 / L6).
//!
//! §2.8 is blunt about this: *if the LLM does not beat the best baseline by a
//! margin larger than its confidence interval, do not promote it — use the
//! simpler model.* That sentence is the entire reason this module exists. A
//! model that wins by a hair is indistinguishable from noise, and "we shipped a
//! model that was 4 bps better than random entry" is not a result.
//!
//! Four baselines, cheapest first:
//!
//! | Baseline | What it does |
//! |---|---|
//! | `Rules` | the rule engine's own decision, taken from the label's metadata |
//! | `BuyAll` | take every qualifying event, up to the position cap |
//! | `Random` | take a seeded random subset of the same size |
//! | `Gbm` | a gradient-boosted model on structured features |
//!
//! Each one is a function from a row to "take it or not", so the harness treats
//! them identically and the comparison is honest.

pub mod models;

pub use models::{Baseline, BaselineError, BaselineKind, BaselineResult};
