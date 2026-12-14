//! Order lifecycle transitions and submission idempotency (spec §11, §8).

use chrono::Utc;
use uuid::Uuid;

use rust_news_trading_poc::execution::{Broker, IdempotencyLog, OrderManager, PaperBroker};
use rust_news_trading_poc::model::OrderStatus;
use rust_news_trading_poc::positions::OrderLifecycle;
use rust_news_trading_poc::{Order, OrderSide, OrderType, Symbol};

#[test]
fn every_order_status_has_the_expected_transitions() {
    use OrderStatus::*;

    let from_pending = OrderLifecycle::next(PendingNew).expect("PendingNew must have transitions");
    assert_eq!(from_pending.len(), 2);
    assert!(from_pending.contains(&Acknowledged));
    assert!(from_pending.contains(&Rejected));

    let from_acked =
        OrderLifecycle::next(Acknowledged).expect("Acknowledged must have transitions");
    assert!(from_acked.contains(&PartiallyFilled));
    assert!(from_acked.contains(&Filled));
    assert!(from_acked.contains(&Cancelled));
    assert!(from_acked.contains(&Rejected));
    assert!(
        !from_acked.contains(&PendingNew),
        "statuses never move backwards"
    );

    for terminal in [Filled, Cancelled, Rejected] {
        assert_eq!(
            OrderLifecycle::next(terminal),
            None,
            "{terminal} must be terminal"
        );
        assert!(!OrderLifecycle::can_transition(terminal, PendingNew));
    }
}

#[test]
fn statuses_never_move_backwards() {
    use OrderStatus::*;

    assert!(OrderLifecycle::can_transition(PendingNew, Acknowledged));
    assert!(!OrderLifecycle::can_transition(Acknowledged, PendingNew));
    assert!(!OrderLifecycle::can_transition(Filled, PartiallyFilled));

    // A self-transition is only legal while the order is still open.
    assert!(OrderLifecycle::can_transition(
        PartiallyFilled,
        PartiallyFilled
    ));
    assert!(!OrderLifecycle::can_transition(Filled, Filled));
}

#[test]
fn terminal_statuses_are_not_active() {
    assert!(OrderStatus::PendingNew.is_active());
    assert!(OrderStatus::PartiallyFilled.is_active());
    assert!(!OrderStatus::Filled.is_active());
    assert!(!OrderStatus::Cancelled.is_active());
    assert!(!OrderStatus::Rejected.is_active());
}

#[test]
fn a_submitted_order_is_tracked_until_completed() {
    let mut manager = OrderManager::new(PaperBroker::new("paper"));
    assert!(manager.is_empty());
    assert_eq!(manager.broker_name(), "paper");

    let order = sample_order(Uuid::new_v4(), 50);
    let ack = block_on(manager.submit(order.clone())).expect("submission must succeed");

    assert!(ack.accepted);
    assert_eq!(manager.in_flight(), 1);

    assert_eq!(
        OrderManager::<PaperBroker>::status_of(&ack),
        OrderStatus::Filled
    );
    assert!(
        manager.complete(order.id).is_some(),
        "completing must stop tracking"
    );
    assert!(manager.is_empty());
}

#[test]
fn a_duplicate_order_id_is_collapsed_into_its_first_submission() {
    // The broker is what rejects duplicates, which is what makes a reconnect
    // safe: the engine re-sends the same id and the venue answers "already have
    // it" instead of filling twice.
    let broker = PaperBroker::new("paper");
    let order = sample_order(Uuid::new_v4(), 50);

    let first = block_on(broker.submit_order(&order)).expect("first submission must succeed");
    assert!(first.accepted);

    let second = block_on(broker.submit_order(&order)).expect("retry must succeed");
    assert!(
        !second.accepted,
        "a retried submission must not double-fill"
    );
    assert_eq!(second.order_id, order.id);
}

#[test]
fn the_idempotency_log_evicts_in_fifo_order() {
    let mut log = IdempotencyLog::with_capacity(2);
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let c = Uuid::new_v4();

    assert!(!log.check_and_record(a));
    assert!(!log.check_and_record(b));
    assert!(!log.check_and_record(c));
    assert_eq!(log.len(), 2);
    assert!(!log.check_and_record(a), "the evicted id looks new again");
    assert!(log.check_and_record(c), "recent ids are still remembered");
}

fn sample_order(id: Uuid, quantity: u32) -> Order {
    Order {
        id,
        symbol: Symbol("NOVO-B"),
        side: OrderSide::Buy,
        r#type: OrderType::Limit { limit_price: 195.5 },
        quantity,
        triggered_by: "test".into(),
        created_at: Utc::now(),
    }
}

/// Minimal blocking bridge for the async broker interface in a sync test.
///
/// The POC runs inside a Tokio runtime; unit tests stay sync so a hung future
/// cannot hang the whole test binary.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build a test runtime")
        .block_on(future)
}
