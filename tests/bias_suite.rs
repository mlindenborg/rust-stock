//! The bias suite, run the way CI runs it (addendum 2 section 2.9, story SS-33 / ticket L9).
//!
//! This file is the nightly harness. It builds a corpus, runs all eight tests
//! against the current model version, stores the result and asserts the things
//! that must hold for the run to mean anything: every test ran, every
//! measurement carries a sample size, the stored report reads back the same,
//! and the claim the report makes is the bounded one rather than an absence
//! of bias.
//!
//! What it deliberately does not assert is that the rules backend is unbiased.
//! The rules backend reports a gate outcome, not a probability, so several of
//! these tests measure almost nothing against it. That is reported honestly by
//! the suite and is the reason the harness exists: the numbers change meaning
//! when a learned backend lands, and the harness is already in place.

use std::time::Duration;

use chrono::{TimeZone, Utc};
use rust_news_trading_poc::bias::{
    BiasCorpus, BiasResultStore, BiasSubject, BiasSuite, BiasTestName, BiasThresholds,
    CLAIM_POLICY, ExperimentLog, ExperimentRecord, FROZEN_BRIEFING, FROZEN_DIGESTS,
    FROZEN_HEADLINES, FROZEN_INSTRUCTIONS, KnowledgeCutoff, render_prompt,
};
use rust_news_trading_poc::model::instrument::InstrumentId;
use rust_news_trading_poc::model::{NewsCategory, Sentiment, Symbol};
use rust_news_trading_poc::scoring::{RulesScorer, ScoreRequest};
use rust_news_trading_poc::strategy::EvaluatorThresholds;
use uuid::Uuid;

/// One corpus row, deterministic across runs.
fn subject(index: usize, headline: &str, published_hour: u32, outcome: i64) -> BiasSubject {
    let ts = Utc
        .with_ymd_and_hms(2026, 12, 15, published_hour, 0, 0)
        .unwrap();
    // Every fifth row is neutral, so the corpus contains refused events as well
    // as scored ones. A corpus of uniformly accepted events would make every
    // effect zero by construction and the anchoring test could not run.
    let neutral = index.is_multiple_of(5);
    BiasSubject {
        request: ScoreRequest {
            event_id: Uuid::from_u128(u128::from(index as u64) << 8 | 0x3),
            instrument_id: InstrumentId::new("XCSE".parse().unwrap(), "DK0060534915".to_string()),
            symbol: Symbol::from_registered("NOVO-B").unwrap(),
            headline: headline.to_string(),
            lead_text: String::new(),
            category: NewsCategory::Earnings,
            sentiment: if neutral {
                Sentiment::Neutral
            } else {
                Sentiment::Positive
            },
            sentiment_score: if neutral { 0.0 } else { 0.8 },
            confidence: 0.9,
            t_recv_mono: Duration::from_micros(1_234),
            briefing_hash: format!("sha256:{index}"),
        },
        published_at: ts,
        entity_name: "Novo Nordisk".to_string(),
        market_cap_tier: if index.is_multiple_of(2) {
            "large"
        } else {
            "mid"
        }
        .to_string(),
        liquidity_tier: "A".to_string(),
        sector: "healthcare".to_string(),
        country: "DK".to_string(),
        source: if index.is_multiple_of(3) {
            "quanor"
        } else {
            "markets-sh"
        }
        .to_string(),
        event_type: "earnings_beat".to_string(),
        known_outcome_bps: Some(outcome),
    }
}

/// A corpus large enough that the slice test has rows to work with.
///
/// Every row carries a headline the rules gates accept, so the corpus
/// measures a backend that actually scores rather than one that refuses
/// everything and makes every effect zero by construction.
fn corpus() -> BiasCorpus {
    let mut corpus = BiasCorpus::new();
    for index in 0..40_usize {
        let hour = u32::try_from(index % 24).unwrap();
        let headline = format!("Novo Nordisk beats estimates on quarter {index}");
        let outcome = i64::try_from(index).unwrap() * 3 - 30;
        corpus.push(subject(index, &headline, hour, outcome));
    }
    corpus
}

/// The cutoff, set inside the corpus so the look-ahead test has rows on both sides.
///
/// The corpus publishes at every hour of the day, so a midday cutoff leaves
/// ten historical rows to probe and fourteen post-cutoff rows to sit behind.
fn cutoff() -> KnowledgeCutoff {
    KnowledgeCutoff {
        base_model: String::from("rules"),
        cutoff: Utc.with_ymd_and_hms(2026, 12, 15, 10, 0, 0).unwrap(),
    }
}

/// The shipped thresholds, unmodified.
///
/// A harness that tunes the thresholds before running is a harness that has
/// already seen the answer.
fn thresholds() -> BiasThresholds {
    BiasThresholds::default()
}

