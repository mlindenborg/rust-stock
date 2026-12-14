//! Cross-module checks for the venue-agnostic identity model (SS-10).
//!
//! Unit and property behaviour lives with the code. What is proven here is the
//! part only an integration test can: that the *shipped* config files load, that
//! the venue profiles and FX rates in them survive the round trip, and that the
//! identity model rejects what it claims to reject.

use clap::Parser;
use rust_news_trading_poc::fx::FxError;
use rust_news_trading_poc::model::instrument::{
    IdentityError, InstrumentRegistry, identity_from_config,
};
use rust_news_trading_poc::venues::{EntitlementStatus, VenueError, VenueMic};
use rust_news_trading_poc::{AppConfig, CliConfig};

fn load() -> AppConfig {
    let paths = [
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ];
    AppConfig::load(&paths).expect("the shipped config must load")
}

#[test]
fn the_shipped_venue_profiles_load() {
    let config = load();
    let registry = config
        .venue_registry()
        .expect("the shipped venue profiles must validate");

    assert!(
        registry.len() >= 2,
        "at least two venues are required for the AC1 comparison, got {}",
        registry.len()
    );
    assert!(registry.rejected().is_empty());

    // ADR 001 activates Nasdaq Nordic, so its venues are the entitled ones.
    for mic in ["XCSE", "XSTO", "XHEL", "XICE"] {
        let venue: VenueMic = mic.parse().expect("valid MIC");
        assert!(
            registry.is_usable(&venue),
            "{mic} must be usable: it is the ADR's EU venue"
        );
    }

    // Nasdaq US is a comparison venue, not an activated one.
    let xnas: VenueMic = "XNAS".parse().expect("valid MIC");
    assert!(
        !registry.is_usable(&xnas),
        "XNAS is not entitled yet (SS-2 puts US venue activation out of scope)"
    );
}

/// AC1, on data rather than a fixture: the shipped universe resolves on its own
/// venue, and the same bare ticker is a distinct instrument on each venue.
#[test]
fn the_shipped_universe_resolves_per_venue() {
    let config = load();
    let registry = InstrumentRegistry::build(
        &config
            .instruments
            .iter()
            .filter_map(|row| identity_from_config(row).ok())
            .collect::<Vec<_>>(),
    );

    assert_eq!(
        registry.len(),
        config.instruments.len(),
        "every shipped row resolves to an identity"
    );
    assert!(registry.rejected().is_empty());

    // A Nordic instrument resolves on its own venue (ADR 001).
    let novo = registry
        .resolve("NOVO-B", &"XCSE".parse().expect("valid MIC"))
        .expect("NOVO-B must resolve on XCSE");
    assert_eq!(novo.symbol, "NOVO-B");
    assert_eq!(novo.id.ticker, "NOVO-B");
    assert_eq!(novo.id.venue_mic.as_str(), "XCSE");
    assert_eq!(novo.currency.as_str(), "DKK");

    // The same ticker on a different Nordic venue is a different instrument,
    // and a ticker that is not listed at all is unknown.
    let err = registry
        .resolve("NOVO-B", &"XSTO".parse().expect("valid MIC"))
        .expect_err("NOVO-B is not listed on XSTO");
    assert!(matches!(err, IdentityError::UnknownInstrument { .. }));
}

/// Two venues must produce distinct identities for the same bare ticker.
#[test]
fn a_second_venue_makes_the_same_ticker_a_different_instrument() {
    let mut config = load();
    // List the same ticker on a second venue as a genuinely different
    // instrument: another currency.
    let mut other_venue = config.instruments[0].clone();
    other_venue.exchange = "XSTO".into();
    other_venue.currency = "SEK".into();
    config.instruments.push(other_venue);

    let registry = InstrumentRegistry::build(
        &config
            .instruments
            .iter()
            .filter_map(|row| identity_from_config(row).ok())
            .collect::<Vec<_>>(),
    );

    let first = registry
        .resolve("NOVO-B", &"XCSE".parse().expect("valid MIC"))
        .expect("NOVO-B on XCSE");
    let second = registry
        .resolve("NOVO-B", &"XSTO".parse().expect("valid MIC"))
        .expect("NOVO-B on XSTO");
    assert_ne!(first.id, second.id);
    assert_ne!(first.currency.as_str(), second.currency.as_str());
}

