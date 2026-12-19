//! SS-23: the demo scenarios are committed, reproducible, and the README's
//! example commands exist as real flags.
//!
//! Two properties are proven here rather than in unit tests, because they are
//! about the repo as shipped rather than a pure function:
//! 1. Every scenario fixture parses and runs through the real engine, with the
//!    decision, order and position numbers the README records.
//! 2. Every command in the README's demo section names a flag the CLI accepts.

use rust_news_trading_poc::AppConfig;
use rust_news_trading_poc::sim::{Scenario, render, run_scenario};

/// A committed scenario, with the shape the README records for it.
struct ScenarioCase {
    path: &'static str,
    /// Number of decisions the report shows.
    decisions: usize,
    /// Number of orders the report shows.
    orders: usize,
    /// Number of positions still open at the end.
    open_positions: usize,
}

/// What each shipped scenario produces.
///
/// `orders` is one per scenario, not two, and that is the SS-22 fix showing:
/// `config/risk.toml` allows a single concurrent position, so the *second*
/// qualifying signal in the same burst is refused by the risk governor with
/// `MAX_POSITIONS` rather than silently opening a position and replacing the
/// first. Before SS-22 that replacement happened with only a warning, so the
/// first position was dropped without ever being sold.
const SCENARIOS: &[ScenarioCase] = &[
    ScenarioCase {
        path: "data/fixtures/demo_up_five.jsonl",
        decisions: 3,
        orders: 1,
        open_positions: 1,
    },
    ScenarioCase {
        path: "data/fixtures/demo_down_five.jsonl",
        decisions: 3,
        orders: 1,
        open_positions: 1,
    },
    ScenarioCase {
        path: "data/fixtures/demo_halt.jsonl",
        decisions: 1,
        orders: 1,
        open_positions: 1,
    },
];

/// SS-58's guard: every fixture headline that is *meant to qualify* carries a
/// token from the shipped keyword list.
///
/// This is the test that makes the dead-config finding impossible to repeat
/// silently. `news_keywords` was unread by code AND mis-nested in the TOML, so
/// it never deserialized - and nobody noticed, because the fixtures were built
/// against an evaluator whose keyword gate was off. Turning the gate on with
/// those fixtures in place would have changed which events qualify.
///
/// Only headlines that *qualify* are checked. The deliberate noise events
/// (neutral sentiment, meant to be refused) are expected to carry no token, and
/// are what the scenario's NO-BUY column is for.
#[test]
fn every_qualifying_fixture_headline_carries_a_shipped_keyword() {
    let config = config();
    let keywords: Vec<String> = config
        .news_keywords
        .iter()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    assert!(
        !keywords.is_empty(),
        "the shipped config must carry keywords, or the gate is off again"
    );

    for case in SCENARIOS {
        let scenario = Scenario::from_fixture(std::path::Path::new(case.path))
            .unwrap_or_else(|err| panic!("{} must load: {err}", case.path));

        for event in scenario.events() {
            // A noise event is refused on sentiment or category; it has no
            // business carrying a token, and asserting one would make this test
            // lie about what qualifies.
            let is_noise = event.sentiment_score.abs() < config.strategy.min_abs_sentiment
                || !config
                    .strategy
                    .allowed_categories()
                    .contains(&event.category);
            if is_noise {
                continue;
            }

            let headline = event.headline.to_ascii_lowercase();
            let hit = keywords
                .iter()
                .find(|keyword| headline.contains(keyword.as_str()));
            assert!(
                hit.is_some(),
                "{}: the qualifying headline {:?} carries no shipped token, \
                 so the keyword gate would refuse it",
                case.path,
                event.headline
            );
        }
    }
}

/// The config the shipped binary runs with: the real files, not the built-in
/// fallback. The fallback carries no `as_of`, so every row fails closed and the
/// demo would show no orders at all.
fn config() -> AppConfig {
    AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load")
}

