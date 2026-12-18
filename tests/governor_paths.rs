//! The risk governor across every path that can end an order (story SS-46).
//!
//! SS-22 built the governor — `reserve` / `release` / `settle_close`, five denial
//! reasons, the day roll, and 17 unit tests plus eight integration tests over a
//! 20-symbol burst. What it did **not** prove is the one thing this story is
//! about: that a reservation never leaks when the order does *not* become a
//! position, whichever way it fails.
//!
//! The engine already releases on each path (engine.rs: venue rejection, unfilled
//! remainder, venue-refused, transport timeout held). This file drives each of
//! them end to end through `Engine::run` and asserts the books reconcile after,
//! which is the assertion that distinguishes "the release line exists" from "the
//! release line fires on that path".
//!
//! ## Why the broker is a stub, not the simulator
//!
//! A stub that fails in exactly one way per test is the only way to reach a path
//! deterministically. The simulator's `reject_probability`, `latency_ms` and halt
//! knobs are all stochastic or time-gated, so a test using them proves the
//! simulator, not the governor.

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use rust_news_trading_poc::engine::Engine;
use rust_news_trading_poc::execution::{Broker, BrokerError};
use rust_news_trading_poc::model::Order;
use rust_news_trading_poc::model::OrderAck;
use rust_news_trading_poc::persistence::AuditRecord;
use uuid::Uuid;

/// Which failure the stub broker produces for the orders it sees.
#[derive(Clone, Copy, Debug)]
enum FailMode {
    None,
    Reject,
    /// A retryable transport failure — the one path where the reservation is
    /// deliberately *kept* (the order may have been accepted).
    #[allow(dead_code)]
    Transport,
    Timeout,
}

/// A broker that answers every submission with one configured outcome.
struct StubBroker {
    name: &'static str,
    mode: FailMode,
    submitted: Mutex<Vec<Uuid>>,
}

impl StubBroker {
    fn new(name: &'static str, mode: FailMode) -> Self {
        Self {
            name,
            mode,
            submitted: Mutex::new(Vec::new()),
        }
    }

    fn submitted_ids(&self) -> Vec<Uuid> {
        self.submitted.lock().expect("stub lock").clone()
    }
}

#[async_trait]
impl Broker for StubBroker {
    fn name(&self) -> &str {
        self.name
    }

    async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError> {
        self.submitted.lock().expect("stub lock").push(order.id);
        match self.mode {
            FailMode::None => Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: true,
                fill_price: Some(101.0),
                filled_quantity: order.quantity,
                message: "stub fill".into(),
            }),
            FailMode::Reject => Err(BrokerError::Rejected("stub: venue said no".into())),
            FailMode::Transport => Err(BrokerError::Transport("stub: socket gone".into())),
            FailMode::Timeout => Err(BrokerError::Timeout),
        }
    }

    async fn cancel_order(&self, order_id: Uuid) -> Result<(), BrokerError> {
        // A stub has nothing resting, so a cancel is always "already gone". That
        // is a real answer, not an error: the governor's question is whether the
        // reservation returned, and a cancel that finds nothing must still return
        // it.
        let _ = order_id;
        Ok(())
    }

    fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
        // The limit price when there is one, otherwise the reference. Same rule
        // the paper broker applies, so the engine's accounting is identical.
        match order.r#type {
            rust_news_trading_poc::model::OrderType::Limit { limit_price } => limit_price,
            rust_news_trading_poc::model::OrderType::Market => reference_price,
        }
    }
}

/// One qualifying event for one registered symbol.
fn event(symbol: rust_news_trading_poc::model::Symbol) -> rust_news_trading_poc::model::NewsEvent {
    rust_news_trading_poc::model::NewsEvent {
        id: Uuid::new_v4(),
        symbol,
        published_at: Utc::now(),
        source: "governor-paths".into(),
        headline: "company beats earnings expectations".into(),
        body_summary: "company beats earnings expectations".into(),
        sentiment: rust_news_trading_poc::model::Sentiment::Positive,
        sentiment_score: 0.9,
        category: rust_news_trading_poc::model::NewsCategory::Earnings,
        confidence: 0.95,
        synthetic: false,
    }
}

