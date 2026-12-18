//! Document source registry (story SS-65 / D2).
//!
//! The acceptance criteria are the test list:
//!
//! 1. Every instrument maps to at least one source, or is listed as uncovered -
//!    a counted coverage claim, not an assertion about a file nobody read.
//! 2. Every enabled source has a terms verdict and owner approval on record.
//! 3. Startup refuses an unknown or unapproved source.

use rust_news_trading_poc::sources::{
    AccessMethod, SourceConfig, SourceRegistry, SourceValidationError, TermsVerdict, Usage, permit,
    validate_source,
};

/// A source with an approved verdict, so a test does not repeat the verdict.
fn source(id: &str, covers: &str) -> SourceConfig {
    SourceConfig {
        id: id.to_string(),
        name: format!("{id} name"),
        covers: covers.to_string(),
        method: AccessMethod::Api,
        url: format!("https://example.test/{id}"),
        paid: false,
        rate_limit_per_minute: Some(60),
        robots_allowed: true,
        cost_note: String::new(),
        timestamp_precision: "minute".to_string(),
        verdict: Some(TermsVerdict {
            permits: vec![Usage::Store, Usage::Display],
            approver: "ML".to_string(),
            approved_at: "2026-12-18".to_string(),
            notes: "terms reviewed".to_string(),
        }),
    }
}

/// Parse the `[[sources]]` rows out of a TOML document.
fn rows_of(raw: &str) -> Vec<SourceConfig> {
    let parsed: toml::Value = raw.parse().expect("must be valid toml");
    parsed
        .get("sources")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.clone().try_into().ok()).collect())
        .unwrap_or_default()
}

/// The tickers in `config/instruments.toml`, which is the universe this
/// registry has to cover (AC1).
fn universe_tickers() -> Vec<String> {
    let raw =
        std::fs::read_to_string("config/instruments.toml").expect("instruments.toml must ship");
    let parsed: toml::Value = raw.parse().expect("instruments.toml must parse");
    parsed
        .get("instruments")
        .and_then(|v| v.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("symbol"))
                .filter_map(|symbol| symbol.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The registry the repository actually ships, parsed from the config files.
fn shipped_registry() -> SourceRegistry {
    let raw =
        std::fs::read_to_string("config/sources.toml").expect("config/sources.toml must ship");
    let rows = rows_of(&raw);
    assert!(
        !rows.is_empty(),
        "the shipped registry must name at least one source"
    );
    SourceRegistry::build(&rows).expect("the shipped registry builds")
}

/// AC1: coverage is counted, and a gap is a gap.
#[test]
fn coverage_counts_covered_and_gaps() {
    let registry = SourceRegistry::build(&[
        source("announcements", "NOVO-B DSV VWS"),
        source("reports", "NOVO-B"),
    ])
    .expect("the registry builds");

    let universe = vec![
        "NOVO-B".to_string(),
        "DSV".to_string(),
        "VWS".to_string(),
        "ORSTED".to_string(),
    ];
    let coverage = registry.coverage(&universe, &["NOVO-B".to_string(), "ORSTED".to_string()]);

    assert_eq!(coverage.instruments, 4);
    assert_eq!(coverage.covered, 3, "three tickers have a source");
    assert_eq!(coverage.uncovered, 1, "ORSTED has none");
    assert_eq!(coverage.gaps, 1, "ORSTED was expected and is missing");
    assert_eq!(coverage.storable, 2, "both sources may be stored");
}

/// AC1: a source that merely mentions a ticker inside another word does not
/// cover it, so the count is not inflated by a substring match.
#[test]
fn a_substring_is_not_coverage() {
    let registry = SourceRegistry::build(&[source("page", "NOVO-BOOKING GROUP")])
        .expect("the registry builds");

    let coverage = registry.coverage(&["NOVO-B".to_string()], &[]);
    assert_eq!(coverage.covered, 0, "NOVO-B is not NOVO-BOOKING");
}

/// AC2: a source with no verdict is valid config but not enabled.
#[test]
fn a_source_without_a_verdict_is_not_enabled() {
    let mut row = source("unapproved", "NOVO-B");
    row.verdict = None;

    let errors = validate_source(&row);
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, SourceValidationError::NoTermsVerdict { .. })),
        "got {errors:?}"
    );
    assert!(
        permit(&row, Usage::Store).is_err(),
        "no verdict means no permission, including Store"
    );
}

/// AC2: a verdict with nobody named as approving it is not approval.
#[test]
fn a_verdict_with_no_approver_is_not_approval() {
    let mut row = source("unsigned", "NOVO-B");
    if let Some(verdict) = row.verdict.as_mut() {
        verdict.approver = "  ".to_string();
    }

    let errors = validate_source(&row);
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, SourceValidationError::NoApprover { .. })),
        "got {errors:?}"
    );
    assert!(permit(&row, Usage::Display).is_err());
}

