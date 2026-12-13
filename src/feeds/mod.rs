//! Feed capture (spec §11): news and market data.
//!
//! `reconnect` was removed in the 2026-12-13 codebase audit: `ReconnectPolicy`
//! had no production caller, and the two doc comments promising it "seeds the
//! reconnect backoff" described a wiring that did not exist. Implement the
//! backoff in the feed that needs it, with the test for it.

pub mod market_data;
pub mod news;

pub use market_data::{
    HttpQuoteFeed, InMemoryQuoteProvider, MarketDataFeed, MarketDataOptions, QuoteFeedError,
};
pub use news::{FeedError, HttpPollFeed, NewsEventBuilder, NewsFeed, NewsFeedOptions};
