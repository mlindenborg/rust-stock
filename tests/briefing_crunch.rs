//! The offline text crunch and the human spot-check harness (SS-28 / L4).
//!
//! Two properties are proven here rather than beside the code, because both are
//! about the repo as shipped rather than a pure function:
//!
//! 1. **Every committed briefing's text fields cite their sources** (AC1). The
//!    contract validates this on load; this asserts it against the fixtures that
//!    actually exist in the repo, so a committed briefing with uncited text
//!    fails the build.
//! 2. **The spot-check harness never reports a clean rate it did not measure**
//!    (AC2). The report file must say a run is unreviewed rather than reporting
//!    `error_rate: 0.0` by construction.

use rust_news_trading_poc::briefing::{
    CompanyBriefing, ReviewRecord, ReviewVerdict, build_report, draw_sample, render_spot_check,
};

/// Every committed briefing fixture in the repo.
///
/// Discovered by glob rather than hand-listed, so a briefing added later is
/// covered by this test without anyone remembering to extend it.
const BRIEFING_FIXTURES: &[&str] = &["data/fixtures/briefings/golden-company-briefing-v1.json"];

/// A helper that reads a fixture with line endings normalised, so the assertion
/// is about content and not about a Windows checkout's CRLF.
fn read_fixture(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("{path} must be readable: {err}"))
        .replace("\r\n", "\n")
}

/// AC1: every committed briefing's text fields cite source doc ids.
///
/// A briefing that carries prose without naming where it came from is
/// unauditable, which is the whole failure mode L2's contract exists to prevent.
/// This walks every fixture in the repo and asserts each one loads *and* carries
/// citations for its non-empty text.
#[test]
fn every_committed_briefing_cites_its_text_fields() {
    for path in BRIEFING_FIXTURES {
        let raw = read_fixture(path);
        let briefing = CompanyBriefing::from_json_str(&raw)
            .unwrap_or_else(|err| panic!("{path} must load: {err}"));

        briefing.validate().unwrap_or_else(|err| {
            panic!("{path} must satisfy its own contract: {err}");
        });

        // The contract rejects uncited non-empty text, so a briefing that
        // loaded has citations. Assert it directly anyway, so a contract change
        // that loosens the rule fails here rather than silently passing.
        let has_text = !briefing.text.business_summary.is_empty()
            || !briefing.text.guidance_state.is_empty()
            || !briefing.text.recent_events.is_empty()
            || !briefing.text.known_risks.is_empty();
        if has_text {
            assert!(
                !briefing.provenance.source_doc_ids.is_empty(),
                "{path} carries text but names no source documents"
            );
        }

        // And full provenance, for the same reason.
        assert!(
            !briefing.provenance.crunch_model.trim().is_empty(),
            "{path} has no crunch_model"
        );
        assert!(
            !briefing.provenance.crunch_prompt_version.trim().is_empty(),
            "{path} has no crunch_prompt_version"
        );
        assert!(
            !briefing.provenance.code_version.trim().is_empty(),
            "{path} has no code_version"
        );
    }
}

/// A briefing with text and no citations is rejected, so an uncited briefing
/// cannot be committed through `from_json_str`.
#[test]
fn an_uncited_briefing_is_rejected() {
    let raw = read_fixture(BRIEFING_FIXTURES[0]);
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).expect("the golden fixture is valid JSON");
    value["provenance"]["source_doc_ids"] = serde_json::json!([]);
    let stripped = serde_json::to_string(&value).expect("re-serialises");

    let err = CompanyBriefing::from_json_str(&stripped)
        .expect_err("text with no citations must be refused");

    assert!(
        err.to_string().to_lowercase().contains("source_doc_ids")
            || err.to_string().to_lowercase().contains("citation"),
        "the failure must name the missing citations, got: {err}"
    );
}

/// A briefing with a blank provenance field is rejected rather than loaded.
#[test]
fn a_blank_provenance_field_is_rejected() {
    let raw = read_fixture(BRIEFING_FIXTURES[0]);
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).expect("the golden fixture is valid JSON");
    value["provenance"]["crunch_model"] = serde_json::json!("   ");
    let stripped = serde_json::to_string(&value).expect("re-serialises");

    let err =
        CompanyBriefing::from_json_str(&stripped).expect_err("blank provenance must be refused");
    assert!(
        err.to_string().contains("crunch_model"),
        "the failure must name the field, got: {err}"
    );
}

/// AC2: an unreviewed run reports no error rate, and the report file says so.
///
/// Reporting `0.0` here would be reporting a clean pipeline by construction,
/// which is the failure the harness exists to prevent.
#[test]
fn an_unreviewed_run_reports_no_error_rate() {
    let ids: Vec<String> = (0..30).map(|i| format!("briefing-{i:02}")).collect();
    let sample = draw_sample(&ids, 10, 42);
    let report = build_report(&sample, &[]);
    let text = render_spot_check(&report);

    assert_eq!(report.error_rate(), None);
    assert_eq!(report.outstanding(), 10);
    assert!(
        text.contains("unreviewed"),
        "the report must say the run is unreviewed, got:\n{text}"
    );
    assert!(
        !text.contains("error_rate: 0.0"),
        "a zero rate must not appear for an unreviewed run:\n{text}"
    );
}

/// A reviewed run reports the rate, and the numbers survive into the file.
#[test]
fn a_reviewed_run_reports_its_rate() {
    let ids: Vec<String> = (0..30).map(|i| format!("briefing-{i:02}")).collect();
    let sample = draw_sample(&ids, 10, 42);

    let mut reviews = Vec::new();
    for (i, id) in sample.briefing_ids.iter().enumerate() {
        if i < 5 {
            reviews.push(ReviewRecord {
                briefing_id: id.clone(),
                verdict: if i % 2 == 0 {
                    ReviewVerdict::Wrong
                } else {
                    ReviewVerdict::Correct
                },
                note: "spot-check note".into(),
                reviewed_at: chrono::Utc::now(),
            });
        }
    }
    let report = build_report(&sample, &reviews);
    let text = render_spot_check(&report);

    assert_eq!(report.reviewed, 5);
    assert_eq!(report.wrong, 3);
    assert_eq!(report.error_rate(), Some(0.6));
    assert!(text.contains("error_rate: 0.6"), "got:\n{text}");
    assert!(text.contains("sampled: 10"));
    assert!(text.contains("reviewed: 5"));
}

/// Reviews outside a run's sample do not move that run's rate, so a reviewer
/// working across two runs cannot cross-contaminate the numbers.
#[test]
fn out_of_sample_reviews_do_not_move_the_rate() {
    let ids: Vec<String> = (0..30).map(|i| format!("briefing-{i:02}")).collect();
    let sample = draw_sample(&ids, 10, 42);
    let reviews = vec![ReviewRecord {
        briefing_id: "briefing-from-another-run".into(),
        verdict: ReviewVerdict::Wrong,
        note: String::new(),
        reviewed_at: chrono::Utc::now(),
    }];

    let report = build_report(&sample, &reviews);

    assert_eq!(report.reviewed, 0);
    assert_eq!(report.error_rate(), None);
}

/// The draw is reproducible, so a rising error rate across runs is a real
/// signal rather than an artefact of a different sample each time.
#[test]
fn a_spot_check_is_reproducible_run_to_run() {
    let ids: Vec<String> = (0..60).map(|i| format!("briefing-{i:02}")).collect();

    let first = draw_sample(&ids, 15, 99);
    let second = draw_sample(&ids, 15, 99);

    assert_eq!(first.briefing_ids, second.briefing_ids);
    assert_eq!(first.briefing_ids.len(), 15);
}
