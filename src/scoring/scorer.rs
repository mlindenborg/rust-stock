//! The `Scorer` trait and its `rules` backend (story SS-25 / ticket L1).
//!
//! One trait, several backends. `rules` is the deterministic baseline and the
//! fallback; `encoder` and `llm` arrive in L7/L10 and must not change this
//! signature. The trait is async and carries a deadline so a slow backend
//! cannot hold the scoring stage's queue — it returns
//! [`ScoreOutcome::Timeout`] instead (addendum 2 §2.4).
//!
//! The hot path never blocks on a scorer: the stage owns the queue and the
//! deadline, and it turns every non-`Scored` outcome into a fail-closed NO-BUY.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;

use super::contracts::{Score, ScoreOutcome, ScoreRequest};
use crate::briefing::EventType;
use crate::strategy::{Evaluator, EvaluatorThresholds};

/// Anything that can turn a [`ScoreRequest`] into a [`ScoreOutcome`].
///
/// Implementations must be cheap to share: the stage holds one behind an `Arc`.
/// Whether a backend *exists* is a config question answered by
/// [`crate::config::ScorerConfig::validate`]; this trait is only how a backend
/// that exists answers a request.
#[async_trait]
pub trait Scorer: Send + Sync + fmt::Debug {
    /// The backend name as it appears in config and in `Score::model_version`.
    fn name(&self) -> &str;

    /// Score one event. `deadline` is when the stage gives up on this event.
    ///
    /// Returning [`ScoreOutcome::Timeout`] is the correct way to honour it — a
    /// backend must never block past the deadline it was handed.
    async fn score(&self, request: &ScoreRequest, deadline: Duration) -> ScoreOutcome;

    /// Inference time of the last scored event, in microseconds.
    ///
    /// Defaults to zero for backends that do not track inference time.
    #[must_use]
    fn last_inference_us(&self) -> u64 {
        0
    }
}

/// The deterministic rules backend: the current evaluator, behind the trait.
///
/// This is the baseline every other backend has to beat and the fallback that
/// keeps scoring working when a learned backend is unavailable or times out
/// (addendum 2 §2.4, §2.5). It never blocks, so its deadline is advisory.
#[derive(Clone, Debug)]
pub struct RulesScorer {
    /// Thresholds mirrored from the evaluator, so the two cannot drift.
    thresholds: EvaluatorThresholds,
}

impl RulesScorer {
    /// Build the rules backend with the given thresholds.
    #[must_use]
    pub const fn new(thresholds: EvaluatorThresholds) -> Self {
        Self { thresholds }
    }

    /// The evaluator body this backend reports.
    #[must_use]
    pub fn evaluator(&self) -> Evaluator {
        Evaluator::new().with_thresholds(self.thresholds)
    }

    /// Derive a [`Score`] from a request.
    ///
    /// `None` when the request does not describe a tradable event, so the caller
    /// can fail closed rather than inventing a score.
    fn decide(&self, request: &ScoreRequest) -> Option<Score> {
        // The rules backend reports the deterministic gates' verdict as a
        // score, so the two can never disagree.
        let decision = self
            .evaluator()
            .evaluate(&request.to_news_event(), None, None);

        if !matches!(decision, crate::model::RuleDecision::Buy { .. }) {
            // A refused event produces no score at all. Reporting it as an
            // error rather than a zero is what keeps the stage's fail-closed
            // path the only route to a decision, and a zero `p_edge` would be
            // indistinguishable from a real "no edge" answer.
            return None;
        }

        Some(Score {
            event_id: request.event_id,
            // The rules backend reports the gate outcome, not a probability:
            // the gates passed, so the edge it predicts is "trade".
            p_edge: 1.0,
            // No net-edge estimate either. The rules backend has no cost model,
            // and inventing one would turn a gate into a forecast.
            expected_net_bps: 0.0,
            // Full confidence in the verdict, by construction: this backend
            // reports what it decided, not how sure it is.
            confidence: 1.0,
            // No event-type classification. Telling a guidance cut from a
            // guidance raise is what the learned backends are for, and guessing
            // it here would score an event against the wrong reaction history.
            // `Other` is the contract's own "no usable history" answer.
            event_type: EventType::Other,
            subject_is_ticker: true,
            // A stable name, not a derived one: `Score::validate` requires a
            // version, and the rules backend's identity is its name. The
            // thresholds that varied are on `EvaluatorThresholds` and are
            // recorded through the config version, not here.
            model_version: "rules".into(),
            briefing_hash: request.briefing_hash.clone(),
            latency_us: 0,
        })
    }
}

#[async_trait]
impl Scorer for RulesScorer {
    fn name(&self) -> &str {
        "rules"
    }

    async fn score(&self, request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
        match self.decide(request) {
            Some(score) => match score.validate() {
                Ok(()) => ScoreOutcome::Scored(score),
                Err(err) => ScoreOutcome::Error {
                    reason: format!("rules backend produced an invalid score: {err}"),
                },
            },
            None => ScoreOutcome::Error {
                reason: "event did not qualify: no tradable edge".to_string(),
            },
        }
    }
}
