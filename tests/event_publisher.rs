//! SS-37 / W1: the event publisher, exercised through its public API.
//!
//! The unit tests in `src/publish/mod.rs` cover the drop arithmetic. This file
//! exists for the part they cannot see: whether a *caller outside the crate* —
//! which is what W2 (HTTP) and W3 (the live view) will be — can actually build
//! a publisher, subscribe, publish and read a real `EngineEvent` back off the
//! public API, with a real `tokio` runtime rather than a `#[tokio::test]`.

use rust_news_trading_poc::publish::{EngineEvent, EngineEventKind, EventPublisher};
use uuid::Uuid;

fn decision() -> EngineEvent {
    EngineEvent::decision(
        "NOVO-B",
        Uuid::new_v4(),
        "SIGNAL_OK",
        "sentiment POSITIVE",
        true,
        Some("Novo beats".into()),
    )
}

/// A subscriber outside the crate can read what the engine published.
#[tokio::test]
async fn an_outside_caller_reads_what_was_published() {
    let publisher = EventPublisher::with_capacity(16);
    let mut subscriber = publisher.subscribe();

    publisher.publish(decision());
    let event = subscriber.recv().await.expect("an event arrives");

    match event.kind {
        EngineEventKind::Decision {
            reason_code, buy, ..
        } => {
            assert_eq!(reason_code, "SIGNAL_OK");
            assert!(buy);
        }
        other => panic!("expected a decision, got {other:?}"),
    }
    assert_eq!(event.symbol, "NOVO-B");
    assert!(
        event.emitted_at_ms > 0,
        "the event carries its own timestamp"
    );
}

/// The AC1 shape, end to end: a stalled reader does not stop the publisher, and
/// what it lost is a number rather than a silence.
#[tokio::test]
async fn a_stalled_reader_is_not_an_obstacle() {
    let capacity = 4;
    let publisher = EventPublisher::with_capacity(capacity);

    // No `recv`, no `try_recv`, no await: the engine's shape when nobody is
    // watching. Every publish returns on its own.
    let stalled = publisher.subscribe();
    for _ in 0..capacity * 3 {
        publisher.publish(decision());
    }
    drop(stalled);

    assert_eq!(publisher.published(), (capacity * 3) as u64);
    assert_eq!(publisher.dropped(), (capacity * 2) as u64);
}

/// tokio's own lag report agrees with the publisher's drop count.
///
/// Two independent accounts of the same loss: the publisher's arithmetic, and
/// tokio's `Lagged(n)` handed to the reader too late to keep up. If they ever
/// disagree, one of them is wrong and this fails.
#[tokio::test]
async fn tokios_lag_report_agrees_with_the_drop_counter() {
    let capacity = 4;
    let publisher = EventPublisher::with_capacity(capacity);
    let mut subscriber = publisher.subscribe();

    for _ in 0..capacity * 3 {
        publisher.publish(decision());
    }

    let observed_lag = match subscriber.try_recv() {
        Err(tokio::sync::broadcast::error::TryRecvError::Lagged(n)) => n,
        other => panic!("expected a lag report, got {:?}", other.err()),
    };

    assert_eq!(
        observed_lag,
        publisher.dropped(),
        "tokio says {} events were overwritten, the publisher counted {}",
        observed_lag,
        publisher.dropped()
    );
}