/// AC2: a paid source with no cost note is refused rather than defaulted.
#[test]
fn a_paid_source_needs_a_cost_note() {
    let mut row = source("expensive", "NOVO-B");
    row.paid = true;

    let errors = validate_source(&row);
    assert!(
        errors
            .iter()
            .any(|e| matches!(e, SourceValidationError::PaidNoCostNote { .. })),
        "got {errors:?}"
    );
}

/// AC2: a source can permit one use and refuse another.
#[test]
fn uses_are_separate_not_one_flag() {
    let row = source("partial", "NOVO-B");

    assert!(permit(&row, Usage::Store).is_ok());
    assert!(permit(&row, Usage::Display).is_ok());
    assert!(
        permit(&row, Usage::Train).is_err(),
        "training is not permitted by this verdict"
    );
}

/// AC3: an id the registry does not know about is refused, naming the id.
#[test]
fn an_unknown_source_is_refused() {
    let registry =
        SourceRegistry::build(&[source("announcements", "NOVO-B")]).expect("the registry builds");

    let err = registry
        .permit("not-registered", Usage::Store)
        .expect_err("unknown");
    assert!(
        matches!(err, SourceValidationError::UnknownSource { .. }),
        "got {err:?}"
    );
    assert!(err.to_string().contains("not-registered"), "got {err}");
}

/// AC3: two sources with one id is a build failure, not a warning.
#[test]
fn a_duplicate_id_fails_the_build() {
    let err = SourceRegistry::build(&[source("dup", "NOVO-B"), source("dup", "DSV")])
        .expect_err("a duplicate id must abort the build");
    assert!(
        matches!(err, SourceValidationError::DuplicateId { .. }),
        "got {err:?}"
    );
}

/// The shipped config must load and be internally consistent.
#[test]
fn the_shipped_registry_is_internally_consistent() {
    let registry = shipped_registry();
    assert!(
        registry.problems().is_empty(),
        "every shipped source must be complete and approved: {:?}",
        registry.problems()
    );
}

/// AC1, on the shipped files rather than a fixture: every one of the 43
/// instruments has a source that may be stored, so none is listed as uncovered.
#[test]
fn the_shipped_registry_covers_every_instrument() {
    let universe = universe_tickers();
    assert_eq!(universe.len(), 43, "the universe is 43 instruments");

    let coverage = shipped_registry().coverage(&universe, &universe);
    assert_eq!(coverage.instruments, 43);
    assert_eq!(
        coverage.covered, 43,
        "no instrument is uncovered: {coverage}"
    );
    assert_eq!(coverage.uncovered, 0);
    assert_eq!(coverage.gaps, 0, "no instrument is expected but missing");
}

/// AC2 with real data: the verdicts are per use, so the report source permits
/// display and refuses store and train.
#[test]
fn the_shipped_report_source_permits_display_only() {
    let registry = shipped_registry();

    assert!(registry.permit("announcements", Usage::Store).is_ok());
    assert!(registry.permit("announcements", Usage::Display).is_ok());
    assert!(registry.permit("announcements", Usage::Train).is_ok());

    assert!(registry.permit("company-reports", Usage::Display).is_ok());
    let store = registry
        .permit("company-reports", Usage::Store)
        .expect_err("storing a report needs rights the verdict does not grant");
    assert!(
        store.to_string().contains("company-reports"),
        "the refusal must name the source: {store}"
    );
    assert!(registry.permit("company-reports", Usage::Train).is_err());
}

/// AC3: startup refuses a source that is not approved.
///
/// The refusal is what makes the registry a gate rather than a comment: an
/// unapproved source that starts anyway is an archive of documents we may not
/// hold, discovered months later.
#[test]
fn startup_refuses_an_unapproved_source() {
    let mut raw =
        std::fs::read_to_string("config/sources.toml").expect("config/sources.toml must ship");
    // Drop the approver from the proposal row so it is unapproved but otherwise
    // complete, which is the case AC3 names.
    let blank_approver = format!("approver = {}{}", char::from(34), char::from(34));
    raw = raw.replace("approver = \"ML\"", blank_approver.as_str());

    // Validation runs on the parsed rows, so the edited text is parsed here
    // rather than round-tripping through a file.
    let rows = rows_of(&raw);
    let registry = SourceRegistry::build(&rows).expect("the registry builds");
    assert!(
        !registry.problems().is_empty(),
        "a source with no approver must be reported as a problem"
    );

    let err = rust_news_trading_poc::config::validate_sources(&rows)
        .expect_err("an unapproved source must refuse to start");
    assert!(
        err.contains("approver"),
        "the refusal must name the reason, got: {err}"
    );
}
