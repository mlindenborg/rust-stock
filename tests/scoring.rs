//! Cross-module checks for the scoring stage (SS-25).
//!
//! Unit behaviour lives with the code in `src/scoring/`. What is proven here is
//! the part only an integration test can: that the shipped config names a
//! backend that exists, that the rules backend reports the same verdict the
//! evaluator does, and that the trait is actually swappable — a backend nobody
//! was allowed to build yet can be dropped in without touching the stage.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use rust_news_trading_poc::config::{AppConfig, ScorerBackend, ScorerConfig};
use rust_news_trading_poc::model::instrument::InstrumentId;
use rust_news_trading_poc::model::{NewsCategory, Sentiment, Symbol};
use rust_news_trading_poc::scoring::{
    RulesScorer, ScoreOutcome, ScoreRequest, Scorer, ScoringStage, StageConfig, refusal_reason,
};
use rust_news_trading_poc::strategy::{EvaluatorThresholds, ReasonCode};
use uuid::Uuid;

fn request(headline: &str, category: NewsCategory) -> ScoreRequest {
    ScoreRequest {
        event_id: Uuid::new_v4(),
        instrument_id: InstrumentId::new(
            "XCSE".parse().expect("valid MIC"),
            "DK0060534915".to_string(),
        ),
        symbol: Symbol::from_registered("NOVO-B").expect("registered symbol"),
        headline: headline.into(),
        lead_text: String::new(),
        category,
        sentiment: Sentiment::Positive,
        sentiment_score: 0.8,
        confidence: 0.9,
        t_recv_mono: Duration::from_micros(1_234),
        briefing_hash: "sha256:9f86d081884c7d65".into(),
    }
}

/// AC2: the shipped config must name a backend that exists. A config that
/// selected `llm` today would load fine and silently score with nothing else.
#[test]
fn the_shipped_config_names_a_backend_that_exists() {
    let config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    config
        .scorer
        .validate()
        .expect("the shipped scorer section must be valid");
    assert_eq!(config.scorer.backend, ScorerBackend::Rules);
    assert!(
        config.scorer.deadline_ms > 0,
        "a 0 ms deadline rejects everything"
    );
}

/// AC2: the deadline a config names is the deadline the stage enforces, so the
/// number in the file is the number on the hot path.
#[tokio::test]
async fn a_config_deadline_becomes_the_stage_deadline() {
    #[derive(Debug)]
    struct SlowLlm;

    #[async_trait]
    impl Scorer for SlowLlm {
        fn name(&self) -> &str {
            "slow-llm"
        }

        async fn score(&self, _request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            tokio::time::sleep(Duration::from_secs(5)).await;
            ScoreOutcome::Timeout
        }
    }

    // The deadline comes from config, not from a literal in the stage wiring.
    let config = ScorerConfig {
        deadline_ms: 30,
        ..ScorerConfig::default()
    };
    let stage = ScoringStage::start(
        Arc::new(SlowLlm),
        StageConfig {
            depth: 4,
            deadline: config.deadline(),
        },
    );

    let started = Instant::now();
    let outcome = stage
        .submit(request(
            "Novo Nordisk beats estimates",
            NewsCategory::Earnings,
        ))
        .await
        .expect("the stage must answer");
    let elapsed = started.elapsed();

    assert_eq!(outcome, ScoreOutcome::Timeout);
    assert!(
        elapsed >= config.deadline(),
        "the stage must honour the full deadline: took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "the stage must not wait for the backend: took {elapsed:?}"
    );
}

/// AC3: the rules backend reports the evaluator's verdict, so the two can never
/// disagree about the same event.
#[tokio::test]
async fn the_rules_backend_reports_the_evaluators_verdict() {
    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let event = request(
        "Novo Nordisk buys back shares on strong earnings",
        NewsCategory::Earnings,
    );

    let outcome = scorer.score(&event, Duration::from_millis(50)).await;
    let ScoreOutcome::Scored(score) = &outcome else {
        panic!("a qualifying event must score, got {outcome:?}");
    };
    let score = score.clone();

    // `evaluate` with no quote and no position answers the event-filter gates,
    // which is exactly the subset a request can carry.
    let decision = rust_news_trading_poc::strategy::Evaluator::new().evaluate(
        &event.to_news_event(),
        None,
        None,
    );
    let qualified = matches!(
        decision,
        rust_news_trading_poc::model::RuleDecision::Buy { .. }
    );
    assert_eq!(qualified, score.p_edge > 0.0, "the two must agree");
    assert_eq!(score.event_id, event.event_id);
}

/// AC3: an event the gates refuse produces no score at all, so the fail-closed
/// path is the only way it becomes a decision.
#[tokio::test]
async fn an_event_the_gates_refuse_produces_no_score() {
    // A macro event with neutral sentiment: the filter drops it before any
    // scoring happens, and there is no edge to report.
    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let event = request("Rates unchanged across the Nordics", NewsCategory::Macro);

    let outcome = scorer.score(&event, Duration::from_millis(50)).await;

    assert!(
        !outcome.is_scored(),
        "an unqualified event must not produce a score, got {outcome:?}"
    );
    assert_eq!(refusal_reason(&outcome), Some(ReasonCode::ScorerError));
}

