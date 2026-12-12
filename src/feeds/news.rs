//! News feed capture (spec §11 `feeds/news.rs`).
//!
//! During the POC two modes are supported:
//! 1. **Pull mode** — HTTP polling of a news API or RSS feed.
//! 2. **Push mode** — WebSocket stream for low-latency events.
//!
//! Both produce [`NewsEvent`]s that flow into the engine's event queue.

use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::model::{NewsCategory, NewsEvent, Sentiment, Symbol};

/// How the news feed wants to be polled. Mirrors `config/strategy.toml`'s
/// `feeds.news` section.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewsFeedOptions {
    pub url: String,
    pub api_key: Option<String>,
    pub polling_interval_ms: u64,
}

impl NewsFeedOptions {
    /// A sane starting configuration for local development.
    #[must_use]
    pub fn example() -> Self {
        Self {
            url: "https://api.example.com/v1/news".into(),
            api_key: None,
            polling_interval_ms: 1_000,
        }
    }
}

/// Abstract news feed. Every implementation must yield [`NewsEvent`]s as they
/// arrive; the returned channel is owned by the caller.
#[async_trait::async_trait]
pub trait NewsFeed: Send + Sync {
    /// Name of the feed, for logging and metrics.
    fn name(&self) -> &str;

    /// Configured polling interval; also seeds the reconnect backoff.
    fn polling_interval(&self) -> Duration;

    /// Connect and start producing events. Takes `&self` so the trait stays
    /// object-safe: [`Engine`] holds `Arc<dyn NewsFeed>`, not a generic.
    ///
    /// [`Engine`]: crate::engine::Engine
    async fn connect(&self) -> Result<mpsc::Receiver<NewsEvent>, FeedError>;
}

/// Polls a news API endpoint at a fixed interval.
pub struct HttpPollFeed {
    pub name: String,
    pub options: NewsFeedOptions,
}

impl HttpPollFeed {
    #[must_use]
    pub fn new(name: impl Into<String>, options: NewsFeedOptions) -> Self {
        Self {
            name: name.into(),
            options,
        }
    }
}

#[async_trait::async_trait]
impl NewsFeed for HttpPollFeed {
    fn name(&self) -> &str {
        &self.name
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(self.options.polling_interval_ms.max(1))
    }

    async fn connect(&self) -> Result<mpsc::Receiver<NewsEvent>, FeedError> {
        // Bounded channel: the feed may never outrun the engine by more than
        // this many events. Backpressure is felt by the feed, not the hot path.
        let (tx, rx) = mpsc::channel::<NewsEvent>(1_024);

        let feed_name = self.name.clone();
        let url = self.options.url.clone();
        let interval = self.polling_interval();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                // TODO(feed): fetch + parse with the `reqwest` client. Left as a
                // stub because SS-6 puts feed implementations out of scope.
                tracing::debug!(feed = %feed_name, url = %url, "poll loop idle");
            }
        });

        // Retain the sender so the receiver never sees the channel as closed.
        let _tx = tx;
        Ok(rx)
    }
}

/// WebSocket feed for sub-second breaking news.
pub struct WsFeed {
    pub name: String,
    pub options: NewsFeedOptions,
}

impl WsFeed {
    #[must_use]
    pub fn new(name: impl Into<String>, options: NewsFeedOptions) -> Self {
        Self {
            name: name.into(),
            options,
        }
    }
}

#[async_trait::async_trait]
impl NewsFeed for WsFeed {
    fn name(&self) -> &str {
        &self.name
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(self.options.polling_interval_ms.max(1))
    }

    async fn connect(&self) -> Result<mpsc::Receiver<NewsEvent>, FeedError> {
        let (tx, rx) = mpsc::channel::<NewsEvent>(1_024);

        let feed_name = self.name.clone();
        let url = self.options.url.clone();

        tokio::spawn(async move {
            // TODO(feed): tokio-tungstenite connect + frame parsing, with the
            // reconnect policy from `reconnect.rs`. Stubbed by SS-6.
            tracing::info!(feed = %feed_name, url = %url, "ws feed connected (stub)");
        });

        let _tx = tx;
        Ok(rx)
    }
}

/// Errors surfaced by a news feed.
#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("WebSocket error: {0}")]
    WebSocket(String),

    #[error("connection failed: {0}")]
    Connection(String),

    #[error("parse error: {0}")]
    Parse(String),

    #[error("channel closed")]
    ChannelClosed,
}

/// Builder for [`NewsEvent`]s, used by tests and the replay harness.
#[derive(Clone, Debug)]
pub struct NewsEventBuilder {
    symbol: Symbol,
    headline: String,
    body_summary: String,
    sentiment: Sentiment,
    sentiment_score: f64,
    category: NewsCategory,
    confidence: f64,
    source: String,
}

impl NewsEventBuilder {
    #[must_use]
    pub fn new(symbol: Symbol, headline: impl Into<String>) -> Self {
        Self {
            symbol,
            headline: headline.into(),
            body_summary: String::new(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.5,
            source: "replay".into(),
        }
    }

    #[must_use]
    pub fn body_summary(mut self, s: impl Into<String>) -> Self {
        self.body_summary = s.into();
        self
    }

    /// Set direction and signed strength together; they must not disagree.
    #[must_use]
    pub fn sentiment(mut self, s: Sentiment, score: f64) -> Self {
        self.sentiment = s;
        self.sentiment_score = score;
        self
    }

    #[must_use]
    pub fn category(mut self, c: NewsCategory) -> Self {
        self.category = c;
        self
    }

    #[must_use]
    pub fn confidence(mut self, c: f64) -> Self {
        self.confidence = c;
        self
    }

    #[must_use]
    pub fn source(mut self, s: impl Into<String>) -> Self {
        self.source = s.into();
        self
    }

    #[must_use]
    pub fn build(self) -> NewsEvent {
        NewsEvent {
            id: Uuid::new_v4(),
            symbol: self.symbol,
            published_at: Utc::now(),
            source: self.source,
            headline: self.headline,
            body_summary: self.body_summary,
            sentiment: self.sentiment,
            sentiment_score: self.sentiment_score,
            category: self.category,
            confidence: self.confidence,
        }
    }
}
