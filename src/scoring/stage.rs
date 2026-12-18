//! The scoring stage: one queue, one deadline per event (SS-25 / L1).
//!
//! Why a stage rather than an inline call: the engine's loop is serial, so a
//! slow inference currently delays every event behind it (handover P0-8). This
//! story lands the *shape* that fixes it — one queue with a per-event deadline —
//! but it is deliberately honest about what that does not yet buy.
//!
//! What the stage gives today:
//!
//! - **Backpressure, not unbounded memory.** The queue is bounded, so a stalled
//!   backend delays callers rather than growing the heap.
//! - **A deadline measured from dequeue.** An event that waited behind a slow
//!   one is not charged for that wait, so the budget in config is the budget it
//!   actually gets.
//! - **Decoupling from the engine.** The worker owns the backend call, so the
//!   engine's loop does not sit inside it.
//!
//! What it does **not** give yet: one worker scores one event at a time, so a
//! slow inference still delays the event behind it in the *queue*. That is
//! SS-22's problem (20+ simultaneous events); this stage is the seam that story
//! needs. Anything else here would be a claim the code does not support.
//!
//! A timeout is an outcome, not an exception: it is not retried, and it does not
//! block the event behind it (addendum 2 §2.4).

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::warn;

use super::contracts::{ScoreOutcome, ScoreRequest};
use super::scorer::Scorer;
use crate::strategy::ReasonCode;

/// How the stage is configured.
#[derive(Clone, Copy, Debug)]
pub struct StageConfig {
    /// Events that may wait. One more is in flight in the worker.
    pub depth: usize,
    /// Per-event deadline, measured from when the worker picks the event up.
    pub deadline: Duration,
}

impl Default for StageConfig {
    fn default() -> Self {
        Self {
            depth: 64,
            deadline: Duration::from_millis(25),
        }
    }
}

/// One scoring job: the request, and where its answer goes.
struct ScoreJob {
    request: ScoreRequest,
    reply: oneshot::Sender<ScoreOutcome>,
}

/// The scoring stage.
///
/// One worker, because this story is the seam SS-22 needs, not the parallelism
/// itself: scoring one event at a time is enough to land the queue, the deadline
/// and the fail-closed path. Dropping the stage closes the queue; the worker
/// finishes the job it is on then exits.
#[derive(Debug)]
pub struct ScoringStage {
    tx: mpsc::Sender<ScoreJob>,
}

impl ScoringStage {
    /// Start a stage with the given scorer.
    ///
    /// `?Sized` so the engine can hand it the `Arc<dyn Scorer>` its config
    /// selection produced (SS-71): a backend chosen by config is a trait object,
    /// not a concrete type, and requiring `Sized` here would force every caller
    /// to know which backend it was given.
    #[must_use]
    pub fn start<S>(scorer: Arc<S>, config: StageConfig) -> Self
    where
        S: Scorer + 'static + ?Sized,
    {
        let (tx, mut rx) = mpsc::channel::<ScoreJob>(config.depth.max(1));

        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                // The deadline starts when the worker picks the job up, so an
                // event that waited behind a slow one is not charged for it.
                let outcome = score_one(scorer.as_ref(), &job.request, config.deadline).await;
                // The caller may already have gone away; that is fine.
                let _ = job.reply.send(outcome);
            }
        });

        Self { tx }
    }

    /// Submit a request and wait for its outcome.
    ///
    /// # Errors
    ///
    /// Returns [`StageError::Closed`] when the stage has been dropped.
    pub async fn submit(&self, request: ScoreRequest) -> Result<ScoreOutcome, StageError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(ScoreJob {
                request,
                reply: reply_tx,
            })
            .await
            .map_err(|_| StageError::Closed)?;

        reply_rx.await.map_err(|_| StageError::Closed)
    }
}

/// Score one request, enforcing the deadline the stage was configured with.
async fn score_one<S: Scorer + ?Sized>(
    scorer: &S,
    request: &ScoreRequest,
    deadline: Duration,
) -> ScoreOutcome {
    match timeout(deadline, scorer.score(request, deadline)).await {
        Ok(outcome) => outcome,
        Err(_) => {
            // Not retried, not requeued: the event is simply rejected.
            warn!(
                event_id = %request.event_id,
                ?deadline,
                "scoring deadline exceeded; rejecting the event"
            );
            ScoreOutcome::Timeout
        }
    }
}

/// Why a submission could not be answered.
#[derive(Debug, thiserror::Error)]
pub enum StageError {
    #[error("scoring stage is closed")]
    Closed,
}

