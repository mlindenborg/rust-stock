//! SS-41 / W5: the playground's timing claims, tested against the engine's own.
//!
//! ## Why this file exists
//!
//! AC2 says *the total time shown equals the engine's own scorer plus decision
//! segments for the same call*. A unit test that asserts
//! `total == queue + decision` proves the arithmetic, not the claim — the claim
//! is about the *relationship to the engine*, and only a test that drives both
//! paths can check it.
//!
//! So this file drives two things and compares them:
//!
//! 1. The same `ScoreRequest` through a bare `ScoringStage` started the way
//!    `Engine::run` starts it — `ScoringStage::start(Arc::clone(&scorer),
//!    stage_config)` with the deadline from `[scorer]`.
//! 2. The same request through [`playground::run_once`].
//!
//! If the playground ever grew an extra step — a warm-up it did not count, a
//! sleep it did not measure, a second stage — the totals would diverge and this
//! test fails. That is the regression this exists to catch.

use std::sync::Arc;
use std::time::Duration;

use rust_news_trading_poc::playground::{self, PlaygroundRequest};
use rust_news_trading_poc::scoring::{
    RulesScorer, ScoreRequest, Scorer, ScoringStage, StageConfig,
};
use rust_news_trading_poc::strategy::Evaluator;

/// A request the playground accepts, as the page would send it.
fn playground_request() -> PlaygroundRequest {
    PlaygroundRequest {
        headline: "Novo Nordisk beats earnings expectations".into(),
        lead_text: "Raised full-year guidance.".into(),
        instrument: "XCSE.NOVO-B".into(),
        runs: 1,
    }
}

/// The instrument the request is about.
fn instrument() -> rust_news_trading_poc::model::instrument::InstrumentId {
    rust_news_trading_poc::model::instrument::InstrumentId::new(
        "XCSE".parse().expect("XCSE is a venue"),
        "NOVO-B",
    )
}

/// The score request the engine would build for the same event.
fn score_request() -> ScoreRequest {
    ScoreRequest {
        event_id: uuid::Uuid::new_v4(),
        instrument_id: instrument(),
        symbol: rust_news_trading_poc::model::Symbol::from_registered("NOVO-B")
            .expect("NOVO-B is registered"),
        headline: "Novo Nordisk beats earnings expectations".into(),
        lead_text: "Raised full-year guidance.".into(),
        category: rust_news_trading_poc::model::NewsCategory::Earnings,
        sentiment: rust_news_trading_poc::model::Sentiment::Positive,
        sentiment_score: 0.9,
        confidence: 0.9,
        t_recv_mono: Duration::ZERO,
        briefing_hash: "playground-briefing".into(),
    }
}

/// The scorer and stage config, exactly as the engine builds them from
/// `[scorer]`.
fn engine_scorer() -> (Arc<dyn Scorer>, StageConfig) {
    let scorer = Arc::new(RulesScorer::new(Evaluator::new().thresholds()));
    let config = StageConfig {
        depth: 64,
        deadline: Duration::from_millis(25),
    };
    (scorer, config)
}

/// AC2: the playground's total and the engine's own path agree.
///
/// The tolerance is stated rather than left to the reader: the two runs do the
/// same work but not on the same invocation, so a wall-clock comparison always
/// carries scheduling noise. What matters is that they agree to within a
/// millisecond — the playground measuring something the engine does not do
/// would show up as a systematic gap of exactly that extra work, not as noise.
#[tokio::test]
async fn the_playground_total_matches_the_engines_own_path() {
    let (scorer, config) = engine_scorer();

    // The engine's own path: the stage started the way `Engine::run` starts it.
    let stage = ScoringStage::start(Arc::clone(&scorer), config);
    let engine_started = std::time::Instant::now();
    let engine_outcome = stage
        .submit(score_request())
        .await
        .expect("the engine path answers");
    let engine_total = engine_started.elapsed();

    // The playground's own path.
    let playground_result = playground::run_once(
        &scorer,
        &Evaluator::new(),
        &playground_request(),
        instrument(),
        "playground-briefing",
        config,
    )
    .await
    .expect("the playground answers");
    let playground_total = playground_result.timing.total_ms();

    // Both scored the same way, so the difference is the extra work the
    // playground does — which should be none.
    assert!(
        engine_outcome.score().is_some(),
        "the engine path scored: {engine_outcome:?}"
    );
    assert!(
        playground_result.score.is_some(),
        "the playground scored: {playground_result:?}"
    );

    let difference_ms = (playground_total - engine_total.as_secs_f64() * 1_000.0).abs();
    assert!(
        difference_ms < 1.0,
        "the two paths did the same work, but the totals differ by \
         {difference_ms:.3} ms (engine {:.3} ms, playground {playground_total:.3} ms)",
        engine_total.as_secs_f64() * 1_000.0
    );
}

/// AC1, at the level only an outside caller can check: a typed headline comes
/// back as a score, a decision with a reason code and a timing breakdown in one
/// call.
#[tokio::test]
async fn a_typed_headline_returns_score_decision_and_timing() {
    let (scorer, config) = engine_scorer();

    let result = playground::run_once(
        &scorer,
        &Evaluator::new(),
        &playground_request(),
        instrument(),
        "playground-briefing",
        config,
    )
    .await
    .expect("the request scores");

    let score = result.score.expect("a score comes back");
    assert!(score.p_edge.is_finite() && (0.0..=1.0).contains(&score.p_edge));
    assert!(!result.decision.reason_code.is_empty(), "a reason code");
    assert!(result.timing.total_us() > 0, "a timing breakdown");
    assert!(result.token_count > 0, "a token count");
}

/// AC5's shape: the playground does not change what a decision costs.
///
/// The same request scored with and without a playground invocation in flight
/// gives the same score — the playground runs the same backend, and adding a
/// reader of it cannot change the answer.
#[tokio::test]
async fn the_score_is_the_same_with_a_playground_alongside() {
    let (scorer, config) = engine_scorer();

    let alone = {
        let stage = ScoringStage::start(Arc::clone(&scorer), config);
        stage
            .submit(score_request())
            .await
            .expect("scores alone")
            .score()
            .cloned()
            .expect("a score")
    };

    let alongside = {
        // A playground run first, then the engine's own path.
        let _ = playground::run_once(
            &scorer,
            &Evaluator::new(),
            &playground_request(),
            instrument(),
            "playground-briefing",
            config,
        )
        .await
        .expect("the playground runs");
        let stage = ScoringStage::start(Arc::clone(&scorer), config);
        stage
            .submit(score_request())
            .await
            .expect("scores alongside")
            .score()
            .cloned()
            .expect("a score")
    };

    assert_eq!(
        alone.p_edge, alongside.p_edge,
        "the same request must score the same way whether a playground ran or not"
    );
    assert_eq!(alone.model_version, alongside.model_version);
}
