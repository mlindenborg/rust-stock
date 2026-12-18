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
            // Bounded dedup window: the provider ids seen recently. A set that
            // grows forever is a slow memory leak in a long-running process, so
            // it keeps a fixed number of the most recent ids.
            let mut seen_ids = SeenIds::new(DEDUP_WINDOW);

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

                // Parse per article. A bad article costs that article only; the
                // rest of the poll is still delivered.
                let parsed = parse_news_response(api_response);
                if !parsed.failures.is_empty() {
                    tracing::warn!(
                        feed = %feed_name,
                        seen = parsed.articles_seen(),
                        failed = parsed.failures.len(),
                        "some news articles were rejected"
                    );
                }

                // Dedup on the event id, which is derived deterministically from
                // the provider id, so the same article always maps to the same
                // event. A bounded set of the most recent ids: a provider that
                // re-sends an old article is caught, and the set cannot grow
                // without limit.
                let mut new_events = Vec::with_capacity(parsed.events.len());
                for event in parsed.events {
                    if seen_ids.insert(event.id) {
                        new_events.push(event);
                    }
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

/// Errors surfaced by a news feed.
///
/// `WsFeed` was removed in the 2026-12-13 codebase audit: its `connect` logged
/// "ws feed connected (stub)", dropped its sender and returned a channel that
/// could never receive anything. It was a fake that satisfied the trait. When
/// SS-6's WebSocket work lands, it comes back with tokio-tungstenite declared
/// in `Cargo.toml` and a test that an event actually arrives.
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
pub struct NewsApiResponse {
    articles: Vec<NewsApiArticle>,
}

#[derive(Debug, Deserialize)]
pub struct NewsApiArticle {
    id: String,
    title: String,
    summary: Option<String>,
    #[serde(with = "chrono::serde::ts_milliseconds")]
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
/// One article that could not be turned into a [`NewsEvent`], and why.
///
/// Returned beside the events rather than aborting the batch: one bad article
/// must cost that article, not the others in the same poll.
#[derive(Clone, Debug)]
pub struct ArticleParseFailure {
    /// The provider's id for the failed article.
    pub provider_id: String,
    /// Why it was rejected.
    pub reason: String,
}

/// The outcome of parsing one news response.
#[derive(Clone, Debug, Default)]
pub struct ParsedNews {
    /// Articles that became events.
    pub events: Vec<NewsEvent>,
    /// Articles that were rejected, with reasons.
    pub failures: Vec<ArticleParseFailure>,
}

impl ParsedNews {
    /// Total articles seen, so a caller can report a success ratio.
    #[must_use]
    pub fn articles_seen(&self) -> usize {
        self.events.len() + self.failures.len()
    }
}

/// How many provider ids the news feed remembers for deduplication.
///
/// Large enough that a provider re-sending an article from earlier in the same
/// session is still caught, small enough that the set never grows without
/// limit in a process that runs for days.
const DEDUP_WINDOW: usize = 4_096;

/// A bounded set of recently seen ids, oldest evicted first.
///
/// A `HashSet` alone would grow for the lifetime of the process, so the set is
/// backed by a `VecDeque` that evicts once it passes [`DEDUP_WINDOW`].
#[derive(Debug)]
pub struct SeenIds {
    seen: std::collections::HashSet<uuid::Uuid>,
    order: std::collections::VecDeque<uuid::Uuid>,
    capacity: usize,
}

impl SeenIds {
    /// Create a bounded set holding at most `capacity` ids.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            seen: std::collections::HashSet::with_capacity(capacity),
            order: std::collections::VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    /// Record `id`, returning `true` if it was not already present.
    pub fn insert(&mut self, id: uuid::Uuid) -> bool {
        if !self.seen.insert(id) {
            return false;
        }
        self.order.push_back(id);
        while self.order.len() > self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        true
    }

    /// How many ids are currently remembered.
    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Whether the set is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}
/// The stable event id for a provider article.
///
/// A deterministic id is what makes deduplication work: the same article always
/// maps to the same event, so a re-poll cannot double-emit it. Most providers do
/// not use UUID ids, so parsing theirs and falling back to a random UUID both
/// fail. FNV-1a over fixed-width bytes rather than UUIDv5, which would drag in a
/// SHA-1 dependency for one hash.
#[must_use]
pub fn article_event_id(source: &str, provider_id: &str) -> Uuid {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{source}/{provider_id}").as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Uuid::from_u128(u128::from(hash))
}
/// Parse the provider's JSON response into events, per article.
///
/// This is the single place where the provider's schema is mapped to our domain
/// types. Change this function when integrating a new provider.
///
/// Every article is parsed independently: a bad symbol or sentiment costs that
/// article only. Returns the events and the failures so the caller can count and
/// log them rather than losing the batch.
#[must_use]
pub fn parse_news_response(response: NewsApiResponse) -> ParsedNews {
    let mut parsed = ParsedNews::default();

    for article in response.articles {
        let provider_id = article.id.clone();

        let symbol = match article.symbol.parse() {
            Ok(symbol) => symbol,
            Err(e) => {
                parsed.failures.push(ArticleParseFailure {
                    provider_id,
                    reason: format!("unknown symbol: {e}"),
                });
                continue;
            }
        };

        let sentiment = match article.sentiment.to_ascii_lowercase().as_str() {
            "positive" => Sentiment::Positive,
            "negative" => Sentiment::Negative,
            "neutral" => Sentiment::Neutral,
            other => {
                parsed.failures.push(ArticleParseFailure {
                    provider_id,
                    reason: format!("unknown sentiment '{other}'"),
                });
                continue;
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

        parsed.events.push(NewsEvent {
            id: article_event_id(&article.source, &article.id),
            symbol,
            published_at: article.published_at,
            source: article.source,
            headline: article.title,
            body_summary: article.summary.unwrap_or_default(),
            sentiment,
            sentiment_score: article.sentiment_score.clamp(-1.0, 1.0),
            category,
            confidence: article.confidence.clamp(0.0, 1.0),
            // Real feed data, never sandbox-injected. SS-40 reads this flag to
            // exclude synthetic rows from training, KPI and promotion surfaces, so
            // the default is the honest one: an event is real until tagged.
            synthetic: false,
        });
    }

    parsed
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
            // Real feed data, never sandbox-injected. SS-40 reads this flag to
            // exclude synthetic rows from training, KPI and promotion surfaces, so
            // the default is the honest one: an event is real until tagged.
            synthetic: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn article(id: &str, symbol: &str, sentiment: &str) -> NewsApiArticle {
        NewsApiArticle {
            id: id.into(),
            title: format!("headline {id}"),
            summary: None,
            published_at: DateTime::parse_from_rfc3339("2026-06-01T10:00:00.000Z")
                .unwrap()
                .with_timezone(&Utc),
            source: "test-source".into(),
            symbol: symbol.into(),
            sentiment: sentiment.into(),
            sentiment_score: 0.8,
            category: "earnings".into(),
            confidence: 0.9,
        }
    }
    fn response(articles: Vec<NewsApiArticle>) -> NewsApiResponse {
        NewsApiResponse { articles }
    }
    /// P0-5: one bad article must cost that article, not the batch.
    #[test]
    fn one_bad_article_does_not_discard_the_batch() {
        let parsed = parse_news_response(response(vec![
            article("a1", "NOVO-B", "positive"),
            article("a2", "NOTATICKER", "positive"),
            article("a3", "DSV", "sideways"),
            article("a4", "VWS", "negative"),
            article("a5", "ORSTED", "positive"),
        ]));

        assert_eq!(parsed.events.len(), 3, "three good articles survive");
        assert_eq!(parsed.failures.len(), 2, "two bad articles are counted");
        assert_eq!(parsed.articles_seen(), 5);
        assert!(parsed.failures[0].reason.contains("unknown symbol"));
        assert!(parsed.failures[1].reason.contains("unknown sentiment"));
    }

    /// P0-6: the event id is derived from the provider id, so the same article
    /// always maps to the same event and a re-poll cannot double-emit it.
    #[test]
    fn the_event_id_is_deterministic_for_a_provider_article() {
        let first = article_event_id("test-source", "abc123");
        let second = article_event_id("test-source", "abc123");
        assert_eq!(first, second);
        assert_ne!(first, article_event_id("test-source", "xyz789"));
        assert_ne!(first, article_event_id("other-source", "abc123"));
    }

    /// P0-6: the dedup window is bounded, so it cannot grow without limit.
    #[test]
    fn the_dedup_window_is_bounded() {
        let mut seen = SeenIds::new(3);
        for i in 0..10u8 {
            seen.insert(uuid::Uuid::from_u128(u128::from(i)));
        }

        assert_eq!(seen.len(), 3, "only the last three ids are remembered");
        assert!(seen.insert(uuid::Uuid::from_u128(0)));
        assert!(!seen.insert(uuid::Uuid::from_u128(9)));
    }

    /// P0-3: millisecond-precision provider timestamps round-trip exactly.
    #[test]
    fn millisecond_timestamps_round_trip_exactly() {
        let json = r#"{"articles":[{"id":"a1","title":"t","summary":null,
            "published_at":1751442000000,"source":"s","symbol":"NOVO-B",
            "sentiment":"positive","sentiment_score":0.8,"category":"earnings",
            "confidence":0.9}]}"#;

        let response: NewsApiResponse = serde_json::from_str(json).expect("parses");
        let parsed = parse_news_response(response);

        assert_eq!(parsed.events.len(), 1);
        assert_eq!(
            parsed.events[0].published_at.timestamp_millis(),
            1_751_442_000_000
        );
    }
}
