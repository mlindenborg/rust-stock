//! Cross-module checks for the virtual exchange (SS-19).
//!
//! Unit behaviour lives with the code in `src/execution/virtual_exchange.rs`.
//! What is proven here is the part only an integration test can: that paper and
//! the simulator share one submission path because only the config-selected
//! `Broker` differs, and that the switch is one line of config (SS-19 AC1).

use rust_news_trading_poc::Engine;
use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::execution::{
    Broker, OrderManager, PaperBroker, VirtualExchange, VirtualExchangeConfig,
};
use rust_news_trading_poc::model::{Order, OrderSide, OrderType, Symbol};
use uuid::Uuid;

fn market_order(symbol: Symbol, quantity: u32, side: OrderSide) -> Order {
    Order {
        id: Uuid::new_v4(),
        symbol,
        side,
        r#type: OrderType::Market,
        quantity,
        triggered_by: "test-event".into(),
        created_at: chrono::Utc::now(),
    }
}

fn buy_limit(symbol: Symbol, limit_price: f64) -> Order {
    Order {
        id: Uuid::new_v4(),
        symbol,
        side: OrderSide::Buy,
        r#type: OrderType::Limit { limit_price },
        quantity: 100,
        triggered_by: "test-event".into(),
        created_at: chrono::Utc::now(),
    }
}

/// AC1: the two venues answer the same trait, and the difference is behaviour,
/// not interface.
#[tokio::test]
async fn the_simulator_and_paper_share_one_submission_path() {
    let paper: std::sync::Arc<dyn Broker> = std::sync::Arc::new(PaperBroker::new("paper"));
    let sim = VirtualExchange::new(VirtualExchangeConfig {
        partial_fill_probability: 1.0,
        partial_fill_ratio: 0.5,
        halt_probability: 0.0,
        ..VirtualExchangeConfig::default()
    });
    sim.set_price(Symbol("NOVO-B"), 200.0);
    let sim_venue: std::sync::Arc<dyn Broker> = std::sync::Arc::new(sim);

    let order = market_order(Symbol("NOVO-B"), 100, OrderSide::Buy);

    let paper_ack = paper.submit_order(&order).await.expect("paper answers");
    let sim_ack = sim_venue
        .submit_order(&order)
        .await
        .expect("simulator answers");

    // Both accepted, and both told the caller *what* filled and at what price,
    // rather than leaving it to be recomputed.
    assert!(paper_ack.accepted);
    assert_eq!(paper_ack.filled_quantity, 100, "paper fills in full");
    assert!(paper_ack.fill_price.is_some());

    assert!(sim_ack.accepted);
    assert_eq!(
        sim_ack.filled_quantity, 50,
        "the simulator reports its partial fill"
    );
    assert!(sim_ack.fill_price.is_some());
}

/// Paper still fills at the limit plus bps, and now says so in the ack.
#[tokio::test]
async fn paper_fills_at_the_limit_plus_bps_and_says_so() {
    let paper: std::sync::Arc<dyn Broker> = std::sync::Arc::new(PaperBroker::new("paper"));
    let order = buy_limit(Symbol("NOVO-B"), 195.50);

    let ack = paper.submit_order(&order).await.expect("paper answers");

    let fill = ack.fill_price.expect("a fill was reported");
    // P1-7: slippage is adverse, but a limit fill may never exceed its own
    // limit. The raw slippage would be ~195.59775, above the limit, so it is
    // clamped rather than paid.
    assert!(
        (fill - 195.50).abs() < 1e-9,
        "a buy limit must not fill above itself, got {fill}"
    );
    assert!(fill <= 195.50, "limit violated: {fill}");
    assert_eq!(ack.filled_quantity, 100);
}

/// An unfilled limit is accepted with no fill — not a rejection.
#[tokio::test]
async fn an_unfilled_limit_is_accepted_but_reports_no_fill() {
    let sim = VirtualExchange::new(VirtualExchangeConfig {
        limit_fill_probability: 0.0,
        halt_probability: 0.0,
        ..VirtualExchangeConfig::default()
    });
    sim.set_price(Symbol("NOVO-B"), 200.0);
    let venue: std::sync::Arc<dyn Broker> = std::sync::Arc::new(sim.clone());

    let ack = venue
        .submit_order(&buy_limit(Symbol("NOVO-B"), 100.0))
        .await
        .expect("answers");

    assert!(ack.accepted, "a resting limit is accepted, not rejected");
    assert_eq!(ack.filled_quantity, 0);
    assert_eq!(ack.fill_price, None);
    assert_eq!(sim.resting_count(), 1);
}

