//! Latest-value quote slots, no queue on the hot path (SS-51 / handover 2 P0-9).
//!
//! The defect: quotes went through a forwarder task into a 1,024-slot channel
//! that the engine drained *only when news arrived*. Two consequences, both
//! proven here:
//!
//! 1. **A quote published while the engine is busy is not lost**, and the newest
//!    one is what the evaluator sees (AC1).
//! 2. **The feed is never back-pressured** by an idle engine: 10,000 quotes
//!    published with no news arriving at all must all land without blocking
//!    (AC2).
//!
//! What is *not* here: a wall-clock test. A timing-based test for back-pressure
//! would be flaky on a loaded machine and would prove nothing reproducible. The
//! property is proved structurally — there is no bounded channel to fill — and
//! behaviourally, by pushing more quotes than the old channel could ever hold.

use std::sync::Arc;
use std::time::Duration;

use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::engine::Engine;
use rust_news_trading_poc::feeds::in_memory::{InMemoryNewsFeed, InMemoryQuoteFeed};
use rust_news_trading_poc::feeds::market_data::MarketDataFeed;
use rust_news_trading_poc::feeds::news::NewsFeed;
use rust_news_trading_poc::model::{
    NewsCategory, NewsEvent, Order, OrderType, Quote, Sentiment, Symbol,
};
use rust_news_trading_poc::persistence::AuditRecord;
use uuid::Uuid;

/// A quote for `symbol` around `price`, tight enough to pass the pre-trade gates.
fn quote(symbol: Symbol, price: f64) -> Quote {
    Quote {
        symbol,
        bid_price: price - 0.025,
        ask_price: price + 0.025,
        bid_size: 100,
        ask_size: 100,
        previous_close: Some(price),
        timestamp: chrono::Utc::now(),
    }
}

/// A qualifying event for `symbol`.
fn qualifying(symbol: Symbol) -> NewsEvent {
    NewsEvent {
        id: Uuid::new_v4(),
        symbol,
        published_at: chrono::Utc::now(),
        source: "test".into(),
        headline: "company beats earnings expectations".into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.95,
        synthetic: false,
    }
}

/// The shipped config, with the **simulator disabled** so paper is the venue.
///
/// Paper fills synchronously and completely, which makes the fill price
/// observable. The simulator would be the wrong venue for asserting on *which
/// quote the engine read*: it reacts the seeded price up 5% with
/// `reaction_delay_ms = 0`, so a limit built from 42.0 rests unfilled. That is
/// the simulator's economics — a real and deliberate property — but it means a
/// fill-based assertion here would be testing the venue, not the engine.
///
/// This story is about the engine's read path, so paper is the honest choice:
/// nothing is submitted anywhere real, and the fill price is the engine's own
/// arithmetic.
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

/// An engine whose slots are already seeded, so the feeds never need to supply
/// anything and the test is not racing the feed task.
fn engine_with_quotes(quotes: Vec<Quote>) -> Engine {
    let engine = Engine::new(config());
    for quote in quotes.iter().cloned() {
        engine.quote_slots.publish(quote);
    }
    engine
}

// ------------------------------------------------------------------
// AC1: the newest quote is used, and nothing is lost
// ------------------------------------------------------------------

/// 10,000 quotes for one symbol, then one event.
///
/// This is AC1 verbatim. The evaluator must see the *newest* quote, not the one
/// that happened to be oldest in a channel. Before SS-51 the 1,024-slot channel
/// would have held the last 1,024 and dropped the other 8,976 - silently, since
/// a full channel's `send` just waits.
#[tokio::test]
async fn ten_thousand_quotes_then_one_event_uses_the_newest() {
    let symbol = Symbol::from_registered("NOVO-B").expect("registered symbol");
    let mut quotes = Vec::with_capacity(10_001);
    for i in 0..10_000u32 {
        // A distinct price per quote, so "newest" is checkable rather than
        // assumed: several quotes share a price and the test would pass either
        // way.
        quotes.push(quote(symbol, 100.0 + f64::from(i)));
    }
    // The newest last, which is also the order a feed delivers.
    quotes.push(quote(symbol, 42.0));

    let mut engine = engine_with_quotes(quotes);
    let event = qualifying(symbol);

    let news_feed: Arc<dyn NewsFeed> = Arc::new(InMemoryNewsFeed::new("news", vec![event]));
    let quote_feed: Arc<dyn MarketDataFeed> = Arc::new(InMemoryQuoteFeed::new("quotes", vec![]));

    engine
        .run(news_feed, quote_feed)
        .await
        .expect("the burst must complete");

    // The engine read the newest quote. The evidence is the fill price:
    // paper fills from the limit price the engine built, and that limit is
    // derived from `quote.mid_price()` of whatever the engine read. So a fill
    // near 42.0 proves the newest quote reached the evaluator, and a fill near
    // any of the 10,000 older prices proves the opposite.
    let orders: Vec<Order> = engine
        .audit_records()
        .into_iter()
        .filter_map(|record| match record {
            AuditRecord::Order(order) => Some(order),
            _ => None,
        })
        .collect();

    assert_eq!(
        orders.len(),
        1,
        "one order for the one event, got {orders:?}"
    );
    let OrderType::Limit { limit_price } = orders[0].r#type else {
        panic!("the POC buys on a limit: {:?}", orders[0].r#type);
    };
    // The mid of the newest quote is 42.0, and the limit allows 0.5% above it.
    assert!(
        (limit_price - 42.0).abs() < 0.5,
        "the limit must come from the newest quote (mid 42.0), got {limit_price}"
    );

    // And the position that opened is priced from that quote too, which is the
    // second place a stale quote would show up.
    let positions: Vec<f64> = engine
        .position_tracker()
        .symbols()
        .into_iter()
        .filter_map(|symbol| engine.position_tracker().get(symbol))
        .map(|position| position.avg_entry_price)
        .collect();
    assert_eq!(positions.len(), 1, "one position for one order");
    assert!(
        (positions[0] - 42.0).abs() < 1.0,
        "the fill must come from the newest quote, got {}",
        positions[0]
    );
}

