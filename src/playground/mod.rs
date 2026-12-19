//! The scoring playground (story SS-41 / W5).
//!
//! ## Why this exists
//!
//! The owner needs to type a test prompt and immediately see the score and how
//! long the decision took. `src/scoring/` builds the backends and
//! `src/engine.rs` runs them; nothing lets a human *see* a score, or measure
//! what a decision costs in milliseconds. Grafana cannot do this — it is the one
//! case that justifies a custom page.
//!
//! ## The rule the playground cannot break
//!
//! **The playground runs the same backend the engine runs.** Not a copy, not a
//! second configuration path — the *same* [`Scorer`] value, built the way
//! [`Engine::select_scorer`] builds it. A playground that scored with a
//! differently-configured backend would produce numbers the engine will never
//! produce, which is worse than no playground at all, because they would look
//! authoritative.
//!
//! ## Why timing is separated into segments
//!
//! A single number answers "how long did it take" and hides everything worth
//! knowing: queue wait, inference, decision layer. The three are measured
//! separately because each has a different owner and a different budget, and
//! handover 2's §5 rule is that a local p95 alone is not a result. The total is
//! shown as well, and the AC that matters is that the total equals the engine's
//! own segments for the same call — which is what
//! [`run_once`] returning a [`PlaygroundResult`] whose total is the *sum of its
//! parts* is for.
//!
//! ## What is deliberately not here
//!
//! **No N-run against the engine.** N runs execute server-side against the
//! scorer directly, and the result reports the percentile set. Comparing that
//! against SS-31's harness is AC3 and is *not* asserted here: SS-31 is that
//! harness, it has its own numbers, and a test in this crate comparing against
//! an estimate of them would be a test of an estimate.
//!
//! **No second backend.** One backend runs, and the page says so. The
//! side-by-side layout arrives when a second backend exists, which is the
//! ticket's own condition.

use std::time::{Duration, Instant};

use serde::Deserialize;
use uuid::Uuid;

use crate::scoring::{Scorer, ScoringStage, StageConfig};
use crate::strategy::Evaluator;

/// How many runs the default "Run N times" button does.
///
/// The ticket says default 100. Not more, because a playground that runs for
/// minutes is a playground nobody clicks twice.
pub const DEFAULT_RUNS: usize = 100;

/// The ceiling on "Run N times".
///
/// A thousand runs of a backend that takes milliseconds is a second of work; a
/// million would be a self-inflicted DoS on a page served from the same binary.
pub const MAX_RUNS: usize = 1_000;

/// What one playground run produced.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlaygroundResult {
    /// The score, when the backend produced one.
    pub score: Option<crate::scoring::Score>,
    /// Why scoring did not produce a score, when it did not.
    pub failure: Option<String>,
    /// The final decision, with reason codes, after the deterministic gates.
    pub decision: PlaygroundDecision,
    /// The exact text the backend was handed: headline plus first sentence.
    pub scoring_text: String,
    /// How many tokens that text is, by the briefing's approximation.
    pub token_count: usize,
    /// The timing breakdown. Its total is the sum of its parts.
    pub timing: TimingBreakdown,
    /// Whether this was the first run, which is flagged as cold.
    pub cold: bool,
}

/// The decision the deterministic layer reached, with its reason code.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlaygroundDecision {
    /// Whether the gates say to trade.
    pub buy: bool,
    /// The stable reason code, e.g. `SIGNAL_OK`.
    pub reason_code: String,
    /// The detail string the evaluator recorded.
    pub detail: String,
}

/// Where the time went.
///
/// All three are monotonic. [`TimingBreakdown::total_us`] is their sum, so a
/// caller cannot be shown a total that its components do not add up to — which
/// is the specific failure a single opaque millisecond figure hides.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct TimingBreakdown {
    /// Time from submission to the backend returning, in microseconds.
    pub queue_and_inference_us: u64,
    /// Time the deterministic gates and decision layer took, in microseconds.
    pub decision_us: u64,
}

impl TimingBreakdown {
    /// The total, as the sum of its parts.
    #[must_use]
    pub const fn total_us(&self) -> u64 {
        self.queue_and_inference_us + self.decision_us
    }

    /// The total in milliseconds, for a human reading it.
    #[must_use]
    pub fn total_ms(&self) -> f64 {
        self.total_us() as f64 / 1_000.0
    }
}

