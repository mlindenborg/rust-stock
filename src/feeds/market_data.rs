//! Market-data feed capture (spec §11 `feeds/market_data.rs`).
//!
//! Provides real-time or near-real-time quotes and prints. Two transports are
//! supported during the POC: HTTP polling and the provider's WebSocket stream.

use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::Client;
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
    client: Client,
}

impl HttpQuoteFeed {
    #[must_use]
    pub fn new(name: impl Into<String>, options: MarketDataOptions) -> Self {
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
        let (_trade_tx, trade_rx) = mpsc::channel::<Trade>(2_048);

        let feed_name = self.name.clone();
        let url = self.options.url.clone();
        let api_key = self.options.api_key.clone();
        let symbols = self.options.symbols.clone();
        let interval = self.polling_interval();
        let client = self.client.clone();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);

            // Build the URL with a properly named `symbols` query parameter.
            // Formatting it by hand produced `...?=AAPL,MSFT` — a nameless
            // parameter the server silently ignores — which is the kind of bug
            // that only shows up against a real endpoint.
            let mut poll_url = url.clone();
            if !symbols.is_empty() {
                match reqwest::Url::parse(&poll_url) {
                    Ok(mut parsed) => {
                        {
                            let mut pairs = parsed.query_pairs_mut();
                            pairs.append_pair("symbols", &symbols.join(","));
                        }
                        poll_url = parsed.to_string();
                    }
                    Err(e) => {
                        tracing::error!(
                            feed = %feed_name,
                            url = %poll_url,
                            error = %e,
                            "invalid quote feed URL; cannot subscribe to symbols"
                        );
                        return;
                    }
                }
            }

            loop {
                ticker.tick().await;

                // Build request with optional API key
                let mut request = client.get(&poll_url);
                if let Some(key) = &api_key {
                    request = request.header("Authorization", format!("Bearer {}", key));
                }

                // Fetch quotes
                let response = match request.send().await {
                    Ok(resp) => resp,
                    Err(e) => {
                        tracing::warn!(feed = %feed_name, error = %e, "quote feed request failed");
                        continue;
                    }
                };

                if !response.status().is_success() {
                    tracing::warn!(
                        feed = %feed_name,
                        status = %response.status(),
                        "quote feed returned non-success status"
                    );
                    continue;
                }

                // Parse quotes
                let quote_response: QuoteApiResponse = match response.json().await {
                    Ok(r) => r,
                    Err(e) => {
                        tracing::warn!(feed = %feed_name, error = %e, "failed to parse quote response");
                        continue;
                    }
                };

                let parsed = match parse_quote_response(quote_response) {
                    Ok(q) => q,
                    Err(e) => {
                        tracing::warn!(feed = %feed_name, error = %e, "failed to parse quotes");
                        continue;
                    }
                };
                if !parsed.failures.is_empty() {
                    tracing::warn!(
                        feed = %feed_name,
                        failed = parsed.failures.len(),
                        "some quotes were rejected"
                    );
                }

                // Send quotes to engine
                for quote in parsed.quotes {
                    if quote_tx.send(quote).await.is_err() {
                        tracing::info!(feed = %feed_name, "engine quote channel closed, stopping feed");
                        return;
                    }
                }

                // Note: Trade polling would be a separate endpoint in practice.
                // For simplicity, we skip trade polling in this POC implementation.
            }
        });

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

/// Generic quote API response structures. Adapt these to match the actual
/// provider's API schema. The POC assumes a JSON object with "quotes" array.
#[derive(Debug, Deserialize)]
struct QuoteApiResponse {
    quotes: Vec<QuoteApiQuote>,
}

#[derive(Debug, Deserialize)]
struct QuoteApiQuote {
    symbol: String,
    bid: f64,
    ask: f64,
    bid_size: u32,
    ask_size: u32,
    #[serde(default)]
    previous_close: Option<f64>,
    /// Milliseconds since the epoch, matching the news feed''s precision:
    #[serde(with = "chrono::serde::ts_milliseconds")]
    timestamp: DateTime<Utc>,
}

/// The outcome of parsing one quote response.
#[derive(Clone, Debug, Default)]
pub struct ParsedQuotes {
    /// Quotes that parsed.
    pub quotes: Vec<Quote>,
    /// Reasons quotes were rejected, one per failure.
    pub failures: Vec<String>,
}

/// Parse the provider's quote JSON response into [`Quote`]s, per quote.
///
/// The trade response (`parse_trade_response`) was removed in the 2026-12-13
/// codebase audit: it was `#[allow(dead_code)]` and labelled "stubbed for future
/// use", i.e. code for a caller that does not exist. Add it with the trade feed
/// that needs it.
///
/// A quote with an unknown symbol costs that quote only, so the rest of the
/// batch still reaches the engine.
fn parse_quote_response(response: QuoteApiResponse) -> Result<ParsedQuotes, QuoteFeedError> {
    let mut parsed = ParsedQuotes::default();
    for q in response.quotes {
        match q.symbol.parse() {
            Ok(symbol) => parsed.quotes.push(Quote {
                symbol,
                bid_price: q.bid,
                ask_price: q.ask,
                bid_size: q.bid_size,
                ask_size: q.ask_size,
                previous_close: q.previous_close,
                timestamp: q.timestamp,
            }),
            Err(e) => parsed.failures.push(format!("{}: {e}", q.symbol)),
        }
    }
    Ok(parsed)
}