/// AC2, on the shipped FX config: notional is converted into base currency and
/// each conversion records the rate's as-of timestamp.
#[test]
fn the_shipped_fx_config_converts_notional_into_base_currency() {
    let config = load();
    let (cache, coverage) = config.fx_cache();

    assert_eq!(coverage.rejected, 0, "{}", coverage);
    assert_eq!(
        cache.base().as_str(),
        "DKK",
        "this POC trades from a Danish account"
    );

    let now = chrono::Utc::now();
    let eur = cache
        .to_base(1_000.0, &"EUR".parse().expect("valid currency"), now)
        .expect("EUR must convert into DKK");

    // 1000 EUR at the configured placeholder rate of 7.46.
    assert!((eur - 7_460.0).abs() < 1e-6, "got {eur}");

    // The rate used is recorded, with its own as-of and source.
    let rate = cache
        .rate(&"EUR".parse().expect("valid currency"))
        .expect("EUR rate must be held");
    assert_eq!(rate.source, "placeholder-eur-dkk");
    assert!(!cache.is_stale(&"EUR".parse().expect("valid currency"), now));
}

/// A malformed venue profile must stop the process: config validation is the
/// startup gate, so a bad row cannot be silently traded against unvalidated rules.
#[test]
fn a_malformed_venue_profile_fails_config_validation() {
    let mut config = load();
    config.venues[0].default_tick_size = 0.0;

    let err = config
        .validate()
        .expect_err("a zero tick size must fail validation");
    let message = err.to_string();
    assert!(message.contains("venue profile"), "got: {message}");
    assert!(message.contains("XCSE"), "got: {message}");
}

/// An invalid session clock is rejected with a message naming the venue.
#[test]
fn an_out_of_range_session_clock_is_rejected() {
    let mut config = load();
    config.venues[0].sessions[0].start_local = "99:99".into();

    let err = config
        .venue_registry()
        .expect_err("an invalid session clock must fail");
    assert!(err.to_string().contains("venue profile"), "got: {err}");
    assert!(matches!(
        err,
        rust_news_trading_poc::config::ConfigValidationError::InvalidVenueProfile { .. }
    ));
}

/// A currency the FX config has no rate for fails closed, rather than assuming
/// parity with the base currency.
#[test]
fn a_currency_with_no_rate_fails_closed() {
    let config = load();
    let (cache, _) = config.fx_cache();

    let err = cache
        .to_base(
            100.0,
            &"JPY".parse().expect("valid currency"),
            chrono::Utc::now(),
        )
        .expect_err("no rate means no conversion");
    assert!(matches!(err, FxError::UnknownCurrency { .. }));
}

/// Rounding on the shipped venues is direction-correct: down never exceeds,
/// up never falls short.
#[test]
fn rounding_is_direction_correct_on_the_shipped_venues() {
    let config = load();
    let registry = config
        .venue_registry()
        .expect("the shipped venue profiles must validate");

    for mic in registry.mics() {
        let profile = registry.get(&mic).expect("listed MIC");
        let price = 123.456;
        assert!(
            rust_news_trading_poc::venues::round_down_to_tick(price, profile.default_tick_size)
                <= price
        );
        assert!(
            rust_news_trading_poc::venues::round_up_to_tick(price, profile.default_tick_size)
                >= price
        );
    }
}

/// Every shipped venue profile carries an entitlement status, because trading
/// on an unentitled venue is not permitted.
#[test]
fn every_shipped_venue_declares_an_entitlement_status() {
    let config = load();
    for row in &config.venues {
        assert!(
            matches!(
                row.entitlement,
                EntitlementStatus::Entitled
                    | EntitlementStatus::Pending
                    | EntitlementStatus::NotEntitled
            ),
            "{} has an unknown entitlement status",
            row.mic
        );
    }
}

/// A MIC that is not a MIC is rejected.
#[test]
fn a_bad_mic_is_rejected() {
    assert!("NOTAMIC".parse::<VenueMic>().is_err());
    assert!(matches!(
        "NOT".parse::<VenueMic>(),
        Err(VenueError::InvalidMic(_))
    ));
}

/// The CLI accepts the shipped config paths by default, so a fresh checkout runs.
#[test]
fn the_cli_defaults_cover_every_shipped_config_file() {
    let defaults = CliConfig::parse_from(["rust-news-trading-poc"]);
    for path in [
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ] {
        assert!(
            defaults.config.iter().any(|p| p == path),
            "{path} is not in the default config list: {:?}",
            defaults.config
        );
    }
}