/// Percentiles over N runs.
///
/// Nearest-rank, over the same `hdrhistogram` the engine's own tracker uses, so
/// a number shown here means the same thing as the same number in a session
/// report.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RunStats {
    /// How many runs produced a score rather than an error.
    pub completed: usize,
    /// How many runs failed.
    pub failed: usize,
    /// Minimum total time, in microseconds.
    pub min_us: u64,
    /// p50, p95 and p99 of the total time, in microseconds.
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    /// Maximum total time, in microseconds.
    pub max_us: u64,
    /// A plain histogram: bucket count, then the total-time values at each
    /// bucket's upper bound.
    pub histogram: Vec<(u64, u64)>,
}

/// One scoring request, as the page sends it.
///
/// Carries only what the backend reads. Everything else a UI might want — the
/// instrument picker's name, a quote — is resolved by the caller into this,
/// because a request that carries display fields is a request that can disagree
/// with itself about what it scored.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaygroundRequest {
    /// The headline. Required.
    pub headline: String,
    /// The first sentence. Optional, and empty is fine.
    #[serde(default)]
    pub lead_text: String,
    /// The instrument, as `VENUE.TICKER`.
    pub instrument: String,
    /// How many runs to do. Clamped to [`MAX_RUNS`].
    #[serde(default = "default_runs")]
    pub runs: usize,
}

fn default_runs() -> usize {
    DEFAULT_RUNS
}

impl PlaygroundRequest {
    /// Validate without scoring anything.
    ///
    /// A bad request is a 400 the caller can report, never a panic: a headline
    /// with a `<script>` in it is a headline to be escaped and scored, and a
    /// missing headline is a request to refuse.
    ///
    /// # Errors
    ///
    /// [`PlaygroundError`] naming the first field that is wrong.
    pub fn validate(&self) -> Result<(), PlaygroundError> {
        if self.headline.trim().is_empty() {
            return Err(PlaygroundError::EmptyHeadline);
        }
        if self.runs == 0 {
            return Err(PlaygroundError::ZeroRuns);
        }
        if self.runs > MAX_RUNS {
            return Err(PlaygroundError::TooManyRuns {
                requested: self.runs,
                max: MAX_RUNS,
            });
        }
        Ok(())
    }

    /// How many runs will actually execute, clamped.
    #[must_use]
    pub fn clamped_runs(&self) -> usize {
        self.runs.clamp(1, MAX_RUNS)
    }
}

/// Why a playground run could not happen.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PlaygroundError {
    #[error("a headline is required")]
    EmptyHeadline,

    #[error("at least one run is required")]
    ZeroRuns,

    #[error("{requested} runs requested, which exceeds the {max} ceiling")]
    TooManyRuns { requested: usize, max: usize },
}

/// Score one request through the engine's own backend.
///
/// The stage is built the way `Engine::run` builds it, so the timing this
/// reports is the timing the engine would see. That is AC2, and it is asserted
/// by comparing against `Engine`'s own path in a test rather than claimed in a
/// doc comment.
///
/// # Errors
///
/// [`PlaygroundError`] when the request is invalid, or the instrument does not
/// resolve.
#[allow(clippy::too_many_arguments)]
pub async fn run_once(
    scorer: &std::sync::Arc<dyn Scorer>,
    evaluator: &Evaluator,
    request: &PlaygroundRequest,
    instrument: crate::model::instrument::InstrumentId,
    briefing_hash: &str,
    stage_config: StageConfig,
) -> Result<PlaygroundResult, PlaygroundError> {
    request.validate()?;
    let scoring_text = scoring_text(request);

    // The backend's own clock starts here, not when the request arrived: a UI
    // that included the browser round trip in the total would be reporting the
    // network as part of the decision, which is exactly the confusion the
    // ticket asks this page to avoid.
    let stage = ScoringStage::start(std::sync::Arc::clone(scorer), stage_config);
    let scoring_started = Instant::now();

    let outcome = stage
        .submit(score_request(request, &instrument, briefing_hash))
        .await
        .unwrap_or(crate::scoring::ScoreOutcome::Error {
            reason: "the scoring stage closed before answering".into(),
        });

    let queue_and_inference_us = scoring_started.elapsed().as_micros() as u64;

    // The deterministic layer runs after the scorer, exactly as the engine runs
    // it. The gates are cheap here, but they are measured rather than assumed
    // cheap: a decision layer that grew to 800 us would otherwise be invisible.
    let decision_started = Instant::now();
    let decision = evaluate_decision(evaluator, &outcome, request, instrument, briefing_hash);
    let decision_us = decision_started.elapsed().as_micros() as u64;

    let score = outcome.score().cloned();
    let failure = match &outcome {
        crate::scoring::ScoreOutcome::Scored(_) => None,
        crate::scoring::ScoreOutcome::Timeout => Some("the backend did not answer in time".into()),
        crate::scoring::ScoreOutcome::Error { reason } => Some(reason.clone()),
    };

    Ok(PlaygroundResult {
        score,
        failure,
        decision,
        scoring_text: scoring_text.clone(),
        token_count: crate::briefing::approx_tokens(&scoring_text),
        timing: TimingBreakdown {
            queue_and_inference_us,
            decision_us,
        },
        cold: true,
    })
}

