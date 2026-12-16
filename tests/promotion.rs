//! Shadow mode, the promotion gate and one-switch rollback (addendum 2
//! section 2.10, story SS-35 / ticket L11).
//!
//! Two properties are proven here that a unit test cannot show on its own.
//!
//! First, that the candidate's answer never reaches the execution path: the
//! shadow harness returns the active backend's outcome and nothing else, and a
//! candidate that would have traded on an event the live engine refused leaves
//! no order behind.
//!
//! Second, that rollback is genuinely one switch and genuinely ungated. The
//! test flips it, asserts the live backend is rules, and asserts that doing it
//! twice does not invent a history entry.

use std::time::Duration;

use async_trait::async_trait;
use rust_news_trading_poc::bias::report::BiasMeasurement;
use rust_news_trading_poc::bias::{BiasReport, BiasTestName};
use rust_news_trading_poc::model::instrument::InstrumentId;
use rust_news_trading_poc::model::{NewsCategory, Sentiment, Symbol};
use rust_news_trading_poc::promotion::{
    BackendSelection, LiveBackend, PromotionGate, PromotionThresholds, PromotionVerdict, ShadowLog,
    ShadowMode, ShadowRecord,
};
use rust_news_trading_poc::scoring::{RulesScorer, Score, ScoreOutcome, ScoreRequest, Scorer};
use rust_news_trading_poc::strategy::EvaluatorThresholds;
use uuid::Uuid;

/// A candidate that takes every event, so it always disagrees with a live
/// engine that is allowed to refuse.
#[derive(Debug)]
struct EagerCandidate;

#[async_trait]
impl Scorer for EagerCandidate {
    fn name(&self) -> &str {
        "candidate-eager"
    }

    async fn score(&self, request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
        ScoreOutcome::Scored(Score {
            event_id: request.event_id,
            p_edge: 0.9,
            expected_net_bps: 12.0,
            confidence: 0.8,
            event_type: rust_news_trading_poc::briefing::EventType::Other,
            subject_is_ticker: true,
            model_version: "candidate-eager".to_string(),
            briefing_hash: request.briefing_hash.clone(),
            latency_us: 0,
        })
    }
}

fn request(index: usize, headline: &str) -> ScoreRequest {
    ScoreRequest {
        event_id: Uuid::from_u128(u128::from(index as u64) << 8 | 0x5),
        instrument_id: InstrumentId::new(
            "XCSE".parse().expect("valid MIC"),
            "DK0060534915".to_string(),
        ),
        symbol: Symbol::from_registered("NOVO-B").expect("registered symbol"),
        headline: headline.to_string(),
        lead_text: String::new(),
        category: NewsCategory::Earnings,
        sentiment: Sentiment::Positive,
        sentiment_score: 0.8,
        confidence: 0.9,
        t_recv_mono: Duration::from_micros(1_234),
        briefing_hash: format!("sha256:{index}"),
    }
}

/// One shadow record, with both backends' answers and an outcome.
fn record(
    event_id: Uuid,
    candidate: Option<f64>,
    active: Option<f64>,
    realized: Option<i64>,
) -> ShadowRecord {
    ShadowRecord {
        event_id,
        briefing_hash: "sha256:test".to_string(),
        candidate_version: "candidate".to_string(),
        active_version: "rules".to_string(),
        candidate_p_edge: candidate,
        active_p_edge: active,
        t_recv_mono: Duration::from_micros(1),
        realized_net_bps: realized,
    }
}

fn log_with(rows: usize, per_row: i64) -> ShadowLog {
    let mut log = ShadowLog::new();
    for index in 0..rows {
        let outcome = if index % 4 == 0 { None } else { Some(per_row) };
        log.push(record(
            Uuid::from_u128(u128::from(index as u64)),
            Some(0.9),
            Some(1.0),
            outcome,
        ));
    }
    log
}

/// Every section 2.9 test clean, so the bias gate is not what holds a verdict.
fn clean_bias_report() -> BiasReport {
    let mut report = BiasReport::new("candidate-v1");
    for test in BiasTestName::ALL {
        report.push(BiasMeasurement::new(test, 0.0, 100, true));
    }
    report
}
/// AC1: a shadow run produces a comparison against the live engine, over a
/// pre-declared minimum number of events.
#[test]
fn a_shadow_run_reports_against_the_live_engine() {
    let log = log_with(40, 20);

    let comparison = rust_news_trading_poc::promotion::shadow::compare(&log, 20)
        .expect("40 rows with 30 realized clears a 20-event minimum");

    assert_eq!(comparison.events, 40);
    assert_eq!(comparison.realized, 30);
    // Every row has both backends taking it, so they agree on all 30.
    assert!((comparison.agreement - 1.0).abs() < 1e-9);
    // Both took every realized event and every outcome is +20 bps.
    assert_eq!(comparison.candidate_net_bps, 600);
    assert_eq!(comparison.active_net_bps, 600);
    assert_eq!(comparison.edge_vs_active_bps(), 0);
}