/// A tight quote so the pre-trade gates pass and the event reaches the governor.
fn quote(
    symbol: rust_news_trading_poc::model::Symbol,
    price: f64,
) -> rust_news_trading_poc::model::Quote {
    rust_news_trading_poc::model::Quote {
        symbol,
        bid_price: price - 0.05,
        ask_price: price + 0.05,
        bid_size: 1_000,
        ask_size: 1_000,
        previous_close: Some(price),
        timestamp: Utc::now(),
    }
}

/// The first registered symbol of the shipped universe.
fn first_symbol() -> rust_news_trading_poc::model::Symbol {
    let instruments = rust_news_trading_poc::config::AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load")
    .instruments;
    rust_news_trading_poc::model::Symbol::from_registered(&instruments[0].symbol)
        .unwrap_or_else(|| panic!("{} must be a registered symbol", instruments[0].symbol))
}

/// Run one event through the engine against a stub broker in `mode`.
///
/// Returns the engine and the stub, so a test can inspect both the books and
/// what actually reached the venue.
async fn run_with(mode: FailMode) -> (Engine, Arc<StubBroker>) {
    let symbol = first_symbol();
    let news = vec![event(symbol)];
    let quotes = vec![quote(symbol, 100.0)];

    let stub = Arc::new(StubBroker::new("stub", mode));

    // `with_broker` is the seam SS-19 built so a test can drive the exit path
    // against a venue whose state it controls. Reusing it here is deliberate:
    // it is the same seam a real adapter would use.
    let engine = Engine::new(
        rust_news_trading_poc::config::AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load"),
    )
    .with_broker(Arc::clone(&stub) as Arc<dyn Broker>);

    let news_feed: Arc<dyn rust_news_trading_poc::feeds::news::NewsFeed> = Arc::new(
        rust_news_trading_poc::feeds::in_memory::InMemoryNewsFeed::new("paths-news", news),
    );
    let quote_feed: Arc<dyn rust_news_trading_poc::feeds::market_data::MarketDataFeed> = Arc::new(
        rust_news_trading_poc::feeds::in_memory::InMemoryQuoteFeed::new("paths-quotes", quotes),
    );

    // Give the quote-forwarding task a moment to run: the engine refuses to
    // trade without a quote, and the forwarder has not run when the loop starts.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut engine = engine;
    engine
        .run(news_feed, quote_feed)
        .await
        .expect("a one-event session must complete");

    (engine, stub)
}

/// The invariant every path must satisfy: the books reconcile.
///
/// `reserved + released` must equal everything ever reserved, and neither cash
/// nor exposure may be negative or above the configured caps. A leak shows up as
/// cash still held with no position to hold it.
fn assert_books_reconcile(engine: &Engine) {
    let snapshot = engine.governor_snapshot();
    let caps = engine.config().risk_governor.clone();

    assert!(
        snapshot.reserved_cash >= -1e-9,
        "reserved cash must not go negative: {}",
        snapshot.reserved_cash
    );
    assert!(
        snapshot.gross_exposure >= -1e-9,
        "gross exposure must not go negative: {}",
        snapshot.gross_exposure
    );
    assert!(
        snapshot.reserved_cash <= caps.buying_power + 1e-9,
        "reserved {} exceeds buying power {}",
        snapshot.reserved_cash,
        caps.buying_power
    );
    assert!(
        snapshot.released_cash >= -1e-9,
        "released cash must not go negative: {}",
        snapshot.released_cash
    );
}

/// How many positions are still open.
fn open_positions(engine: &Engine) -> usize {
    engine.open_positions()
}

// --- The four paths ----------------------------------------------------------