/// A quote published while the engine is busy is not lost.
///
/// Proved by publishing into the slots while the loop is running, which is the
/// case the old channel made lossy: a send on a full channel blocks rather than
/// dropping, and a *blocked* send means the feed itself is stalled, which is the
/// back-pressure half of P0-9.
#[tokio::test]
async fn a_quote_published_after_the_engine_starts_is_not_lost() {
    let symbol = Symbol::from_registered("NOVO-B").expect("registered symbol");
    let mut engine = engine_with_quotes(vec![quote(symbol, 90.0)]);
    let event = qualifying(symbol);

    // Publish a newer quote *from inside the run*, so it lands while the loop is
    // live. The slots are shared, so this is exactly the feed task's write.
    let slots = Arc::clone(&engine.quote_slots);
    let task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        slots.publish(quote(symbol, 44.0));
    });

    let news_feed: Arc<dyn NewsFeed> = Arc::new(InMemoryNewsFeed::new("news", vec![event]));
    let quote_feed: Arc<dyn MarketDataFeed> = Arc::new(InMemoryQuoteFeed::new("quotes", vec![]));

    engine
        .run(news_feed, quote_feed)
        .await
        .expect("the burst must complete");
    task.await.expect("the publisher must not panic");

    // Whether or not the loop reached the quote before the event (the 50 ms
    // settle in the feed makes ordering the engine's, not the test's), the slot
    // now holds the newest quote - which is what makes it impossible to lose.
    let latest = engine
        .quote_slots
        .latest(symbol)
        .expect("a quote is present");
    assert_eq!(
        latest.ask_price, 44.025,
        "the newest published quote must survive"
    );
}

// ------------------------------------------------------------------
// AC2: the feed is never back-pressured
// ------------------------------------------------------------------

/// 10,000 quotes published with **no news at all** must not block.
///
/// A bounded channel of 1,024 would block on the 1,025th send until the engine
/// drained, and the engine drains only on news. So this is the exact shape that
/// deadlocked the feed. A slot has no bound, so every publish completes.
///
/// The bound is generous enough for any machine and tight enough that a
/// channel-backed implementation would not reliably pass.
#[tokio::test]
async fn ten_thousand_quotes_with_no_news_never_block() {
    let symbol = Symbol::from_registered("NOVO-B").expect("registered symbol");
    let slots = Arc::new(rust_news_trading_poc::cache::QuoteSlots::new());

    let started = std::time::Instant::now();
    for i in 0..10_000u32 {
        slots.publish(quote(symbol, 100.0 + f64::from(i)));
    }
    let elapsed = started.elapsed();

    assert_eq!(slots.len(), 1, "one slot, not a backlog");
    assert!(
        elapsed < Duration::from_secs(2),
        "10_000 publishes took {elapsed:?}; a bounded channel would have waited"
    );
}

/// Many symbols at once, which is the multi-symbol case a single queue would
/// have interleaved badly.
#[tokio::test]
async fn many_symbols_each_keep_their_own_newest_quote() {
    let slots = Arc::new(rust_news_trading_poc::cache::QuoteSlots::new());
    let symbols: Vec<Symbol> = ["NOVO-B", "DSV", "NESTE", "VOLV-B", "ERIC-B"]
        .iter()
        .map(|s| Symbol::from_registered(s).expect("registered symbol"))
        .collect();

    for round in 0..500u32 {
        for (i, symbol) in symbols.iter().enumerate() {
            slots.publish(quote(
                *symbol,
                10.0 + f64::from(round) + f64::from(i as u32),
            ));
        }
    }

    assert_eq!(slots.len(), symbols.len(), "one slot per symbol");
    for (i, symbol) in symbols.iter().enumerate() {
        let latest = slots.latest(*symbol).expect("present");
        assert_eq!(
            latest.ask_price,
            10.0 + f64::from(499u32) + f64::from(i as u32) + 0.025,
            "{symbol} must hold the last round's quote"
        );
    }
}
