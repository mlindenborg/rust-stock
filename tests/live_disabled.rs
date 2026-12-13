//! Live trading is unreachable without explicit arming (SS-4 AC3, spec §10).
//!
//! The behavioural half of this acceptance criterion — that the binary actually
//! refuses to start — is asserted by the `live-disabled` job in
//! `.github/workflows/ci.yml`, which runs the real binary with `--mode live` and
//! no arming variable. These tests cover the parts a CLI job cannot reach cheaply:
//! the default, the override path, and exactly which values count as arming.

use rust_news_trading_poc::config::{InstrumentConfig, parse_arming_flag};
use rust_news_trading_poc::{AppConfig, TradingMode};
use std::fs;

/// Parse instruments from a TOML file.
fn parse_instruments(path: &str) -> Vec<InstrumentConfig> {
    let text = fs::read_to_string(path).unwrap_or_else(|err| panic!("cannot read {path}: {err}"));
    let doc: toml::Value =
        toml::from_str(&text).unwrap_or_else(|err| panic!("cannot parse {path}: {err}"));
    // TOML [[instruments]] creates an array of tables at key "instruments"
    let instruments: Vec<InstrumentConfig> = doc
        .get("instruments")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    // Convert the table back to TOML string for parsing
                    if let toml::Value::Table(table) = v {
                        let mut s = String::new();
                        for (k, v) in table {
                            let val = match v {
                                toml::Value::String(s) => format!("\"{}\"", s),
                                toml::Value::Integer(i) => i.to_string(),
                                toml::Value::Float(f) => f.to_string(),
                                toml::Value::Boolean(b) => b.to_string(),
                                _ => continue,
                            };
                            s.push_str(&format!("{} = {}\n", k, val));
                        }
                        toml::from_str::<InstrumentConfig>(&s).ok()
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    eprintln!("DEBUG: parsed {} instruments", instruments.len());
    instruments
}

#[test]
fn paper_is_the_default_configuration() {
    // No file, no environment variable, no CLI flag: paper.
    assert_eq!(AppConfig::default().trading_mode, TradingMode::Paper);
}

#[test]
fn nothing_but_an_explicit_affirmative_arms_live() {
    for armed in ["1", "true", "yes", " true ", "YES"] {
        assert!(
            parse_arming_flag(Some(armed)),
            "{armed:?} must count as arming"
        );
    }

    // Absent, empty, and every plausible near-miss must NOT arm.
    for unarmed in [
        None,
        Some(""),
        Some(" "),
        Some("0"),
        Some("no"),
        Some("on"),
        Some("armed"),
        Some("POC_ARM_LIVE"),
    ] {
        assert!(
            !parse_arming_flag(unarmed),
            "{unarmed:?} must not count as arming"
        );
    }
}

/// AC1: an ambiguous universe aborts startup rather than silently picking a
/// row — which is what `AppConfig::load` -> `validate` enforces.
#[test]
fn a_duplicate_ticker_aborts_config_loading() {
    let mut rows = parse_instruments("config/instruments.toml");
    let duplicate = rows[0].clone();
    let expected_symbol = rows[0].symbol.clone();
    rows.push(duplicate);

    let config = rust_news_trading_poc::AppConfig {
        instruments: rows,
        ..Default::default()
    };

    let err = config
        .validate()
        .expect_err("a duplicate ticker must abort startup");
    assert!(err.to_string().contains(&expected_symbol), "got: {err}");
}