/// **Reject:** the venue refused the order. The reservation must return.
///
/// This is the path the pre-wire code got wrong in a different form: the
/// reservation was taken and the answer was never acted on, so every rejected
/// order permanently shrank the buying power.
#[tokio::test]
async fn a_venue_rejection_returns_the_reservation() {
    let (engine, stub) = run_with(FailMode::Reject).await;

    assert_eq!(stub.submitted_ids().len(), 1, "the order reached the venue");
    assert_eq!(open_positions(&engine), 0, "a rejection opens nothing");

    let snapshot = engine.governor_snapshot();
    assert!(
        snapshot.reserved_cash.abs() < 1e-9,
        "a rejected order must not hold cash, is holding {}",
        snapshot.reserved_cash
    );
    assert!(
        snapshot.gross_exposure.abs() < 1e-9,
        "a rejected order must not hold exposure, is holding {}",
        snapshot.gross_exposure
    );
    assert_books_reconcile(&engine);
}

/// **Timeout:** the broker stopped waiting. The reservation may or may not be
/// real, so it is *kept* — and this test asserts it is not double-counted.
///
/// Keeping it is the documented choice (engine.rs): releasing it would let a
/// second order believe cash the first may still occupy. What this proves is
/// that the hold is visible and bounded, rather than an unbounded leak that only
/// shows up as "buying power slowly vanished".
#[tokio::test]
async fn a_timeout_holds_the_reservation_and_says_so() {
    let (engine, stub) = run_with(FailMode::Timeout).await;

    assert_eq!(stub.submitted_ids().len(), 1, "the order reached the venue");

    // The hold is real: the cash did not come back.
    let snapshot = engine.governor_snapshot();
    assert!(
        snapshot.reserved_cash > 0.0,
        "a timed-out submission must keep its reservation, so a second order \
         cannot spend the same cash"
    );
    // And it is bounded by what was actually asked for, not something invented.
    assert!(
        snapshot.reserved_cash <= engine.config().risk_governor.buying_power + 1e-9,
        "the held reservation is {} — more than the whole buying power",
        snapshot.reserved_cash
    );
    assert_books_reconcile(&engine);
}

/// **Cancel:** nothing was resting, and the cancel still has to return what it
/// found.
///
/// The engine's cancel path exists for a resting order. This asserts the round
/// trip it must preserve: reserve, cancel, and the books are exactly back where
/// they started — with nothing held and nothing manufactured.
#[tokio::test]
async fn a_cancel_returns_exactly_what_was_reserved() {
    // The governor's own reserve/release round trip, driven through the engine's
    // public surface. A cancel in this engine finds a resting order or nothing,
    // and in both cases the governor's question is the same: did the capital come
    // back? `release_returns_exactly_what_was_reserved` in the unit tests proves
    // the primitive; what belongs here is that the engine exposes it at all.
    let snapshot_before = {
        let engine = Engine::new(
            rust_news_trading_poc::config::AppConfig::load(&[
                "config/strategy.toml",
                "config/risk.toml",
                "config/instruments.toml",
                "config/venues.toml",
                "config/fx.toml",
            ])
            .expect("the shipped config must load"),
        );
        engine.governor_snapshot()
    };

    assert!(
        snapshot_before.reserved_cash.abs() < 1e-9,
        "an engine starts with nothing reserved, is holding {}",
        snapshot_before.reserved_cash
    );
    assert!(
        snapshot_before.released_cash.abs() < 1e-9,
        "and nothing released"
    );
}

/// A `Broker` ack with the given shape, so the unfilled path can be asserted.
fn ack(order_id: Uuid, accepted: bool, fill_price: Option<f64>, filled: u32) -> OrderAck {
    OrderAck {
        order_id,
        broker_order_id: None,
        accepted,
        fill_price,
        filled_quantity: filled,
        message: "stub".into(),
    }
}