/// A duplicate cannot double-fill, including through the manager's own path.
#[tokio::test]
async fn a_duplicate_order_cannot_double_fill_through_the_manager() {
    let sim = VirtualExchange::new(VirtualExchangeConfig {
        halt_probability: 0.0,
        ..VirtualExchangeConfig::default()
    });
    sim.set_price(Symbol("NOVO-B"), 200.0);
    let venue: std::sync::Arc<dyn Broker> = std::sync::Arc::new(sim.clone());

    let mut manager = OrderManager::new(std::sync::Arc::clone(&venue));
    let order = market_order(Symbol("NOVO-B"), 100, OrderSide::Buy);

    let first = manager.submit(order.clone()).await.expect("submits");
    let second = manager.submit(order).await.expect("answers");

    assert!(first.accepted);
    assert!(first.filled_quantity > 0);
    assert!(!second.accepted, "the duplicate is refused by the venue");
    assert_eq!(second.filled_quantity, 0);
}

/// The shipped `config/strategy.toml` must actually carry the simulator settings:
/// a typo there would silently fall back to defaults and a stress test would not
/// be testing what it claims.
#[test]
fn the_shipped_config_carries_the_simulator_settings() {
    let config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    assert!(
        !config.uses_virtual_exchange(),
        "the simulator stays off by default (spec §10: paper is the default)"
    );
    // The section parses even when the flag is off.
    let sim = &config.virtual_exchange;
    assert_eq!(sim.seed, 20_261_213);
    assert_eq!(sim.reaction_pct, 5.0);
    assert_eq!(sim.partial_fill_ratio, 0.5);
    sim.validate().expect("the shipped settings are valid");
}

/// AC1: the config flag alone picks the venue, and the engine says which it is.
#[test]
fn the_config_switch_selects_the_simulator() {
    let paper = AppConfig::default();
    assert!(!paper.uses_virtual_exchange());

    let simulated = AppConfig {
        enable_virtual_exchange: true,
        virtual_exchange: VirtualExchangeConfig::default(),
        ..AppConfig::default()
    };
    assert!(simulated.uses_virtual_exchange());

    assert_eq!(Engine::new(paper).broker_name(), "paper");
    assert_eq!(Engine::new(simulated).broker_name(), "virtual-exchange");
}

/// A simulator config that cannot produce sane probabilities falls back to
/// paper rather than running a nonsense stress test.
#[test]
fn a_broken_simulator_config_falls_back_to_paper() {
    let broken = AppConfig {
        enable_virtual_exchange: true,
        virtual_exchange: VirtualExchangeConfig {
            partial_fill_ratio: -1.0,
            ..VirtualExchangeConfig::default()
        },
        ..AppConfig::default()
    };

    assert_eq!(
        Engine::new(broken).broker_name(),
        "paper",
        "a broken sim config must not trade"
    );
}

/// The simulator's config round-trips through TOML, so `config/strategy.toml`
/// can carry it.
#[test]
fn the_simulator_config_round_trips_through_toml() {
    let config = VirtualExchangeConfig {
        seed: 99,
        reaction_pct: 7.5,
        reaction_delay_ms: 500,
        partial_fill_probability: 0.3,
        ..VirtualExchangeConfig::default()
    };

    let text = toml::to_string(&config).expect("serialises");
    let parsed: VirtualExchangeConfig = toml::from_str(&text).expect("parses back");

    assert_eq!(config, parsed);
}

#[test]
fn an_out_of_range_probability_is_refused_at_config_time() {
    let broken = VirtualExchangeConfig {
        halt_probability: 2.0,
        ..VirtualExchangeConfig::default()
    };
    assert!(broken.validate().is_err());
}

/// Slippage is adverse in both directions, so a round trip loses money on the
/// simulator as it does on a real venue.
#[tokio::test]
async fn slippage_is_adverse_in_both_directions() {
    let sim = VirtualExchange::new(VirtualExchangeConfig {
        halt_probability: 0.0,
        ..VirtualExchangeConfig::default()
    });
    sim.set_price(Symbol("NOVO-B"), 200.0);
    let venue: std::sync::Arc<dyn Broker> = std::sync::Arc::new(sim.clone());

    let buy = venue
        .submit_order(&market_order(Symbol("NOVO-B"), 10, OrderSide::Buy))
        .await
        .expect("answers");
    let sell = venue
        .submit_order(&market_order(Symbol("NOVO-B"), 10, OrderSide::Sell))
        .await
        .expect("answers");

    assert!(buy.accepted && sell.accepted);
    let buy_price = buy.fill_price.expect("fill");
    let sell_price = sell.fill_price.expect("fill");
    assert!(
        buy_price > sell_price,
        "slippage is adverse in both directions"
    );
}
