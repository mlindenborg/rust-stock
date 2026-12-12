//! Paper-broker integration: the full submission path with no venue (spec §11,
//! §13 Phase 3: "paper broker integration").

use chrono::Utc;
use uuid::Uuid;

use rust_news_trading_poc::execution::{Broker, PaperBroker};
use rust_news_trading_poc::feeds::market_data::InMemoryQuoteProvider;
use rust_news_trading_poc::positions::PositionTracker;
use rust_news_trading_poc::{Order, OrderSide, OrderType, Position, Quote, Symbol};

/// Buy a symbol through the paper broker and record the resulting position.
async fn buy(order: Order) -> (bool, PaperBroker) {
    let broker = PaperBroker::new("paper").with_slippage_bps(5.0);
    let accepted = broker
        .submit_order(&order)
        .await
        .expect("paper broker must always answer")
        .accepted;
    (accepted, broker)
}

#[tokio::test]
async fn a_well_formed_order_is_accepted_and_priced() {
    let order = Order {
        id: Uuid::new_v4(),
        symbol: Symbol::AAPL,
        side: OrderSide::Buy,
        r#type: OrderType::Limit { limit_price: 195.5 },
        quantity: 10,
        triggered_by: "test".into(),
        created_at: Utc::now(),
    };

    let (accepted, broker) = buy(order.clone()).await;
    assert!(accepted);

    // 5bp of slippage on a 195.50 limit is ~0.098.
    let fill = broker.fill_price(&order, 195.50);
    assert!(
        (fill - 195.59775).abs() < 1e-6,
        "unexpected fill price {fill}"
    );
}

#[tokio::test]
async fn a_zero_quantity_order_is_not_accepted() {
    let order = Order {
        id: Uuid::new_v4(),
        symbol: Symbol::MSFT,
        side: OrderSide::Buy,
        r#type: OrderType::Market,
        quantity: 0,
        triggered_by: "test".into(),
        created_at: Utc::now(),
    };
    let (accepted, _) = buy(order).await;
    assert!(!accepted);
}

#[tokio::test]
async fn cancelling_a_paper_order_is_reported_as_impossible() {
    let broker = PaperBroker::new("paper");
    let err = broker
        .cancel_order(Uuid::new_v4())
        .await
        .expect_err("paper fills synchronously, so there is nothing to cancel");
    assert!(!err.is_retryable(), "a rejection is not worth retrying");
}

#[tokio::test]
async fn the_paper_broker_fills_are_deterministic_for_the_same_inputs() {
    let broker = PaperBroker::new("paper");
    let order = Order {
        id: Uuid::new_v4(),
        symbol: Symbol::NVDA,
        side: OrderSide::Buy,
        r#type: OrderType::Market,
        quantity: 5,
        triggered_by: "test".into(),
        created_at: Utc::now(),
    };
    let first = broker.fill_price(&order, 135.0);
    let second = broker.fill_price(&order, 135.0);
    assert_eq!(first, second, "paper fills must be reproducible in replay");
}

#[tokio::test]
async fn a_position_moves_notionally_with_the_fill() {
    // End-to-end: quote -> order -> position, all paper. This is the shape of the
    // integration test the broker epic keeps regressing against.
    let quote: Quote = InMemoryQuoteProvider::mock_quote(Symbol::AAPL, 200.0);
    let broker = PaperBroker::new("paper");

    let order = Order {
        id: Uuid::new_v4(),
        symbol: quote.symbol,
        side: OrderSide::Buy,
        r#type: OrderType::Limit {
            limit_price: broker.fill_price(
                &Order {
                    id: Uuid::new_v4(),
                    symbol: quote.symbol,
                    side: OrderSide::Buy,
                    r#type: OrderType::Market,
                    quantity: 10,
                    triggered_by: "test".into(),
                    created_at: Utc::now(),
                },
                quote.mid_price(),
            ),
        },
        quantity: 10,
        triggered_by: "test".into(),
        created_at: Utc::now(),
    };

    let ack = broker.submit_order(&order).await.expect("must answer");
    assert!(ack.accepted);

    let entry = broker.fill_price(&order, quote.mid_price());
    let mut tracker = PositionTracker::new();
    tracker.open(Position {
        symbol: quote.symbol,
        side: OrderSide::Buy,
        quantity: order.quantity,
        avg_entry_price: entry,
        entry_time: Utc::now(),
        triggered_by: "test".into(),
    });

    assert_eq!(tracker.get(Symbol::AAPL).map(|p| p.quantity), Some(10));
    assert_eq!(tracker.symbols(), vec![Symbol::AAPL]);

    let closed = tracker.close(Symbol::AAPL).expect("position must be open");
    assert!((closed.avg_entry_price - entry).abs() < f64::EPSILON);
    assert!(tracker.is_empty());
}

#[tokio::test]
async fn the_broker_reports_itself_available() {
    let broker = PaperBroker::new("paper");
    assert!(broker.is_available().await);
    assert_eq!(broker.name(), "paper");
}
