//! Golden-file and rejection tests for the SS-26 data contracts.
//!
//! These live in `tests/` rather than beside the types because they are about
//! the *committed artifact*, not about the library: if a formatting change or a
//! serde derive silently rewrites the briefing JSON, the build must fail even
//! though every unit test still passes.

use std::path::Path;

use rust_news_trading_poc::briefing::{
    BriefingError, CompanyBriefing, MAX_BRIEFING_TOKENS, SCHEMA_VERSION,
};
use rust_news_trading_poc::scoring::{Score, ScoreError, ScoreOutcome, ScoreRequest};

const GOLDEN: &str = "data/fixtures/briefings/golden-company-briefing-v1.json";

/// Reads the golden fixture with line endings normalized to `\n`.
///
/// A committed JSON artifact must be byte-identical to the canonical rendering,
/// but `core.autocrlf` on a Windows checkout rewrites LF to CRLF on the way in.
/// Normalizing here keeps the assertion strict about *content* without making it
/// fail on a developer's git config.
fn read_golden() -> String {
    let raw = std::fs::read_to_string(Path::new(GOLDEN)).expect("golden fixture must exist");
    raw.replace("\r\n", "\n")
}

#[test]
fn the_golden_briefing_is_valid_and_byte_identical_to_its_own_rendering() {
    let raw = read_golden();
    let briefing = CompanyBriefing::from_json_str(&raw).expect("golden briefing must load");

    // Round-trip: parse → render → parse.
    let rendered = briefing.to_json_string().expect("serialize");
    let again = CompanyBriefing::from_json_str(&rendered).expect("re-parse");
    assert_eq!(rendered, again.to_json_string().expect("serialize"));
    assert_eq!(again, briefing);

    // Byte-identical to the committed file. `raw` keeps the trailing newline the
    // generator writes, so compare against the pretty JSON exactly.
    assert_eq!(
        format!("{rendered}\n"),
        raw,
        "the committed golden file must be the canonical rendering"
    );
}

#[test]
fn the_golden_briefing_sits_inside_the_token_budget() {
    let raw = std::fs::read_to_string(Path::new(GOLDEN)).expect("golden fixture must exist");
    let briefing = CompanyBriefing::from_json_str(&raw).expect("golden briefing must load");

    assert!(
        briefing.estimated_tokens() <= MAX_BRIEFING_TOKENS,
        "golden rendered {} tokens, budget {MAX_BRIEFING_TOKENS}",
        briefing.estimated_tokens()
    );
    briefing.check_token_budget().expect("budget must hold");

    // The render is fixed input for a fixed briefing: a prompt budget measured
    // over a rendering that drifts is not a budget.
    assert_eq!(briefing.render_prefix(), briefing.render_prefix());
}

#[test]
fn a_future_schema_version_is_rejected_rather_than_ignored() {
    let raw = std::fs::read_to_string(Path::new(GOLDEN)).expect("golden fixture must exist");
    let bumped = raw.replace(
        &format!("\"schema_version\": {SCHEMA_VERSION}"),
        "\"schema_version\": 2",
    );
    assert_ne!(bumped, raw, "the rewrite must actually have happened");

    let err = CompanyBriefing::from_json_str(&bumped)
        .expect_err("schema 2 must not be silently accepted");
    assert_eq!(
        err,
        BriefingError::UnsupportedSchemaVersion {
            found: 2,
            supported: SCHEMA_VERSION
        }
    );
}

