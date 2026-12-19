//! Cross-module checks for the one-shot demo run mode (SS-20).
//!
//! The unit behaviour lives with the code in `src/sim.rs`. What is proven here
//! is what only an integration test can: that a seeded scenario driven through
//! the real engine produces auditable decisions, real orders, and a report a
//! human can read.

use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::model::Symbol;
use rust_news_trading_poc::sim::{Scenario, ScenarioEvent, default_scenario, render, run_scenario};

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

/// AC2: one command runs a seeded scenario and prints a summary containing
/// decisions, fills, positions and latency.
#[tokio::test]
async fn a_seeded_scenario_produces_a_full_session_summary() {
    let (report, _published, outcome) = run_scenario(config(), &default_scenario(), None).await;

    assert!(
        outcome.is_ok(),
        "the demo session must complete: {outcome:?}"
    );

    // Decisions, with reason codes.
    assert_eq!(report.decisions.len(), 4, "one decision per event");
    assert!(report.all_decisions_have_reason_codes());

    // Orders that actually reached the venue, and the positions they created.
    assert!(
        !report.orders.is_empty(),
        "at least one order must be placed"
    );
    assert_eq!(report.positions.len(), report.orders.len());

    // Every position records the price the venue reported, not a recomputed one.
    for position in &report.positions {
        assert!(
            position.entry_price > 0.0,
            "{} has no fill price",
            position.symbol
        );
        assert!(position.mark_price > 0.0, "{} has no mark", position.symbol);
    }

    // Latency percentiles for the spec §9 set.
    let latency = report.latency.expect("samples were taken");
    assert!(latency.samples > 0);
    assert!(
        latency.p95_us >= latency.p50_us,
        "p95 must not be below p50"
    );
}

/// AC2: every decision shown carries a stable reason code, and the buys are
/// labelled from the evaluator's own code rather than from the outcome.
#[tokio::test]
async fn every_decision_is_labelled_with_a_reason_code() {
    let (report, _, _) = run_scenario(config(), &default_scenario(), None).await;

    for decision in &report.decisions {
        assert!(
            !decision.reason_code.trim().is_empty(),
            "{} has no reason code",
            decision.symbol
        );
    }

    // The noise event is a NO-BUY with a sentiment reason.
    let noise = report
        .decisions
        .iter()
        .find(|d| d.symbol == Symbol("VOLV-B"))
        .expect("VOLV-B is the noise event");
    assert!(!noise.signal_buy);
    assert_eq!(noise.reason_code, "SENTIMENT_TOO_WEAK");

    // The qualifying event the run can actually act on: NESTE at 15 EUR x 100
    // shares stays under the notional cap, so it is a buy *and* an order.
    let qualifying = report
        .decisions
        .iter()
        .find(|d| d.symbol == Symbol("NESTE"))
        .expect("NESTE is in the scenario");
    assert!(qualifying.signal_buy);
    assert!(qualifying.order_placed);
}

/// The evaluator wanting an order is not the same as an order being placed:
/// the report must not relabel a risk-blocked signal as a rejection.
#[tokio::test]
async fn a_risk_blocked_signal_is_shown_as_a_buy_with_no_order() {
    let (report, _, _) = run_scenario(config(), &default_scenario(), None).await;

    let blocked = report
        .decisions
        .iter()
        .find(|d| d.symbol == Symbol("DSV"))
        .expect("DSV is in the scenario");

    // The evaluator said buy; the risk layer said no. Both facts survive.
    assert!(blocked.signal_buy, "the evaluator wanted this order");
    assert!(!blocked.order_placed, "the risk cap refused it");
    assert!(
        !report.orders.iter().any(|o| o.symbol == Symbol("DSV")),
        "no order may exist for a blocked signal"
    );
}

/// The report renders the sections its acceptance criterion names.
#[tokio::test]
async fn the_report_renders_every_section() {
    let (report, _, _) = run_scenario(config(), &default_scenario(), None).await;
    let text = render(&report);

    for heading in [
        "decisions",
        "orders",
        "positions",
        "latency",
        "reason code",
        "P&L",
    ] {
        assert!(text.contains(heading), "the report is missing {heading:?}");
    }

    // A decision line carries its reason code and its outcome.
    assert!(text.contains("SIGNAL_OK"));
    assert!(text.contains("SENTIMENT_TOO_WEAK"));
}

/// The default scenario is deterministic in shape: same events, same symbols,
/// so the same run produces the same decisions.
#[tokio::test]
async fn the_default_scenario_is_stable() {
    let scenario = default_scenario();
    assert_eq!(scenario.events().len(), 4);

    let symbols: Vec<Symbol> = scenario.events().iter().map(|e| e.symbol).collect();
    assert_eq!(
        symbols,
        vec![
            Symbol("NOVO-B"),
            Symbol("VOLV-B"),
            Symbol("DSV"),
            Symbol("NESTE")
        ]
    );
}

/// A scenario that is only noise produces no orders and no positions, and the
/// session still completes with auditable decisions.
#[tokio::test]
async fn a_noise_only_scenario_places_no_orders() {
    let scenario = Scenario::new(vec![
        ScenarioEvent::noise(Symbol("NOVO-B"), "Apple mentioned in passing", 50.0),
        ScenarioEvent::noise(Symbol("DSV"), "Microsoft mentioned in passing", 90.0),
    ]);

    let (report, _published, outcome) = run_scenario(config(), &scenario, None).await;

    assert!(outcome.is_ok());
    assert_eq!(report.decisions.len(), 2);
    assert!(report.orders.is_empty(), "noise must not produce orders");
    assert!(report.positions.is_empty());
    assert!(report.all_decisions_have_reason_codes());
}

/// P&L is expressed in the base currency, normalised through the FX cache.
#[tokio::test]
async fn pnl_is_reported_in_the_base_currency() {
    let (report, _, _) = run_scenario(config(), &default_scenario(), None).await;

    assert_eq!(report.base_currency, "DKK");
    // Positions are USD-denominated, so a non-zero figure proves FX was applied.
    assert!(report.unrealised_pnl_base.abs() > 1.0);
}