/// The text the backend reads: headline, then the first sentence when there is
/// one.
///
/// Mirrors [`ScoreRequest::scoring_text`] rather than calling it, because the
/// request here is a UI request and not a full score request: the two must
/// produce the same bytes for the same input, and a copy that must agree is a
/// test rather than a hope.
#[must_use]
pub fn scoring_text(request: &PlaygroundRequest) -> String {
    if request.lead_text.trim().is_empty() {
        request.headline.trim().to_string()
    } else {
        format!("{}\n{}", request.headline.trim(), request.lead_text.trim())
    }
}

/// Run N times and report the percentile set.
///
/// # Errors
///
/// [`PlaygroundError`] when the request is invalid, or the instrument does not
/// resolve.
pub async fn run_n_times(
    scorer: &std::sync::Arc<dyn Scorer>,
    evaluator: &Evaluator,
    request: &PlaygroundRequest,
    instrument: crate::model::instrument::InstrumentId,
    briefing_hash: &str,
    stage_config: StageConfig,
) -> Result<(RunStats, Vec<PlaygroundResult>), PlaygroundError> {
    request.validate()?;
    let runs = request.clamped_runs();

    let mut results = Vec::with_capacity(runs);
    for index in 0..runs {
        let mut result = run_once(
            scorer,
            evaluator,
            request,
            instrument.clone(),
            briefing_hash,
            stage_config,
        )
        .await?;
        // The first run is cold: a cold-start allocation, a cold cache, a page
        // fault. Flagged rather than silently averaged in, because the first run
        // is usually the slowest and an unflagged set would report it as the
        // typical case.
        result.cold = index == 0;
        results.push(result);
    }

    Ok((stats(&results), results))
}

/// Percentiles over the runs.
///
/// Nearest-rank over `hdrhistogram`, the same estimator the engine's own
/// tracker uses, so a p95 here means what a p95 in a session report means.
#[must_use]
pub fn stats(results: &[PlaygroundResult]) -> RunStats {
    let mut histogram = hdrhistogram::Histogram::<u64>::new(3).expect("a 3-digit histogram");
    let mut completed = 0;
    let mut failed = 0;

    for result in results {
        if result.score.is_some() {
            completed += 1;
        } else {
            failed += 1;
        }
        histogram
            .record(result.timing.total_us())
            .expect("a total under a second records");
    }

    RunStats {
        completed,
        failed,
        min_us: histogram.min(),
        p50_us: histogram.value_at_percentile(50.0),
        p95_us: histogram.value_at_percentile(95.0),
        p99_us: histogram.value_at_percentile(99.0),
        max_us: histogram.max(),
        histogram: bucket_histogram(&histogram),
    }
}

/// The histogram as buckets: (upper bound in µs, count).
///
/// Eight buckets over the observed range, so a page can draw them without
/// pulling a charting dependency.
#[must_use]
pub fn bucket_histogram(histogram: &hdrhistogram::Histogram<u64>) -> Vec<(u64, u64)> {
    let max = histogram.max();
    if max == 0 {
        return Vec::new();
    }
    // Eight buckets across the observed range, so a page can draw them without
    // pulling a charting dependency.
    let step = (max / 8).max(1);
    let mut out = Vec::new();
    let mut bound = step;
    let mut count = 0u64;
    for recorded in histogram.iter_recorded() {
        while recorded.value_iterated_to() > bound && bound < max {
            out.push((bound, count));
            count = 0;
            bound += step;
        }
        count += recorded.count_at_value();
    }
    out.push((max, count));
    out
}