#[test]
fn an_unverified_isin_is_a_valid_briefing_and_a_malformed_one_is_not() {
    // The ISIN rework made ISIN optional metadata on Identity, and the briefing
    // follows: `null` means "not verified", not "invalid".
    let raw = read_golden();
    let unverified = raw.replace("\"isin\": \"DK0060336014\"", "\"isin\": null");
    assert_ne!(unverified, raw, "the rewrite must actually have happened");
    let briefing =
        CompanyBriefing::from_json_str(&unverified).expect("an unverified ISIN must be allowed");
    assert!(briefing.isin.is_none());

    // A wrong check digit never even parses: `Isin::deserialize` enforces the
    // Luhn check, so a briefing cannot carry a malformed ISIN at all.
    let malformed = raw.replace("\"DK0060336014\"", "\"DK0060336015\"");
    let err = CompanyBriefing::from_json_str(&malformed)
        .expect_err("a malformed ISIN must not be accepted");
    assert!(matches!(err, BriefingError::Json(_)), "got {err:?}");
}

#[test]
fn a_briefing_missing_as_of_cannot_be_parsed() {
    let raw = read_golden();
    let without_as_of: String = raw
        .lines()
        .filter(|l| !l.contains("\"as_of\""))
        .collect::<Vec<_>>()
        .join("\n");

    let err = CompanyBriefing::from_json_str(&without_as_of)
        .expect_err("a briefing without as_of is not point-in-time");
    assert!(
        matches!(err, BriefingError::Json(_)),
        "expected a parse error naming the missing field, got {err:?}"
    );
}

#[test]
fn unknown_fields_are_rejected_so_silent_drift_fails_the_build() {
    // Injected into `facts`, which is one of the structs that carries
    // `deny_unknown_fields`. `InstrumentId` is deliberately *not* annotated that
    // way: it is shared with `config/` deserialization, and rejecting unknown
    // keys there would break forward compatibility for a type SS-26 does not own.
    let raw = read_golden();
    let drifted = raw.replace(
        "\"facts\": {",
        "\"facts\": {\n      \"experimental_flag\": true,",
    );
    assert_ne!(drifted, raw, "the rewrite must actually have happened");

    let err = CompanyBriefing::from_json_str(&drifted)
        .expect_err("an unknown field must not be swallowed");
    assert!(matches!(err, BriefingError::Json(_)), "got {err:?}");
}

#[test]
fn a_score_without_versions_is_unusable() {
    // Traceability is part of the contract, not a nicety: a decision whose score
    // cannot be traced to a model version and a briefing hash cannot be replayed.
    let raw = std::fs::read_to_string(Path::new(GOLDEN)).expect("golden fixture must exist");
    let briefing = CompanyBriefing::from_json_str(&raw).expect("golden briefing must load");

    // The briefing is the *input* side; this asserts the score side using a
    // score that carries the briefing's hash.
    let request = ScoreRequest {
        event_id: uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111")
            .expect("valid uuid"),
        instrument_id: briefing.instrument_id.clone(),
        symbol: rust_news_trading_poc::model::Symbol::from_registered("NOVO-B")
            .expect("registered symbol"),
        headline: "Novo Nordisk beats on insulin volumes in Q3".to_string(),
        lead_text: "Adjusted EPS rose 12% year on year.".to_string(),
        category: rust_news_trading_poc::model::NewsCategory::Earnings,
        sentiment: rust_news_trading_poc::model::Sentiment::Positive,
        sentiment_score: 0.8,
        confidence: 0.9,
        t_recv_mono: std::time::Duration::from_micros(1_234),
        briefing_hash: "sha256:9f86d081884c7d65".to_string(),
    };
    assert!(!request.scoring_text().is_empty());

    // A score that loses its provenance must not validate.
    let mut score = Score {
        event_id: request.event_id,
        p_edge: 0.62,
        expected_net_bps: 24.5,
        confidence: 0.71,
        event_type: briefing
            .reaction_stats
            .keys()
            .next()
            .copied()
            .expect("the golden briefing carries reaction history"),
        subject_is_ticker: true,
        model_version: String::new(),
        briefing_hash: request.briefing_hash.clone(),
        latency_us: 812,
    };
    assert_eq!(score.validate(), Err(ScoreError::MissingModelVersion));

    score.model_version = "rules-baseline@1.0.0".to_string();
    assert_eq!(score.validate(), Ok(()));
    assert!(ScoreOutcome::Scored(score).is_scored());
}
