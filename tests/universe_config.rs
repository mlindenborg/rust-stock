//! Cross-module universe checks (SS-8).
//!
//! Unit behaviour lives with the code in `src/universe/mod.rs`. What is checked
//! here is the part only an integration test can prove: that the *shipped*
//! config files actually satisfy the acceptance criteria — every row carrying
//! provenance, the allowlist distinguishing its outcomes, and a malformed row
//! being handled rather than silently traded.

use rust_news_trading_poc::universe::{Allowlist, UniverseStatus};
use rust_news_trading_poc::{AppConfig, Coverage};

/// A whole `[[instruments]]` document, so a row can be parsed without dragging
/// in the rest of `AppConfig`.
#[derive(serde::Deserialize)]
struct InstrumentDoc {
    instruments: Vec<rust_news_trading_poc::config::InstrumentConfig>,
}

fn parse(path: &str) -> Vec<rust_news_trading_poc::config::InstrumentConfig> {
    let text =
        std::fs::read_to_string(path).unwrap_or_else(|err| panic!("cannot read {path}: {err}"));
    let doc: InstrumentDoc =
        toml::from_str(&text).unwrap_or_else(|err| panic!("cannot parse {path}: {err}"));
    doc.instruments
}

/// AC3: every row in the shipped universe carries a source and an `as_of`, and
/// the loader reports coverage over all of them.
#[test]
fn the_shipped_universe_carries_provenance_on_every_row() {
    let rows = parse("config/instruments.toml");
    assert!(!rows.is_empty(), "the shipped universe must not be empty");

    for row in &rows {
        assert!(
            row.source.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "{} has no source",
            row.symbol
        );
        assert!(
            row.as_of.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "{} has no as_of",
            row.symbol
        );
    }

    let allowlist = Allowlist::build(&rows).expect("the shipped universe must build");
    assert_eq!(allowlist.coverage().total_rows, rows.len());
    // Every shipped row resolves to a registered `Symbol`, so none may be
    // reported unresolved: that would mean a configured instrument the engine
    // cannot trade.
    assert_eq!(
        allowlist.coverage().unresolvable,
        0,
        "{}",
        allowlist.coverage()
    );
    assert_eq!(
        allowlist.coverage().fail_closed,
        0,
        "{}",
        allowlist.coverage()
    );
}

/// AC2: the three lookup outcomes are distinguishable on the shipped universe.
#[test]
fn lookups_on_the_shipped_universe_are_distinguishable() {
    let rows = parse("config/instruments.toml");
    let allowlist = Allowlist::build(&rows).expect("the shipped universe must build");

    let first = &rows[0].symbol;
    let allowed = allowlist.lookup(first);
    assert_eq!(allowed, UniverseStatus::Allowed);
    assert!(allowed.is_allowed());
    assert_eq!(allowed.reason_code(), None);
    assert!(allowlist.provenance(first).is_some());

    // Excluded and unknown both fail closed, and say which they are.
    let excluded = allowlist.lookup("__EXCLUDED_EXAMPLE__");
    assert_eq!(excluded, UniverseStatus::Unknown);
    assert!(!excluded.is_allowed());
    assert!(excluded.detail().is_some());
}

/// AC1: a malformed row is recorded and fails closed instead of being dropped,
/// and the rest of the universe still loads.
#[test]
fn a_malformed_row_fails_closed_without_losing_the_universe() {
    let mut rows = parse("config/instruments.toml");
    let bad_symbol = rows[0].symbol.clone();
    rows[0].as_of = None; // provenance omitted: the row must fail closed

    let allowlist = Allowlist::build(&rows).expect("a bad row must not abort the load");

    let status = allowlist.lookup(&bad_symbol);
    assert!(status.reason_code().is_some(), "got: {status:?}");
    assert!(!status.is_allowed(), "got: {status:?}");
    assert_eq!(allowlist.coverage().fail_closed, 1);
    // The rest of the universe is untouched.
    for row in &rows[1..] {
        assert_eq!(allowlist.lookup(&row.symbol), UniverseStatus::Allowed);
    }
}

/// AC1: an ambiguous universe aborts startup rather than silently picking a
/// row — which is `AppConfig::load` -> `validate` enforces.
#[test]
fn a_duplicate_ticker_aborts_config_loading() {
    let mut rows = parse("config/instruments.toml");
    let duplicate = rows[0].clone();
    let expected_symbol = rows[0].symbol.clone();
    rows.push(duplicate);

    let config = AppConfig {
        instruments: rows,
        ..Default::default()
    };

    let err = config
        .validate()
        .expect_err("a duplicate ticker must abort startup");
    assert!(err.to_string().contains(&expected_symbol), "got: {err}");
}

/// The EU placeholder universe parses, is unambiguous, and reports itself as
/// configured-but-unresolvable until the venue-agnostic identity model (SS-10)
/// lets the engine express those tickers.
#[test]
fn the_eu_placeholder_universe_loads_and_reports_coverage() {
    let rows = parse("config/universe_placeholder_eu.toml");

    for row in &rows {
        assert!(
            row.source.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "{} has no source",
            row.symbol
        );
        assert!(
            row.as_of.as_deref().is_some_and(|s| !s.trim().is_empty()),
            "{} has no as_of",
            row.symbol
        );
    }

    let allowlist = Allowlist::build(&rows).expect("the placeholder universe must build");
    let coverage = allowlist.coverage();
    assert_eq!(
        coverage,
        &Coverage {
            total_rows: rows.len(),
            ..*coverage
        }
    );

    // Nothing in it is tradable yet — the engine cannot express these venues.
    assert!(
        rows.len() > 50,
        "expected a real placeholder set, got {}",
        rows.len()
    );
    assert_eq!(coverage.allowed, 0, "{}", allowlist.coverage());
    assert_eq!(coverage.fail_closed, 0, "{}", allowlist.coverage());
    // Every row is provably provenance-complete, so none is fail-closed.
    assert_eq!(
        coverage.unresolvable,
        rows.len(),
        "{}",
        allowlist.coverage()
    );
}

/// The default config and the placeholder file must not be the same universe:
/// loading one replaces the other, so the engine always has exactly one.
#[test]
fn the_shipped_and_placeholder_universes_are_distinct() {
    let shipped = parse("config/instruments.toml");
    let placeholder = parse("config/universe_placeholder_eu.toml");

    let overlap: Vec<_> = placeholder
        .iter()
        .map(|row| row.symbol.clone())
        .filter(|symbol| shipped.iter().any(|row| &row.symbol == symbol))
        .collect();
    assert!(
        overlap.is_empty(),
        "symbols must not appear in both universes: {overlap:?}"
    );
}