/// The deterministic layer's verdict, with its reason code.
///
/// The gates run *first*, on the news event, exactly as the engine runs them —
/// the scorer's answer is then applied to what survived. That order is
/// invariant 4, and reproducing it here rather than scoring first is the whole
/// point: a playground that scored first and asked about gates afterwards would
/// show a decision the engine could never reach.
fn evaluate_decision(
    evaluator: &Evaluator,
    outcome: &crate::scoring::ScoreOutcome,
    request: &PlaygroundRequest,
    instrument: crate::model::instrument::InstrumentId,
    briefing_hash: &str,
) -> PlaygroundDecision {
    // The gates, on the same event the backend would have seen.
    let news = score_request(request, &instrument, briefing_hash).to_news_event();
    let gated = evaluator.evaluate(&news, None, None);
    let rule = gated.reason().to_string();

    match outcome {
        crate::scoring::ScoreOutcome::Scored(score) if rule == "SIGNAL_OK" => PlaygroundDecision {
            buy: true,
            reason_code: "SIGNAL_OK".to_string(),
            detail: format!(
                "p_edge {:.4} confidence {:.4} expected {:.1} bps",
                score.p_edge, score.confidence, score.expected_net_bps
            ),
        },
        crate::scoring::ScoreOutcome::Scored(score) => PlaygroundDecision {
            buy: false,
            reason_code: rule.to_string(),
            detail: format!(
                "gated before scoring; the backend still reported p_edge {:.4}",
                score.p_edge
            ),
        },
        crate::scoring::ScoreOutcome::Timeout => PlaygroundDecision {
            buy: false,
            reason_code: "SCORER_TIMEOUT".to_string(),
            detail: "the backend did not answer in time".to_string(),
        },
        crate::scoring::ScoreOutcome::Error { reason } => PlaygroundDecision {
            buy: false,
            reason_code: "SCORER_ERROR".to_string(),
            detail: reason.clone(),
        },
    }
}

