//! Feed capture (spec §11): news and market data, plus the reconnect policy both
//! transports share.

pub mod market_data;
pub mod news;
pub mod reconnect;

pub use market_data::{
    HttpQuoteFeed, InMemoryQuoteProvider, MarketDataFeed, MarketDataOptions, QuoteFeedError,
};
pub use news::{FeedError, HttpPollFeed, NewsEventBuilder, NewsFeed, NewsFeedOptions, WsFeed};
pub use reconnect::ReconnectPolicy;