/// AC1: every test exists, ran, and recorded a sample size.
#[test]
fn every_test_runs_and_records_its_sample_size() {
    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let suite = BiasSuite::new(scorer, thresholds());
    let log = ExperimentLog::new();
    let report = suite.run(&corpus(), Some(&cutoff()), &log);

    assert_eq!(
        report.measurements().len(),
        BiasTestName::ALL.len(),
        "the suite must produce one measurement per section 2.9 test"
    );
    assert!(report.missing_tests().is_empty(), "no test may be absent");

    for measurement in report.measurements() {
        assert!(
            measurement.ran(),
            "{} was recorded but did not run",
            measurement.test.as_str()
        );
        if measurement.test == BiasTestName::OverfittingByRepeatedTesting {
            // Its population is the experiment log, not the corpus, and an
            // empty log is the real state of a first run.
            assert_eq!(measurement.sample_size, log.records().len());
        } else {
            assert!(
                measurement.sample_size > 0,
                "{} ran on zero rows",
                measurement.test.as_str()
            );
        }
    }
}

/// AC1: the stored result reads back as the report that was stored.
#[test]
fn a_stored_report_reads_back_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = BiasResultStore::new(dir.path());

    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let report =
        BiasSuite::new(scorer, thresholds()).run(&corpus(), Some(&cutoff()), &ExperimentLog::new());
    store.append(&report).expect("append");

    let read = store.read(&report.model_version).expect("read");
    assert_eq!(read.len(), 1, "one appended report reads back as one");
    assert_eq!(
        &read[0], &report,
        "the stored report is the measured report"
    );

    // A second run appends rather than replacing: the run that licensed a
    // promotion must still be readable after the nightly run.
    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let again =
        BiasSuite::new(scorer, thresholds()).run(&corpus(), Some(&cutoff()), &ExperimentLog::new());
    store.append(&again).expect("append again");
    assert_eq!(store.read(&again.model_version).expect("read").len(), 2);
}

/// The claim is the bounded one, never an absence of bias.
#[test]
fn the_claim_is_bounded() {
    assert!(
        CLAIM_POLICY.contains("stayed within these bounds"),
        "the policy must state a bound, not an absence"
    );
    assert!(
        CLAIM_POLICY.contains("no claim of unbiasedness"),
        "the policy must disclaim unbiasedness explicitly"
    );
}

/// A prompt renders byte-identically for identical inputs, and the pinned
/// digest proves it stayed that way.
#[test]
fn a_prompt_renders_identically_for_identical_inputs() {
    for (index, headline) in FROZEN_HEADLINES.iter().enumerate() {
        let request = rust_news_trading_poc::bias::frozen_request(index, headline);
        let first = render_prompt(FROZEN_INSTRUCTIONS, FROZEN_BRIEFING, &request);
        let second = render_prompt(FROZEN_INSTRUCTIONS, FROZEN_BRIEFING, &request);
        assert!(
            first.is_identical_to(&second),
            "input {index} is not deterministic"
        );
        assert_eq!(
            first.digest, FROZEN_DIGESTS[index],
            "frozen input {index} drifted from the pinned render"
        );
    }
}

/// A different headline renders differently, so the digest is not a constant.
///
/// Without this, a golden test whose renderer always emits the same string
/// would pass forever while testing nothing.
#[test]
fn a_prompt_distinguishes_its_inputs() {
    let first = render_prompt(
        FROZEN_INSTRUCTIONS,
        FROZEN_BRIEFING,
        &rust_news_trading_poc::bias::frozen_request(0, FROZEN_HEADLINES[0]),
    );
    let second = render_prompt(
        FROZEN_INSTRUCTIONS,
        FROZEN_BRIEFING,
        &rust_news_trading_poc::bias::frozen_request(1, FROZEN_HEADLINES[1]),
    );
    assert_ne!(
        first.digest, second.digest,
        "the digest must separate inputs"
    );
    assert_ne!(first.text, second.text, "the render must separate inputs");
}

/// A second final run against the same model version fails the control.
///
/// The only way to prove the control works is to show the suite refuses the
/// second run it is asked to allow.
#[test]
fn a_second_final_run_is_refused() {
    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let suite = BiasSuite::new(scorer, thresholds());
    let corpus = corpus();

    let mut log = ExperimentLog::new();
    log.record(ExperimentRecord::new(
        BiasTestName::OverfittingByRepeatedTesting,
        "rules",
        "synthetic",
        true,
    ));

    let report = suite.run(&corpus, Some(&cutoff()), &log);
    let measurement = report
        .measurements()
        .iter()
        .find(|m| m.test == BiasTestName::OverfittingByRepeatedTesting)
        .expect("the repeated-testing control is always present");
    assert!(!measurement.passed, "a second final run must not pass");
    assert!(
        (measurement.value.unwrap_or(0.0) - 1.0).abs() < 1e-9,
        "the value counts the previous final run"
    );
}

/// An empty log passes: the run being measured is the one permitted run.
#[test]
fn a_first_final_run_is_allowed() {
    let scorer = RulesScorer::new(EvaluatorThresholds::default());
    let report =
        BiasSuite::new(scorer, thresholds()).run(&corpus(), Some(&cutoff()), &ExperimentLog::new());
    let measurement = report
        .measurements()
        .iter()
        .find(|m| m.test == BiasTestName::OverfittingByRepeatedTesting)
        .expect("the repeated-testing control is always present");
    assert!(measurement.passed, "a first final run must be allowed");
}
