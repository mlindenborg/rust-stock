//! The scoring seam's wire contract (addendum 2 §2.3).
//!
//! One module holds what crosses the scoring boundary: [`ScoreRequest`] in,
//! [`ScoreOutcome`] out, carrying a [`Score`] when the backend finished in time.
//!
//! Deliberately **not** in this module: the `Scorer` trait, the scoring stage
//! with its per-event deadline, the backend selection config, and the
//! `RulesScorer` / `EncoderScorer` / `LlmScorer` implementations. Those are
//! ticket L1 / story SS-25, which owns `rules` as the baseline and fallback and
//! the fail-closed NO-BUY path. Splitting them keeps this story a pure
//! data-contract change with no behavioural coupling to the engine, which is
//! what made it safe to land while the feed review is in flight.
//!
//! The shape is already fixed so L1 does not have to move it: the trait takes a
//! `&ScoreRequest` and a deadline and returns a `ScoreOutcome`, so a backend that
//! cannot finish in time returns [`ScoreOutcome::Timeout`] instead of blocking.

pub mod bench_matrix;
pub mod contracts;

pub use bench_matrix::{
    BatchMode, BenchCell, BenchResult, Quantization, SCORER_P99_BUDGET_US, ServingStack, Tier,
    render_table, run_cell,
};
pub use contracts::{Score, ScoreError, ScoreOutcome, ScoreRequest};