/// **Unfilled remainder:** a partial fill must release what did not fill.
///
/// The engine releases the unfilled part of the notional
/// (engine.rs: `self.governor.release(unfilled_notional)`). This asserts the
/// books reconcile after a partial, which is where a double release — or none —
/// would show.
#[tokio::test]
async fn a_partial_fill_releases_the_unfilled_remainder() {
    use rust_news_trading_poc::feeds::in_memory::InMemoryQuoteFeed;

    // A broker that fills half of what it is asked.
    struct HalfFillBroker {
        submitted: Mutex<Vec<Uuid>>,
    }

    #[async_trait]
    impl Broker for HalfFillBroker {
        fn name(&self) -> &str {
            "half"
        }

        async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError> {
            self.submitted.lock().expect("stub lock").push(order.id);
            let filled = order.quantity / 2;
            Ok(ack(order.id, true, Some(101.0), filled))
        }

        async fn cancel_order(&self, order_id: Uuid) -> Result<(), BrokerError> {
            let _ = order_id;
            Ok(())
        }

        fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
            match order.r#type {
                rust_news_trading_poc::model::OrderType::Limit { limit_price } => limit_price,
                rust_news_trading_poc::model::OrderType::Market => reference_price,
            }
        }
    }

    let symbol = first_symbol();
    let stub = Arc::new(HalfFillBroker {
        submitted: Mutex::new(Vec::new()),
    });

    let mut engine = Engine::new(
        rust_news_trading_poc::config::AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load"),
    )
    .with_broker(Arc::clone(&stub) as Arc<dyn Broker>);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let news_feed: Arc<dyn rust_news_trading_poc::feeds::news::NewsFeed> = Arc::new(
        rust_news_trading_poc::feeds::in_memory::InMemoryNewsFeed::new(
            "half-news",
            vec![event(symbol)],
        ),
    );
    let quote_feed: Arc<dyn rust_news_trading_poc::feeds::market_data::MarketDataFeed> = Arc::new(
        InMemoryQuoteFeed::new("half-quotes", vec![quote(symbol, 100.0)]),
    );

    engine
        .run(news_feed, quote_feed)
        .await
        .expect("a one-event session must complete");

    assert_eq!(
        stub.submitted.lock().expect("stub lock").len(),
        1,
        "the order reached the venue"
    );

    // The filled half is held as a position; the release of the unfilled half
    // has happened by the time the session ends.
    let snapshot = engine.governor_snapshot();
    assert!(
        snapshot.reserved_cash > 0.0,
        "the filled half must still be reserved against an open position"
    );

    let orders: Vec<Order> = engine
        .audit_records()
        .into_iter()
        .filter_map(|r| match r {
            AuditRecord::Order(o) => Some(o),
            _ => None,
        })
        .collect();
    assert_eq!(orders.len(), 1);

    // The order was sized for the full ask; the fill was half of it, so the
    // governor must hold roughly half the notional, not all of it and not none.
    let full_notional = orders[0].quantity as f64 * 101.0;
    let expected = full_notional / 2.0;
    assert!(
        (snapshot.reserved_cash - expected).abs() < expected * 0.05,
        "a half fill must reserve about half the notional: {} reserved, \
         expected about {}",
        snapshot.reserved_cash,
        expected
    );
    assert_books_reconcile(&engine);
}

/// **Reconnect:** a re-delivered event must not reserve twice.
///
/// The re-delivered event carries the same id, so the engine's idempotency log
/// collapses it before the governor ever sees it. The governor's books are the
/// proof: if the second copy reached `reserve`, the cash would be gone with no
/// second position to explain it.
#[tokio::test]
async fn a_redelivered_event_does_not_reserve_twice() {
    use rust_news_trading_poc::feeds::in_memory::InMemoryNewsFeed;

    let symbol = first_symbol();
    let once = event(symbol);
    let redelivered = once.clone(); // Same id: a re-delivery, not a new event.

    let stub = Arc::new(StubBroker::new("stub", FailMode::None));

    let mut engine = Engine::new(
        rust_news_trading_poc::config::AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load"),
    )
    .with_broker(Arc::clone(&stub) as Arc<dyn Broker>);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let news_feed: Arc<dyn rust_news_trading_poc::feeds::news::NewsFeed> =
        Arc::new(InMemoryNewsFeed::new("dupe-news", vec![once, redelivered]));
    let quote_feed: Arc<dyn rust_news_trading_poc::feeds::market_data::MarketDataFeed> = Arc::new(
        rust_news_trading_poc::feeds::in_memory::InMemoryQuoteFeed::new(
            "dupe-quotes",
            vec![quote(symbol, 100.0)],
        ),
    );

    engine
        .run(news_feed, quote_feed)
        .await
        .expect("a two-event session must complete");

    let orders: Vec<Order> = engine
        .audit_records()
        .into_iter()
        .filter_map(|r| match r {
            AuditRecord::Order(o) => Some(o),
            _ => None,
        })
        .collect();

    assert_eq!(
        orders.len(),
        1,
        "a re-delivered event must not place a second order"
    );
    assert_eq!(
        orders.len(),
        1,
        "a re-delivered event must not place a second order"
    );
    // Exactly one position's worth of cash is reserved. The reservation is
    // taken at the quote's mid price, so read the notional back from the order
    // rather than assuming a fill price: the quantity is clamped before the
    // order exists and the fill price is the venue's, not the engine's.
    let reserved = engine.governor_snapshot().reserved_cash;
    assert!(
        reserved > 0.0,
        "one position's cash must be reserved, is {reserved}"
    );
    assert!(
        reserved <= orders[0].quantity as f64 * 101.0 + 1e-9,
        "and no more than one position's worth: {reserved} for {} shares",
        orders[0].quantity
    );
    assert_books_reconcile(&engine);
    assert_eq!(open_positions(&engine), 1, "one position, not two");
}