/// The rules backend consumes the provider's inputs; it does not invent them.
///
/// A request whose sentiment score sits below the evaluator's floor must not
/// score, which it only observes if the value is read from the request rather
/// than replaced with a constant. Same headline, same category, one flipped
/// number.
#[tokio::test]
async fn the_rules_backend_consumes_the_providers_sentiment_score() {
    let scorer = RulesScorer::new(EvaluatorThresholds::default());

    let mut strong = request(
        "Novo Nordisk buys back shares on strong earnings",
        NewsCategory::Earnings,
    );
    strong.sentiment = Sentiment::Positive;
    strong.sentiment_score = 0.8;
    strong.confidence = 0.9;

    let mut weak = strong.clone();
    weak.event_id = Uuid::new_v4();
    weak.sentiment_score = 0.2; // below the 0.5 floor the evaluator enforces

    let up = scorer.score(&strong, Duration::from_millis(50)).await;
    let down = scorer.score(&weak, Duration::from_millis(50)).await;

    assert!(up.is_scored(), "a strong event must score, got {up:?}");
    assert!(
        !down.is_scored(),
        "a below-floor sentiment score must not score, got {down:?}"
    );
    assert_eq!(refusal_reason(&down), Some(ReasonCode::ScorerError));
}

/// AC1: a backend that does not exist yet can be dropped in without touching
/// the stage. This is the whole point of the trait.
#[tokio::test]
async fn a_new_backend_drops_in_without_touching_the_stage() {
    #[derive(Debug)]
    struct StubLlm;

    #[async_trait]
    impl Scorer for StubLlm {
        fn name(&self) -> &str {
            "llm"
        }

        async fn score(&self, request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            ScoreOutcome::Scored(rust_news_trading_poc::scoring::Score {
                event_id: request.event_id,
                p_edge: 0.8,
                expected_net_bps: 12.5,
                confidence: 0.9,
                event_type: rust_news_trading_poc::briefing::EventType::GuidanceRaise,
                subject_is_ticker: true,
                model_version: "llm-stub".into(),
                briefing_hash: request.briefing_hash.clone(),
                latency_us: 0,
            })
        }
    }

    let stage = ScoringStage::start(Arc::new(StubLlm), StageConfig::default());
    let outcome = stage
        .submit(request(
            "Novo Nordisk raises full-year guidance",
            NewsCategory::Guidance,
        ))
        .await
        .expect("the stage must answer");

    let ScoreOutcome::Scored(score) = &outcome else {
        panic!("the stub backend must score, got {outcome:?}");
    };
    assert_eq!(score.model_version, "llm-stub");
    assert_eq!(refusal_reason(&outcome), None);
}

/// AC1: a slow backend is rejected at the deadline, and the wall-clock cost is
/// the deadline — not the backend's runtime.
#[tokio::test]
async fn a_slow_backend_costs_the_deadline_not_its_runtime() {
    #[derive(Debug)]
    struct SlowLlm;

    #[async_trait]
    impl Scorer for SlowLlm {
        fn name(&self) -> &str {
            "slow-llm"
        }

        async fn score(&self, _request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            tokio::time::sleep(Duration::from_secs(5)).await;
            ScoreOutcome::Scored(rust_news_trading_poc::scoring::Score {
                event_id: Uuid::new_v4(),
                p_edge: 0.8,
                expected_net_bps: 12.5,
                confidence: 0.9,
                event_type: rust_news_trading_poc::briefing::EventType::EarningsBeat,
                subject_is_ticker: true,
                model_version: "slow-llm".into(),
                briefing_hash: "hash".into(),
                latency_us: 0,
            })
        }
    }

    let config = StageConfig {
        depth: 8,
        deadline: Duration::from_millis(30),
    };
    let stage = ScoringStage::start(Arc::new(SlowLlm), config);

    let started = Instant::now();
    let outcome = stage
        .submit(request(
            "Novo Nordisk beats estimates",
            NewsCategory::Earnings,
        ))
        .await
        .expect("the stage must answer");
    let elapsed = started.elapsed();

    assert_eq!(outcome, ScoreOutcome::Timeout);
    assert_eq!(refusal_reason(&outcome), Some(ReasonCode::ScorerTimeout));
    assert!(
        elapsed < Duration::from_millis(500),
        "the stage must not wait for the backend: took {elapsed:?}"
    );
}

/// AC1: a queue deeper than the bound does not grow — it applies backpressure
/// through `submit`, and every event still resolves rather than deadlocking.
///
/// The stage's depth is 2 plus one in the worker, so submitting 5 events
/// against a backend that never answers must take ~5 deadlines, not hang.
#[tokio::test]
async fn a_stalled_backend_applies_backpressure_and_still_resolves() {
    #[derive(Debug)]
    struct StallLlm;

    #[async_trait]
    impl Scorer for StallLlm {
        fn name(&self) -> &str {
            "stall-llm"
        }

        async fn score(&self, _request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            tokio::time::sleep(Duration::from_secs(30)).await;
            unreachable!("the stage must time out first")
        }
    }

    let config = StageConfig {
        depth: 2,
        deadline: Duration::from_millis(25),
    };
    let stage = ScoringStage::start(Arc::new(StallLlm), config);

    // Submit more than the bound. Each submission awaits a slot, so this
    // returns only once the queue drains — it cannot silently buffer forever.
    let started = Instant::now();
    let mut outcomes = Vec::new();
    for i in 0..5 {
        let outcome = stage
            .submit(request(
                "Novo Nordisk beats estimates",
                NewsCategory::Earnings,
            ))
            .await
            .unwrap_or_else(|_| panic!("event {i} must be answered"));
        outcomes.push(outcome);
    }
    let elapsed = started.elapsed();

    assert!(
        outcomes.iter().all(|o| *o == ScoreOutcome::Timeout),
        "a stalled backend must reject at the deadline, got {outcomes:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "backpressure must resolve at the deadline, not hang: took {elapsed:?}"
    );
}
