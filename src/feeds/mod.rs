//! Feed capture (spec §11): news and market data.
//!
//! `reconnect` was removed in the 2026-12-13 codebase audit: `ReconnectPolicy`
//! had no production caller, and the two doc comments promising it "seeds the
//! reconnect backoff" described a wiring that did not exist. Implement the
//! backoff in the feed that needs it, with the test for it.
//!
//! `replay` (SS-18) adds the offline fixture-driven feeds, so a run needs no
//! network at all.

pub mod envelope;
pub mod in_memory;
pub mod market_data;
pub mod news;
pub mod push;
pub mod replay;

pub use envelope::{Received, ReceivedNews, ReceivedQuote};
pub use in_memory::{InMemoryNewsFeed, InMemoryQuoteFeed};
pub use market_data::{
    HttpQuoteFeed, InMemoryQuoteProvider, MarketDataFeed, MarketDataOptions, QuoteFeedError,
};
pub use news::{FeedError, HttpPollFeed, NewsEventBuilder, NewsFeed, NewsFeedOptions};
pub use replay::{DeterministicQuoteFeed, FixtureNewsFeed};