/// A shadow run that has not yet realized enough events has produced no
/// evidence, and says so by returning None rather than a mean over a handful.
#[test]
fn a_shadow_run_below_the_minimum_reports_nothing() {
    let log = log_with(10, 20);
    assert!(
        rust_news_trading_poc::promotion::shadow::compare(&log, 20).is_none(),
        "10 events must not be compared against a 20-event minimum"
    );
}

/// The candidate scores every event and the active answer is the only one that
/// leaves the harness. A candidate that would have traded on an event the live
/// engine refused leaves no order behind.
#[tokio::test]
async fn the_candidate_scores_every_event_and_only_the_active_answer_escapes() {
    let neutral = request(0, "Novo Nordisk guidance unchanged");
    let mut neutral = neutral;
    neutral.sentiment = Sentiment::Neutral;
    neutral.sentiment_score = 0.0;

    let shadow = ShadowMode::new(
        EagerCandidate,
        RulesScorer::new(EvaluatorThresholds::default()),
        Duration::from_millis(50),
    );

    // The live engine refuses a neutral event.
    let active = shadow.observe(&neutral).await;
    assert!(
        active.score().is_none(),
        "the rules backend must refuse a neutral event"
    );

    let records = shadow.records();
    assert_eq!(records.len(), 1);
    assert!(
        records[0].candidate_would_trade(),
        "the candidate must have scored it anyway"
    );
    assert!(
        !records[0].active_traded(),
        "and the record must say the live engine did not"
    );
    assert!(
        !records[0].agreed(),
        "a candidate-only take is a real difference, not an agreement"
    );
}
use rust_news_trading_poc::promotion::shadow::compare;
use rust_news_trading_poc::walkforward::ComparisonReport;
use rust_news_trading_poc::walkforward::report::{BaselineSummary, ReportWinner};

/// A replay report whose winner is the candidate, by a margin that clears CI.
fn winning_replay() -> ComparisonReport {
    ComparisonReport {
        summaries: vec![BaselineSummary {
            baseline: "candidate-v1".to_string(),
            windows: 4,
            taken: 4,
            mean_net_bps: 30.0,
            ci95: Some((20.0, 40.0)),
            total_net_bps: 120,
        }],
        winner: Some(ReportWinner {
            baseline: "candidate-v1".to_string(),
            margin_bps: 12.0,
            margin_clears_ci: true,
        }),
        verdict: "candidate-v1 wins".to_string(),
    }
}

/// A replay report where a baseline won, which section 2.10 says is a valid
/// result to report rather than a failure to massage into a pass.
fn baseline_won_replay() -> ComparisonReport {
    ComparisonReport {
        summaries: Vec::new(),
        winner: Some(ReportWinner {
            baseline: "gradient_boosted".to_string(),
            margin_bps: 8.0,
            margin_clears_ci: true,
        }),
        verdict: "gradient_boosted wins".to_string(),
    }
}

fn thresholds() -> PromotionThresholds {
    // 20 rather than the 200 default: a test log is 40 rows, and the default is
    // a production bound rather than a test fixture.
    PromotionThresholds {
        min_shadow_events: 20,
        ..PromotionThresholds::default()
    }
}

/// A candidate that clears replay, bias and shadow is promoted, and the verdict
/// carries the evidence it rested on.
#[test]
fn a_candidate_that_clears_every_gate_is_promoted_with_its_evidence() {
    let gate = PromotionGate::new(thresholds());
    let log = log_with(40, 20);

    let verdict = gate.evaluate(
        "candidate-v1",
        Some(&winning_replay()),
        Some(&clean_bias_report()),
        &log,
        true,
        Some(40_000),
    );

    let PromotionVerdict::Promoted { version, shadow } = &verdict else {
        panic!("expected a promotion, got {verdict:?}");
    };
    assert_eq!(version, "candidate-v1");
    assert_eq!(shadow.realized, 30);
    assert_eq!(
        *shadow,
        compare(&log, thresholds().min_shadow_events).unwrap()
    );
    assert!(verdict.is_promoted());
}
/// A gate that could not run has not been passed. A missing bias report leaves
/// the candidate held with the reason stated, rather than silently waved
/// through.
#[test]
fn a_missing_bias_report_holds_the_candidate_and_says_why() {
    let gate = PromotionGate::new(thresholds());
    let log = log_with(40, 20);

    let verdict = gate.evaluate(
        "candidate-v1",
        Some(&winning_replay()),
        None,
        &log,
        true,
        Some(40_000),
    );

    let PromotionVerdict::Held { reasons, .. } = &verdict else {
        panic!("expected a hold, got {verdict:?}");
    };
    assert_eq!(reasons.len(), 1, "only the bias gate failed: {reasons:?}");
    assert!(
        reasons[0].starts_with("not evaluated"),
        "got {}",
        reasons[0]
    );
    assert!(reasons[0].contains("bias report"), "got {}", reasons[0]);
}

