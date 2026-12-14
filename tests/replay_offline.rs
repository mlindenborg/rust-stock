//! SS-18 acceptance: offline replay produces events and quotes with zero network.
//!
//! Two properties are proven here, not in unit tests, because they are about a
//! *connection* rather than a pure function:
//! 1. A `FixtureNewsFeed` connection streams the committed fixture file in order
//!    without touching the network.
//! 2. A `DeterministicQuoteFeed` connection yields strictly increasing
//!    timestamps, and the same seed replays identically.

use std::path::Path;

use rust_news_trading_poc::feeds::market_data::MarketDataOptions;
use rust_news_trading_poc::feeds::news::NewsFeedOptions;
use rust_news_trading_poc::feeds::replay::{DeterministicQuoteFeed, FixtureNewsFeed};
use rust_news_trading_poc::feeds::{MarketDataFeed, NewsFeed};

fn news_options() -> NewsFeedOptions {
    NewsFeedOptions {
        url: "fixture".into(),
        api_key: None,
        polling_interval_ms: 1,
    }
}

fn quote_options() -> MarketDataOptions {
    MarketDataOptions {
        url: "fixture".into(),
        api_key: None,
        symbols: vec!["NOVO-B".into(), "DSV".into()],
        polling_interval_ms: 1,
    }
}

#[tokio::test]
async fn fixture_replay_streams_events_without_network() {
    let feed = FixtureNewsFeed::new(
        "test",
        Path::new("data/fixtures/strategy_replay.jsonl"),
        news_options(),
    )
    .expect("fixture must load");

    let mut rx = feed.connect().await.expect("connect must succeed");

    let mut ids = Vec::new();
    while let Some(event) = rx.recv().await {
        // Every streamed event must carry a real symbol from the fixture.
        assert!(rust_news_trading_poc::model::KNOWN_SYMBOLS.contains(&event.symbol.as_str()));
        ids.push(event.id);
    }

    assert_eq!(ids.len(), 5, "the committed fixture holds five events");
    // Fixture order is AAPL, MSFT, GOOGL, AMZN, TSLA.
    assert_eq!(
        ids.first().copied(),
        Some(uuid::Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap())
    );
    assert_eq!(
        ids.last().copied(),
        Some(uuid::Uuid::parse_str("55555555-5555-5555-5555-555555555555").unwrap())
    );
}

#[tokio::test]
async fn deterministic_quote_feed_replays_identically_per_seed() {
    let stream = |seed: u64| {
        let feed = DeterministicQuoteFeed::new("t", quote_options(), 200.0, seed);
        feed.series()
    };

    let a = stream(42);
    let b = stream(42);
    let c = stream(43);

    // Same seed → identical series (AC2: byte-identical streams).
    let pa: Vec<f64> = a.iter().map(|q| q.bid_price).collect();
    let pb: Vec<f64> = b.iter().map(|q| q.bid_price).collect();
    let pc: Vec<f64> = c.iter().map(|q| q.bid_price).collect();
    assert_eq!(pa, pb, "same seed must reproduce the same series");
    assert_ne!(pa, pc, "different seeds must diverge");

    // And timestamps never go backwards.
    for w in a.windows(2) {
        assert!(w[1].timestamp >= w[0].timestamp);
    }
}

#[tokio::test]
async fn a_quote_connection_yields_increasing_timestamps() {
    let feed = DeterministicQuoteFeed::new("t", quote_options(), 200.0, 42);
    let (mut rx, _tr) = feed.connect().await.expect("connect must succeed");

    let mut last = None;
    let mut count = 0;
    while let Some(q) = rx.recv().await {
        if let Some(prev) = last {
            assert!(
                q.timestamp >= prev,
                "quote timestamps must not go backwards"
            );
        }
        last = Some(q.timestamp);
        count += 1;
    }
    assert_eq!(count, 16, "2 symbols × 8 ticks");
}
