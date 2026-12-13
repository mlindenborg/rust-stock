//! News feed capture (spec §11 `feeds/news.rs`).
//!
//! During the POC two modes are supported:
//! 1. **Pull mode** — HTTP polling of a news API or RSS feed.
//! 2. **Push mode** — WebSocket stream for low-latency events.
//!
//! Both produce [`NewsEvent`]s that flow into the engine's event queue.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Client;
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
    client: Client,
}

impl HttpPollFeed {
    #[must_use]
    pub fn new(name: impl Into<String>, options: NewsFeedOptions) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        Self {
            name: name.into(),
            options,
            client,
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
        let api_key = self.options.api_key.clone();
        let interval = self.polling_interval();
        let client = self.client.clone();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            let mut last_seen_id: Option<String> = None;

            loop {
                ticker.tick().await;

                // Build request with optional API key
                let mut request = client.get(&url);
                if let Some(key) = &api_key {
                    request = request.header("Authorization", format!("Bearer {}", key));
                }

                // Fetch with timeout
                let response = match request.send().await {
                    Ok(resp) => resp,
                    Err(e) => {
                        tracing::warn!(feed = %feed_name, error = %e, "news feed request failed");
                        continue;
                    }
                };

                // Check status
                if !response.status().is_success() {
                    tracing::warn!(
                        feed = %feed_name,
                        status = %response.status(),
                        "news feed returned non-success status"
                    );
                    continue;
                }

                // Parse JSON
                let api_response: NewsApiResponse = match response.json().await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(feed = %feed_name, error = %e, "failed to parse news response");
                        continue;
                    }
                };

                // Convert to domain events
                let events = match parse_news_response(api_response) {
                    Ok(e) => e,
                    Err(e) => {
                        tracing::warn!(feed = %feed_name, error = %e, "failed to parse news articles");
                        continue;
                    }
                };

                // Filter out already-seen events (simple dedup by ID)
                let new_events: Vec<_> = events
                    .into_iter()
                    .filter(|e| {
                        if let Some(last) = &last_seen_id {
                            e.id.to_string() != *last
                        } else {
                            true
                        }
                    })
                    .collect();

                if let Some(last) = new_events.last() {
                    last_seen_id = Some(last.id.to_string());
                }

                // Send events with telemetry
                for event in new_events {
                    // Record feed latency (provider timestamp -> local receive)
                    let received_wall = crate::clock::wall_now_ms();
                    let provider_ms = event.published_at.timestamp_millis();
                    let age_ms = received_wall.saturating_sub(provider_ms);
                    if age_ms >= 0 {
                        // Note: In the actual engine, this would be recorded via MetricRegistry.
                        // Here we log it for visibility.
                        tracing::trace!(
                            feed = %feed_name,
                            event_id = %event.id,
                            age_ms = age_ms,
                            "news event received"
                        );
                    }

                    // Send to engine (bounded channel applies backpressure)
                    if tx.send(event).await.is_err() {
                        tracing::info!(feed = %feed_name, "engine channel closed, stopping feed");
                        return;
                    }
                }
            }
        });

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

/// Generic news API response structures. Adapt these to match the actual
/// provider's API schema. The POC assumes a JSON array of articles with
/// the fields below; adjust `parse_news_response` if the provider uses
/// a different envelope (e.g., {"articles": [...]}).
#[derive(Debug, Deserialize)]
struct NewsApiResponse {
    articles: Vec<NewsApiArticle>,
}

#[derive(Debug, Deserialize)]
struct NewsApiArticle {
    id: String,
    title: String,
    summary: Option<String>,
    #[serde(with = "chrono::serde::ts_seconds")]
    published_at: DateTime<Utc>,
    source: String,
    symbol: String,
    sentiment: String,    // "positive" | "negative" | "neutral"
    sentiment_score: f64, // -1.0 .. 1.0
    category: String,     // "earnings", "guidance", etc.
    confidence: f64,      // 0.0 .. 1.0
}

/// Parse the provider's JSON response into [`NewsEvent`]s.
///
/// This is the single place where the provider's schema is mapped to our
/// domain types. Change this function when integrating a new provider.
fn parse_news_response(response: NewsApiResponse) -> Result<Vec<NewsEvent>, FeedError> {
    let mut events = Vec::new();
    for article in response.articles {
        let symbol = article
            .symbol
            .parse()
            .map_err(|e| FeedError::Parse(format!("unknown symbol {}: {}", article.symbol, e)))?;

        let sentiment = match article.sentiment.to_ascii_lowercase().as_str() {
            "positive" => Sentiment::Positive,
            "negative" => Sentiment::Negative,
            "neutral" => Sentiment::Neutral,
            other => {
                return Err(FeedError::Parse(format!(
                    "unknown sentiment '{}' in article {}",
                    other, article.id
                )));
            }
        };

        let category = match article.category.to_ascii_lowercase().as_str() {
            "earnings" => NewsCategory::Earnings,
            "guidance" => NewsCategory::Guidance,
            "merger" | "acquisition" | "merger_acquisition" => NewsCategory::MergerAcquisition,
            "product" | "product_launch" => NewsCategory::ProductLaunch,
            "regulatory" => NewsCategory::Regulatory,
            "macro" => NewsCategory::Macro,
            "analyst" | "analyst_rating" => NewsCategory::AnalystRating,
            _ => NewsCategory::Other,
        };

        events.push(NewsEvent {
            id: Uuid::parse_str(&article.id).unwrap_or_else(|_| Uuid::new_v4()),
            symbol,
            published_at: article.published_at,
            source: article.source,
            headline: article.title,
            body_summary: article.summary.unwrap_or_default(),
            sentiment,
            sentiment_score: article.sentiment_score.clamp(-1.0, 1.0),
            category,
            confidence: article.confidence.clamp(0.0, 1.0),
        });
    }
    Ok(events)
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