/// A latency measurement nobody took is reported as not evaluated, never as a
/// pass.
#[test]
fn a_missing_latency_measurement_is_not_a_pass() {
    let gate = PromotionGate::new(thresholds());
    let log = log_with(40, 20);

    let verdict = gate.evaluate(
        "candidate-v1",
        Some(&winning_replay()),
        Some(&clean_bias_report()),
        &log,
        true,
        None,
    );

    let PromotionVerdict::Held { reasons, .. } = &verdict else {
        panic!("expected a hold, got {verdict:?}");
    };
    assert!(
        reasons.iter().any(|r| r.contains("latency measurement")),
        "got {reasons:?}"
    );
}

/// Section 2.10 point 5: no profitable subset is a valid outcome and is
/// reported plainly, not as a hold.
#[test]
fn a_candidate_that_does_not_beat_the_baselines_is_reported_plainly() {
    let gate = PromotionGate::new(thresholds());
    let log = log_with(40, 20);

    let verdict = gate.evaluate(
        "candidate-v1",
        Some(&baseline_won_replay()),
        Some(&clean_bias_report()),
        &log,
        false,
        Some(40_000),
    );

    let PromotionVerdict::NoProfitableSubset { winner, .. } = &verdict else {
        panic!("expected no-profitable-subset, got {verdict:?}");
    };
    assert_eq!(winner.as_deref(), Some("gradient_boosted"));
    assert!(!verdict.is_promoted());
}
/// A shadow run that disagrees with the live engine too often is held, with the
/// share reported.
#[test]
fn a_shadow_run_that_disagrees_too_often_is_held() {
    let gate = PromotionGate::new(PromotionThresholds {
        min_shadow_agreement: 0.90,
        ..thresholds()
    });

    // Half the rows take it and half do not, so agreement is 0.5.
    let mut log = ShadowLog::new();
    for index in 0..40_usize {
        let takes = index % 2 == 0;
        log.push(record(
            Uuid::from_u128(u128::from(index as u64)),
            Some(0.9),
            takes.then_some(1.0),
            Some(10),
        ));
    }

    let verdict = gate.evaluate(
        "candidate-v1",
        Some(&winning_replay()),
        Some(&clean_bias_report()),
        &log,
        true,
        Some(40_000),
    );

    let PromotionVerdict::Held { reasons, .. } = &verdict else {
        panic!("expected a hold, got {verdict:?}");
    };
    assert!(
        reasons.iter().any(|r| r.starts_with("shadow: agreement")),
        "got {reasons:?}"
    );
}

/// AC2: rollback is one config switch, and the switch is covered here.
#[test]
fn rollback_is_one_switch_and_is_recorded() {
    let mut selection = BackendSelection::resolve("llm", Some("candidate-v1"));
    assert_eq!(
        selection.live(),
        &LiveBackend::Promoted {
            version: "candidate-v1".to_string()
        }
    );
    assert!(selection.fallback_reason().is_none());

    // The one switch.
    let entry = selection
        .rollback("operator requested")
        .expect("a rollback");

    assert_eq!(entry.from, "candidate-v1");
    assert_eq!(entry.to, "rules");
    assert!(!entry.automatic);
    assert_eq!(selection.live(), &LiveBackend::Rules);
    assert_eq!(selection.history().len(), 1);

    // Rolling back twice is not an event worth logging: a log full of no-op
    // rollbacks hides the real one.
    assert!(selection.rollback("again").is_none());
    assert_eq!(selection.history().len(), 1);
}
/// A config naming a learned backend that was never promoted falls back to
/// rules and says so at startup, rather than silently honouring a promotion
/// nobody performed.
#[test]
fn a_config_naming_an_unpromoted_backend_falls_back_and_says_so() {
    let selection = BackendSelection::resolve("llm", None);

    assert_eq!(selection.live(), &LiveBackend::Rules);
    let reason = selection
        .fallback_reason()
        .expect("the fallback must be reported");
    assert!(reason.contains("no promotion record"), "got {reason}");
    assert!(
        reason.contains("llm"),
        "the reason must name what was asked for: {reason}"
    );
}

/// The breaker's rollback uses the same switch and is marked automatic, so an
/// incident review can tell an operator action from a machine one.
#[test]
fn the_breaker_rolls_back_through_the_same_switch() {
    let mut selection = BackendSelection::resolve("llm", Some("candidate-v1"));

    let entry = selection
        .rollback_on_degradation("scorer p99 240 ms over the 150 ms cap")
        .expect("a breaker rollback");

    assert!(entry.automatic);
    assert_eq!(entry.from, "candidate-v1");
    assert_eq!(selection.live(), &LiveBackend::Rules);
}

/// Rolling back is never gated: it needs no promotion record, no threshold and
/// no approval, which is the whole point of it being a switch.
#[test]
fn rollback_needs_no_gate() {
    let mut selection = BackendSelection::resolve("rules", None);
    assert!(selection.rollback("nothing to roll back from").is_none());

    let mut promoted = BackendSelection::resolve("llm", Some("candidate-v1"));
    assert!(promoted.rollback("no gate consulted").is_some());
}
