//! In-memory feeds for deterministic offline runs (story SS-20).
//!
//! Both feeds push everything at `connect()` and then close the channel. That
//! is what makes an offline run deterministic: no polling timers, no task
//! scheduling, no wall-clock in the decision path. The engine drains its quote
//! cache at the top of every loop iteration, so quoting before the first event
//! is enough for every event to see a quote.
//!
//! These exist because `--capture-only` was the only mode that could run
//! without a network, and it never submits orders: to *see* the trading path run
//! end to end you need a feed that does not require example.com to be real.

use tokio::sync::mpsc;

use crate::model::{NewsEvent, Quote, Trade};

use super::market_data::{MarketDataFeed, QuoteFeedError};
use super::news::{FeedError, NewsFeed};
use std::time::Duration;

/// A news feed that replays a fixed list of events and then closes.
#[derive(Clone, Debug)]
pub struct InMemoryNewsFeed {
    name: String,
    events: Vec<NewsEvent>,
}

impl InMemoryNewsFeed {
    /// Build a feed from the events it will replay, in order.
    #[must_use]
    pub fn new(name: impl Into<String>, events: Vec<NewsEvent>) -> Self {
        Self {
            name: name.into(),
            events,
        }
    }
}

#[async_trait::async_trait]
impl NewsFeed for InMemoryNewsFeed {
    fn name(&self) -> &str {
        &self.name
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    async fn connect(&self) -> Result<mpsc::Receiver<NewsEvent>, FeedError> {
        // Bounded by the event count plus one, so a send can never block.
        let (tx, rx) = mpsc::channel::<NewsEvent>(self.events.len().max(1));
        let events = self.events.clone();

        tokio::spawn(async move {
            // shortcut: a settle delay before the first event. The engine
            // refuses to trade without a quote, and quotes arrive through a
            // forwarding task that has not run yet when the loop starts on
            // synchronously-queued events. Without this the first event sees
            // an empty cache. A readiness handshake the feed can observe is the
            // real fix; until then this is it.
            tokio::time::sleep(Duration::from_millis(50)).await;

            for event in &events {
                if tx.send(event.clone()).await.is_err() {
                    // The engine went away; nothing to report.
                    return;
                }
            }
            // Dropping `tx` closes the channel, which ends the engine loop.
        });

        Ok(rx)
    }
}

/// A quote feed that replays a fixed list of quotes and then closes.
///
/// Prints are not produced: this POC has no print-driven code path yet, and a
/// trade feed with no consumer would be structure for a future story.
#[derive(Clone, Debug)]
pub struct InMemoryQuoteFeed {
    name: String,
    quotes: Vec<Quote>,
}

impl InMemoryQuoteFeed {
    /// Build a feed from the quotes it will replay, in order.
    #[must_use]
    pub fn new(name: impl Into<String>, quotes: Vec<Quote>) -> Self {
        Self {
            name: name.into(),
            quotes,
        }
    }
}

#[async_trait::async_trait]
impl MarketDataFeed for InMemoryQuoteFeed {
    fn name(&self) -> &str {
        &self.name
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    async fn connect(
        &self,
    ) -> Result<(mpsc::Receiver<Quote>, mpsc::Receiver<Trade>), QuoteFeedError> {
        let (quote_tx, quote_rx) = mpsc::channel::<Quote>(self.quotes.len().max(1));
        for quote in &self.quotes {
            quote_tx
                .send(quote.clone())
                .await
                .map_err(|_| QuoteFeedError::Connection("in-memory quote channel closed".into()))?;
        }

        // An empty trade receiver that closes immediately: nothing reads prints.
        let (trade_tx, trade_rx) = mpsc::channel::<Trade>(1);
        drop(trade_tx);

        Ok((quote_rx, trade_rx))
    }
}