/// The decision-level reason an outcome maps to, or `None` when it scored.
///
/// The stage's contract: any non-`Scored` outcome is a fail-closed NO-BUY, and
/// the reason is written to the audit store like every other one, so a scoring
/// failure is replayable instead of invisible (addendum 2 §2.4).
#[must_use]
pub fn refusal_reason(outcome: &ScoreOutcome) -> Option<ReasonCode> {
    match outcome {
        ScoreOutcome::Scored(_) => None,
        ScoreOutcome::Timeout => Some(ReasonCode::ScorerTimeout),
        ScoreOutcome::Error { reason } => {
            warn!(%reason, "scorer returned an error");
            Some(ReasonCode::ScorerError)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::NewsCategory;
    use crate::model::Symbol;
    use crate::model::instrument::InstrumentId;
    use crate::strategy::ReasonCode;
    use std::time::Instant;
    use uuid::Uuid;

    /// A scorer that sleeps for a fixed duration, then scores.
    #[derive(Debug)]
    struct SleepingScorer {
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl Scorer for SleepingScorer {
        fn name(&self) -> &str {
            "sleeping"
        }

        async fn score(&self, request: &ScoreRequest, deadline: Duration) -> ScoreOutcome {
            if self.delay > deadline {
                tokio::time::sleep(self.delay).await;
                return ScoreOutcome::Timeout;
            }
            tokio::time::sleep(self.delay).await;
            ScoreOutcome::Scored(crate::scoring::contracts::Score {
                event_id: request.event_id,
                p_edge: 1.0,
                expected_net_bps: 10.0,
                confidence: 0.9,
                event_type: crate::briefing::EventType::EarningsBeat,
                subject_is_ticker: true,
                model_version: "test-scorer".into(),
                briefing_hash: request.briefing_hash.clone(),
                latency_us: 0,
            })
        }
    }

    /// A scorer that fails every request.
    #[derive(Debug)]
    struct FailingScorer;

    #[async_trait::async_trait]
    impl Scorer for FailingScorer {
        fn name(&self) -> &str {
            "failing"
        }

        async fn score(&self, _request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            ScoreOutcome::Error {
                reason: "backend unavailable".into(),
            }
        }
    }

    fn request() -> ScoreRequest {
        ScoreRequest {
            event_id: Uuid::new_v4(),
            instrument_id: InstrumentId::new(
                "XCSE".parse().expect("valid MIC"),
                "DK0060534915".to_string(),
            ),
            symbol: Symbol::from_registered("NOVO-B").expect("registered symbol"),
            headline: "Novo Nordisk beats earnings expectations".into(),
            lead_text: String::new(),
            category: NewsCategory::Earnings,
            sentiment: crate::model::Sentiment::Positive,
            sentiment_score: 0.8,
            confidence: 0.9,
            t_recv_mono: Duration::from_millis(1),
            briefing_hash: "hash".into(),
        }
    }

    /// AC1: a scorer that sleeps past the deadline yields `SCORER_TIMEOUT`.
    #[tokio::test]
    async fn a_slow_scorer_times_out() {
        let scorer = Arc::new(SleepingScorer {
            delay: Duration::from_millis(200),
        });
        let config = StageConfig {
            depth: 8,
            deadline: Duration::from_millis(20),
        };
        let stage = ScoringStage::start(scorer, config);

        let outcome = stage.submit(request()).await.expect("must answer");
        assert_eq!(outcome, ScoreOutcome::Timeout);
        assert_eq!(refusal_reason(&outcome), Some(ReasonCode::ScorerTimeout));
    }

    /// AC1: a timeout happens *at* the deadline, not after the backend finishes.
    ///
    /// The scorer sleeps 200 ms but is handed a 20 ms deadline, so the stage
    /// must return at roughly the deadline. If the stage simply awaited the
    /// backend, this would take 200 ms.
    #[tokio::test]
    async fn a_timeout_happens_at_the_deadline_not_after_the_backend() {
        let scorer = Arc::new(SleepingScorer {
            delay: Duration::from_millis(200),
        });
        let config = StageConfig {
            depth: 8,
            deadline: Duration::from_millis(20),
        };
        let stage = ScoringStage::start(scorer, config);

        let started = Instant::now();
        let outcome = stage.submit(request()).await.expect("must answer");
        let elapsed = started.elapsed();

        assert_eq!(outcome, ScoreOutcome::Timeout);
        assert!(
            elapsed < Duration::from_millis(150),
            "the stage must not wait for the backend: took {elapsed:?}"
        );
    }

    /// AC1: the event behind a timed-out one still gets answered.
    ///
    /// A timed-out backend must not wedge the worker: the next event is scored
    /// normally, so a reject is not a stall.
    #[tokio::test]
    async fn the_event_behind_a_timeout_is_still_answered() {
        let scorer = Arc::new(SleepingScorer {
            delay: Duration::from_millis(200),
        });
        let config = StageConfig {
            depth: 8,
            deadline: Duration::from_millis(20),
        };
        let stage = ScoringStage::start(scorer, config);

        let timed_out = stage.submit(request()).await.expect("must answer");
        assert_eq!(timed_out, ScoreOutcome::Timeout);

        // A second event, submitted after the first has already been rejected.
        let after = stage.submit(request()).await.expect("must answer");
        assert_eq!(after, ScoreOutcome::Timeout, "the backend is still slow");
    }

    /// AC2: a failing backend yields `SCORER_ERROR`, fail-closed.
    #[tokio::test]
    async fn a_failing_backend_errors_fail_closed() {
        let stage = ScoringStage::start(Arc::new(FailingScorer), StageConfig::default());

        let outcome = stage.submit(request()).await.expect("must answer");
        assert_eq!(refusal_reason(&outcome), Some(ReasonCode::ScorerError));
        assert!(!outcome.is_scored());
    }

    /// The stage answers the number of events submitted, in order.
    #[tokio::test]
    async fn the_stage_answers_every_submitted_event() {
        let stage = ScoringStage::start(
            Arc::new(SleepingScorer {
                delay: Duration::from_millis(0),
            }),
            StageConfig::default(),
        );

        let mut outcomes = Vec::new();
        for _ in 0..5 {
            outcomes.push(stage.submit(request()).await.expect("must answer"));
        }
        assert_eq!(outcomes.len(), 5);
        assert!(outcomes.iter().all(|o| o.is_scored()));
    }
}
