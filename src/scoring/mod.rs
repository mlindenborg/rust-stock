//! The scoring seam (addendum 2 §2.3).
//!
//! This module holds both halves of the seam, deliberately in that order:
//!
//! - [`contracts`] — what crosses the boundary: [`ScoreRequest`] in,
//!   [`ScoreOutcome`] out, carrying a [`Score`] when the backend finished in
//!   time. Story SS-26 kept this half pure so it could land as a data-contract
//!   change while the feed review was in flight.
//! - [`scorer`] — the [`Scorer`] trait and the `rules` backend that is the
//!   baseline and fallback (story SS-25 / ticket L1).
//! - [`stage`] — the queue and per-event deadline, and the fail-closed NO-BUY
//!   path every non-`Scored` outcome takes.
//! - [`llm_scorer`] — the encoder/LLM backend (story SS-34 / ticket L10).
//!
//! The shape is fixed so a backend cannot break it: the trait takes a
//! `&ScoreRequest` and a deadline and returns a `ScoreOutcome`, so a backend
//! that cannot finish in time returns [`ScoreOutcome::Timeout`] instead of
//! blocking.
//!
//! The backend selection config lives in [`crate::config::ScorerConfig`],
//! beside the rest of the config, because config owns selection and the trait
//! owns answering.

pub mod bench_matrix;
pub mod contracts;
pub mod llm_scorer;
pub mod scorer;
pub mod stage;

pub use bench_matrix::{
    BatchMode, BenchCell, BenchResult, Quantization, SCORER_P99_BUDGET_US, ServingStack, Tier,
    render_table, run_cell,
};
pub use contracts::{Score, ScoreError, ScoreOutcome, ScoreRequest};
pub use llm_scorer::{LlmScorer, LlmScorerConfig};
pub use scorer::{RulesScorer, Scorer};
pub use stage::{ScoringStage, StageConfig, StageError, refusal_reason};