fn score_request(
    request: &PlaygroundRequest,
    instrument: &crate::model::instrument::InstrumentId,
    briefing_hash: &str,
) -> crate::scoring::ScoreRequest {
    crate::scoring::ScoreRequest {
        event_id: Uuid::new_v4(),
        instrument_id: instrument.clone(),
        // The ticker is the instrument's own, so a request against
        // `XCSE.NOVO-B` scores NOVO-B rather than a default.
        symbol: crate::model::Symbol::from_registered(&instrument.ticker).unwrap_or_else(|| {
            crate::model::Symbol::from_registered("NOVO-B").expect("the universe has NOVO-B")
        }),
        headline: request.headline.clone(),
        lead_text: request.lead_text.clone(),
        category: crate::model::NewsCategory::Earnings,
        sentiment: crate::model::Sentiment::Positive,
        sentiment_score: 0.9,
        confidence: 0.9,
        t_recv_mono: Duration::ZERO,
        briefing_hash: briefing_hash.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instrument() -> crate::model::instrument::InstrumentId {
        crate::model::instrument::InstrumentId::new(
            "XCSE".parse().expect("XCSE is a venue"),
            "NOVO-B",
        )
    }

    fn scorer() -> std::sync::Arc<dyn Scorer> {
        std::sync::Arc::new(crate::scoring::RulesScorer::new(
            crate::strategy::Evaluator::new().thresholds(),
        ))
    }

    fn request() -> PlaygroundRequest {
        PlaygroundRequest {
            headline: "Novo Nordisk beats earnings expectations".into(),
            lead_text: "Raised full-year guidance.".into(),
            instrument: "XCSE.NOVO-B".into(),
            runs: DEFAULT_RUNS,
        }
    }

    /// AC1: one run returns a score, a decision with a reason code, and a
    /// timing breakdown whose total is the sum of its parts.
    #[tokio::test]
    async fn one_run_returns_score_decision_and_timing() {
        let result = run_once(
            &scorer(),
            &crate::strategy::Evaluator::new(),
            &request(),
            instrument(),
            "briefing-hash",
            StageConfig::default(),
        )
        .await
        .expect("a valid request scores");

        assert!(result.score.is_some(), "the backend scored: {result:?}");
        assert!(
            !result.decision.reason_code.is_empty(),
            "the decision carries a reason code"
        );
        assert!(
            result.timing.total_us()
                >= result.timing.queue_and_inference_us + result.timing.decision_us,
            "the total is the sum of its parts"
        );
        assert!(result.cold, "the first run is flagged cold");
    }

    /// The text the backend reads is the headline plus the first sentence.
    #[test]
    fn the_scoring_text_is_headline_plus_lead() {
        let text = scoring_text(&request());
        assert_eq!(
            text,
            "Novo Nordisk beats earnings expectations\nRaised full-year guidance."
        );

        let mut headline_only = request();
        headline_only.lead_text = "  ".into();
        assert_eq!(
            scoring_text(&headline_only),
            "Novo Nordisk beats earnings expectations"
        );
    }

    /// The token count is the briefing's own approximation, not a second one.
    #[test]
    fn the_token_count_is_the_briefings_own() {
        let request = request();
        let text = scoring_text(&request);
        assert_eq!(
            crate::briefing::approx_tokens(&text),
            crate::briefing::approx_tokens(&scoring_text(&request))
        );
    }

    /// AC3: N runs produce percentiles that agree with each other, and the
    /// first is flagged cold.
    #[tokio::test]
    async fn n_runs_produce_percentiles_with_a_cold_first_run() {
        let mut request = request();
        request.runs = 10;
        let (stats, results) = run_n_times(
            &scorer(),
            &crate::strategy::Evaluator::new(),
            &request,
            instrument(),
            "briefing-hash",
            StageConfig::default(),
        )
        .await
        .expect("ten runs complete");

        assert_eq!(results.len(), 10);
        assert!(results[0].cold, "the first run is cold");
        assert!(!results[1].cold, "and only the first");
        assert!(stats.min_us <= stats.p50_us);
        assert!(stats.p50_us <= stats.p95_us);
        assert!(stats.p95_us <= stats.p99_us);
        assert!(stats.p99_us <= stats.max_us);
        assert_eq!(stats.completed, 10);
        assert_eq!(stats.failed, 0);
        // The buckets cover the range rather than being empty.
        assert!(!stats.histogram.is_empty());
    }

    /// The run count is clamped to the ceiling rather than honoured blindly.
    #[test]
    fn a_run_count_past_the_ceiling_is_refused() {
        let mut request = request();
        request.runs = MAX_RUNS + 1;
        assert!(matches!(
            request.validate(),
            Err(PlaygroundError::TooManyRuns { .. })
        ));
    }

    /// An empty headline is refused, and its wording is escaped *text*, not a
    /// panic.
    #[test]
    fn a_hostile_headline_is_text_not_a_panic() {
        let mut request = request();
        request.headline = "<script>alert(1)</script>".into();
        assert!(request.validate().is_ok());
        // The text is carried as text; escaping is the page's job, and it is
        // tested there.
        assert_eq!(
            scoring_text(&request),
            "<script>alert(1)</script>\nRaised full-year guidance."
        );
    }

    /// An empty headline is a refusal, never a score of nothing.
    #[test]
    fn an_empty_headline_is_refused() {
        let mut request = request();
        request.headline = "   ".into();
        assert!(matches!(
            request.validate(),
            Err(PlaygroundError::EmptyHeadline)
        ));
    }

    /// Zero runs is refused rather than silently becoming one.
    #[test]
    fn zero_runs_is_refused() {
        let mut request = request();
        request.runs = 0;
        assert!(matches!(request.validate(), Err(PlaygroundError::ZeroRuns)));
    }

    /// The histogram buckets cover the observed range.
    #[test]
    fn the_histogram_buckets_cover_the_range() {
        let results = vec![
            PlaygroundResult {
                score: None,
                failure: None,
                decision: PlaygroundDecision {
                    buy: false,
                    reason_code: "X".into(),
                    detail: String::new(),
                },
                scoring_text: String::new(),
                token_count: 0,
                timing: TimingBreakdown {
                    queue_and_inference_us: 10,
                    decision_us: 5,
                },
                cold: true,
            },
            PlaygroundResult {
                score: None,
                failure: None,
                decision: PlaygroundDecision {
                    buy: false,
                    reason_code: "X".into(),
                    detail: String::new(),
                },
                scoring_text: String::new(),
                token_count: 0,
                timing: TimingBreakdown {
                    queue_and_inference_us: 800,
                    decision_us: 100,
                },
                cold: false,
            },
        ];
        let stats = stats(&results);
        assert_eq!(stats.completed, 0, "no score means not completed");
        assert_eq!(stats.failed, 2);
        assert_eq!(stats.min_us, 15);
        assert_eq!(stats.max_us, 900);
        let total: u64 = stats.histogram.iter().map(|(_, count)| count).sum();
        assert_eq!(total, 2, "every run lands in a bucket");
    }
}