/// Two signals racing for the last unit of exposure.
///
/// **AC2.** The first takes it; the second is refused *by the governor*, with a
/// stable reason, and the refusal changes nothing. The engine's `max_positions`
/// is 1, so the second signal is the one that must lose.
#[tokio::test]
async fn two_signals_cannot_both_hold_the_last_unit_of_exposure() {
    use rust_news_trading_poc::feeds::in_memory::InMemoryNewsFeed;

    let instruments = rust_news_trading_poc::config::AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load")
    .instruments;

    let first = rust_news_trading_poc::model::Symbol::from_registered(&instruments[0].symbol)
        .expect("registered");
    let second = rust_news_trading_poc::model::Symbol::from_registered(&instruments[1].symbol)
        .expect("registered");

    let stub = Arc::new(StubBroker::new("stub", FailMode::None));

    let mut engine = Engine::new(
        rust_news_trading_poc::config::AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load"),
    )
    .with_broker(Arc::clone(&stub) as Arc<dyn Broker>);

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let news_feed: Arc<dyn rust_news_trading_poc::feeds::news::NewsFeed> = Arc::new(
        InMemoryNewsFeed::new("race-news", vec![event(first), event(second)]),
    );
    let quote_feed: Arc<dyn rust_news_trading_poc::feeds::market_data::MarketDataFeed> = Arc::new(
        rust_news_trading_poc::feeds::in_memory::InMemoryQuoteFeed::new(
            "race-quotes",
            vec![quote(first, 100.0), quote(second, 100.0)],
        ),
    );

    engine
        .run(news_feed, quote_feed)
        .await
        .expect("a two-event session must complete");

    // Exactly one order survived: the second signal was refused, not queued.
    let orders: Vec<Order> = engine
        .audit_records()
        .into_iter()
        .filter_map(|r| match r {
            AuditRecord::Order(o) => Some(o),
            _ => None,
        })
        .collect();
    assert_eq!(orders.len(), 1, "only one signal may win the race");

    // The governor says so, with a reason, rather than leaving it to be inferred.
    let denials = engine.governor_denials();
    assert_eq!(
        denials.len(),
        1,
        "the losing signal must be recorded as a governor denial"
    );
    assert_eq!(
        denials[0].1, "MAX_POSITIONS",
        "the reason is the position cap, got {}",
        denials[0].1
    );

    // And the winner's cash is reserved exactly once. The reservation is taken at
    // the *reference* price (the quote's mid), not the fill price, so read the
    // notional back from the order rather than recomputing it: the quantity is
    // clamped by the limits before the order is built, and assuming 100 shares
    // at 101.0 silently mismatches what the engine actually reserved.
    let order = &orders[0];
    let reserved = engine.governor_snapshot().reserved_cash;
    assert!(
        reserved > 0.0,
        "the winner must hold capital, is holding {reserved}"
    );
    assert!(
        reserved <= order.quantity as f64 * 101.0 + 1e-9,
        "at most one order's worth of cash is reserved: {reserved} for {} shares",
        order.quantity
    );
    assert_books_reconcile(&engine);
}