/// Every committed scenario runs and produces the numbers the README records.
#[tokio::test]
async fn every_scenario_produces_its_documented_shape() {
    for case in SCENARIOS {
        let scenario = Scenario::from_fixture(std::path::Path::new(case.path))
            .unwrap_or_else(|err| panic!("{} must load: {err}", case.path));

        let (report, _published, outcome) = run_scenario(config(), &scenario, None).await;
        assert!(outcome.is_ok(), "{} must complete: {outcome:?}", case.path);

        assert_eq!(
            report.decisions.len(),
            case.decisions,
            "{}: decisions",
            case.path
        );
        assert_eq!(report.orders.len(), case.orders, "{}: orders", case.path);
        assert_eq!(
            report.positions.len(),
            case.open_positions,
            "{}: open positions",
            case.path
        );

        // Every decision carries a stable reason code — the report is auditable.
        assert!(
            report.all_decisions_have_reason_codes(),
            "{}: every decision needs a reason code",
            case.path
        );

        // The rendered report names each decision's symbol, so the README's
        // "what a healthy run shows" stays checkable.
        let text = render(&report);
        for decision in &report.decisions {
            assert!(
                text.contains(decision.symbol.as_str()),
                "{}: report omits {}",
                case.path,
                decision.symbol
            );
        }
    }
}

/// AC2: a scenario replays identically from a fixed seed — the numbers do not
/// drift between runs, so the README's expected values are a real assertion.
#[tokio::test]
async fn a_scenario_repeats_identically() {
    let scenario = Scenario::from_fixture(std::path::Path::new(SCENARIOS[0].path))
        .expect("scenario must load");

    let (first, _, _) = run_scenario(config(), &scenario, None).await;
    let (second, _, _) = run_scenario(config(), &scenario, None).await;

    let shape = |r: &rust_news_trading_poc::sim::SessionReport| {
        (
            r.decisions.len(),
            r.orders.len(),
            r.positions.len(),
            r.unrealised_pnl_base.to_bits(),
        )
    };
    assert_eq!(shape(&first), shape(&second), "the scenario must repeat");
}

/// AC1 / doc drift: every flag the README's demo section names exists on the
/// CLI, so the documented commands stay runnable.
#[test]
fn the_readme_demo_commands_use_real_flags() {
    use clap::Parser;
    use rust_news_trading_poc::config::{CliConfig, MarketDataMode};

    // Parse the flags the README uses; an unknown flag is a parse error, which
    // is what keeps the docs honest.
    let cli = CliConfig::parse_from([
        "rust-news-trading-poc",
        "--sim",
        "--fixture",
        "data/fixtures/demo_up_five.jsonl",
    ]);

    assert!(cli.sim);
    assert_eq!(
        cli.fixture.as_deref(),
        Some("data/fixtures/demo_up_five.jsonl")
    );

    // A fixture path implies offline replay: no network, no credentials.
    let config = config().with_cli_overrides(&cli);
    assert_eq!(
        config.replay_fixture,
        Some(std::path::PathBuf::from("data/fixtures/demo_up_five.jsonl"))
    );
    assert_eq!(config.market_data_mode, MarketDataMode::Replay);
}

/// A scenario fixture that is not JSON is an error, not a silent fallback.
#[test]
fn a_malformed_scenario_fixture_is_an_error() {
    let err = Scenario::from_fixture_bytes(b"this is not json\n")
        .expect_err("a malformed fixture must not silently become a scenario");
    assert!(err.to_string().contains("malformed line"), "got: {err}");
}

/// A missing scenario fixture is an error, so a demo never falls back to a
/// different scenario than the one asked for.
#[test]
fn a_missing_scenario_fixture_is_an_error() {
    let err = Scenario::from_fixture(std::path::Path::new("data/fixtures/does_not_exist.jsonl"))
        .expect_err("a missing fixture must not silently become a scenario");
    assert!(
        err.to_string().contains("does_not_exist"),
        "the error must name the file: {err}"
    );
}
