//! Risk limits, pre-trade checks and the circuit breaker (spec §10, §11).

use chrono::Utc;
use uuid::Uuid;

use rust_news_trading_poc::feeds::market_data::InMemoryQuoteProvider;
use rust_news_trading_poc::positions::ExitManager;
use rust_news_trading_poc::risk::{
    CircuitBreaker, PreTradePolicy, PreTradeRejection, RiskLimits, RiskViolation,
};
use rust_news_trading_poc::{Order, OrderSide, OrderType, Position, Quote, Symbol};

fn order(quantity: u32) -> Order {
    Order {
        id: Uuid::new_v4(),
        symbol: Symbol("NOVO-B"),
        side: OrderSide::Buy,
        r#type: OrderType::Market,
        quantity,
        triggered_by: "test".into(),
        created_at: Utc::now(),
    }
}

#[test]
fn hard_limits_are_enforced_from_configuration() {
    let config = rust_news_trading_poc::config::RiskConfig::default();
    let limits = RiskLimits::from_config(&config);

    assert_eq!(limits.max_holding_secs, 300);
    assert_eq!(limits.max_positions, 1);
    assert_eq!(limits.max_shares, 100);
    assert_eq!(limits.max_capital_per_trade, 10_000.0);

    assert_eq!(limits.validate_order(&order(50), 100.0), Ok(()));
    assert_eq!(
        limits.validate_order(&order(101), 100.0),
        Err(RiskViolation::SharesExceeded {
            requested: 101,
            allowed: 100
        })
    );
    assert_eq!(
        limits.validate_order(&order(0), 100.0),
        Err(RiskViolation::ZeroQuantity)
    );
    // 100 x 200 exceeds the 10k notional cap.
    assert!(matches!(
        limits.validate_order(&order(100), 200.0),
        Err(RiskViolation::CapitalExceeded { .. })
    ));

    assert_eq!(limits.clamp_shares(5_000), 100);
}

#[test]
fn the_slippage_cap_is_applied_in_both_directions() {
    let limits = RiskLimits::from_config(&rust_news_trading_poc::config::RiskConfig::default());
    assert_eq!(limits.limit_price_for(OrderSide::Buy, 100.0), 100.5);
    assert_eq!(limits.limit_price_for(OrderSide::Sell, 100.0), 99.5);
}

#[test]
fn pre_trade_checks_block_wide_and_stale_quotes() {
    let policy =
        PreTradePolicy::from_config(&rust_news_trading_poc::config::PreTradeConfig::default());

    let good = InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 200.0);
    assert_eq!(policy.check(&good, &Utc::now()), Ok(()));

    let wide = Quote {
        bid_price: 99.0,
        ask_price: 104.0,
        ..good.clone()
    };
    assert!(matches!(
        policy.check(&wide, &Utc::now()),
        Err(PreTradeRejection::SpreadTooWide { .. })
    ));

    let stale = Quote {
        timestamp: Utc::now() - chrono::Duration::seconds(3),
        ..good.clone()
    };
    assert!(matches!(
        policy.check(&stale, &Utc::now()),
        Err(PreTradeRejection::QuoteStale { .. })
    ));

    // Fill quality is measured as a ratio, not an absolute count.
    assert!(policy.accepts_fill(80, 100));
    assert!(!policy.accepts_fill(70, 100));
}

#[test]
fn the_circuit_breaker_trips_and_recovers() {
    let mut breaker = CircuitBreaker::new(3, std::time::Duration::from_secs(60));
    assert!(!breaker.is_open());

    breaker.record(false);
    breaker.record(false);
    assert!(!breaker.is_open(), "a couple of failures must not trip it");
    breaker.record(false);
    assert!(
        breaker.is_open(),
        "the third consecutive failure must trip it"
    );
    assert_eq!(breaker.consecutive_failures(), 3);

    breaker.record(true);
    assert!(!breaker.is_open(), "a success must reset the breaker");
    assert_eq!(breaker.consecutive_failures(), 0);
}

#[test]
fn the_exit_policy_respects_the_holding_target() {
    let manager = ExitManager::default();
    let fresh = position(60);
    let stale = position(400);

    assert_eq!(manager.should_exit(&fresh, None, &Utc::now()), None);
    assert_eq!(
        manager.should_exit(&stale, None, &Utc::now()),
        Some(rust_news_trading_poc::positions::ExitReason::MaxHoldingTime)
    );
}

fn position(age_secs: i64) -> Position {
    Position {
        symbol: Symbol("NOVO-B"),
        side: OrderSide::Buy,
        quantity: 10,
        avg_entry_price: 100.0,
        entry_time: Utc::now() - chrono::Duration::seconds(age_secs),
        triggered_by: "test".into(),
    }
}
