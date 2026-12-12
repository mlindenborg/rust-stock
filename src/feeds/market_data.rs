//! Market-data feed capture (spec §11 `feeds/market_data.rs`).
//!
//! Provides real-time or near-real-time quotes and prints. Two transports are
//! supported during the POC: HTTP polling and the provider's WebSocket stream.

use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::model::{Quote, Symbol, Trade};

/// Quote/keyword configuration for the market-data feed.
///
/// Mirrors `config/strategy.toml`'s `feeds.quotes` section.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketDataOptions {
    pub url: String,
    pub api_key: Option<String>,
    pub symbols: Vec<String>,
    pub polling_interval_ms: u64,
}

impl MarketDataOptions {
    #[must_use]
    pub fn example() -> Self {
        Self {
            url: "wss://stream.example.com/quotes".into(),
            api_key: None,
            symbols: crate::model::KNOWN_SYMBOLS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            polling_interval_ms: 500,
        }
    }
}

/// Abstract market-data feed.
#[async_trait::async_trait]
pub trait MarketDataFeed: Send + Sync {
    /// Name of the feed, for logging and metrics.
    fn name(&self) -> &str;

    /// Configured polling interval; also seeds the reconnect backoff.
    fn polling_interval(&self) -> Duration;

    /// Connect and start producing quotes and prints. Takes `&self` so the trait
    /// stays object-safe; [`Engine`] holds `Arc<dyn MarketDataFeed>`.
    ///
    /// [`Engine`]: crate::engine::Engine
    async fn connect(
        &self,
    ) -> Result<(mpsc::Receiver<Quote>, mpsc::Receiver<Trade>), QuoteFeedError>;
}

/// Polling quote feed — the simplest transport that satisfies the POC.
pub struct HttpQuoteFeed {
    pub name: String,
    pub options: MarketDataOptions,
}

impl HttpQuoteFeed {
    #[must_use]
    pub fn new(name: impl Into<String>, options: MarketDataOptions) -> Self {
        Self {
            name: name.into(),
            options,
        }
    }
}

#[async_trait::async_trait]
impl MarketDataFeed for HttpQuoteFeed {
    fn name(&self) -> &str {
        &self.name
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(self.options.polling_interval_ms.max(1))
    }

    async fn connect(
        &self,
    ) -> Result<(mpsc::Receiver<Quote>, mpsc::Receiver<Trade>), QuoteFeedError> {
        let (quote_tx, quote_rx) = mpsc::channel::<Quote>(2_048);
        let (trade_tx, trade_rx) = mpsc::channel::<Trade>(2_048);

        let feed_name = self.name.clone();
        let interval = self.polling_interval();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                // TODO(feed): fetch quotes for the watched symbols. Stubbed by SS-6.
                tracing::debug!(feed = %feed_name, "quote poll loop idle");
            }
        });

        let _tx = (quote_tx, trade_tx);
        Ok((quote_rx, trade_rx))
    }
}

/// A deterministic quote source used for replay and the virtual exchange.
///
/// Kept intentionally tiny: it only ever produces the synthetic quote, so
/// replay tests stay reproducible.
#[derive(Debug, Default)]
pub struct InMemoryQuoteProvider;

impl InMemoryQuoteProvider {
    /// A synthetic quote with a 5-cent spread around `mid`.
    #[must_use]
    pub fn mock_quote(symbol: Symbol, mid: f64) -> Quote {
        Quote {
            symbol,
            bid_price: mid - 0.025,
            ask_price: mid + 0.025,
            bid_size: 100,
            ask_size: 100,
            previous_close: Some(mid),
            timestamp: Utc::now(),
        }
    }
}

/// Errors surfaced by the market-data feed.
#[derive(Debug, thiserror::Error)]
pub enum QuoteFeedError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("WebSocket error: {0}")]
    WebSocket(String),

    #[error("connection failed: {0}")]
    Connection(String),

    #[error("channel closed")]
    ChannelClosed,
}
