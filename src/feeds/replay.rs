//! Offline replay feeds (SS-18).
//!
//! Two transports that need no network and no credentials:
//! 1. [`FixtureNewsFeed`] — streams a JSONL file of [`NewsEvent`]s in order,
//!    paced by the `polling_interval` so the engine sees a realistic cadence.
//! 2. [`DeterministicQuoteFeed`] — emits a seeded quote series per symbol so
//!    the quote path (spread, staleness, exit evaluation) is exercised.
//!
//! Both are pure: same input → same output, which is what makes a demo
//! reproducible and a test deterministic.

use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::mpsc;

use super::market_data::{MarketDataFeed, MarketDataOptions, QuoteFeedError};
use super::news::{FeedError, NewsFeed, NewsFeedOptions};
use crate::model::{NewsEvent, Quote, Symbol, Trade};

/// Where the replay news feed gets its events.
#[derive(Clone, Debug)]
enum NewsSource {
    /// A single JSONL file (one event per line, `#` comments allowed).
    Fixture(PathBuf),
    /// Every `.jsonl` file in a directory, played in sorted-name order.
    Directory(PathBuf),
}

impl NewsSource {
    fn resolve(path: &std::path::Path) -> Result<Self, FeedError> {
        if path.is_dir() {
            Ok(Self::Directory(path.to_path_buf()))
        } else {
            Ok(Self::Fixture(path.to_path_buf()))
        }
    }

    /// Load every event, in deterministic (sorted-name, line) order.
    fn load_events(&self) -> Result<Vec<NewsEvent>, FeedError> {
        let mut paths = Vec::new();
        match self {
            Self::Fixture(p) => paths.push(p.clone()),
            Self::Directory(d) => {
                let mut entries: Vec<PathBuf> = std::fs::read_dir(d)
                    .map_err(|e| FeedError::Connection(format!("read fixture dir: {e}")))?
                    .filter_map(Result::ok)
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
                    .collect();
                entries.sort();
                paths = entries;
            }
        }

        let mut events = Vec::new();
        for path in paths {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| FeedError::Connection(format!("read {}: {e}", path.display())))?;
            for (line_no, line) in text.lines().enumerate() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let event: NewsEvent = serde_json::from_str(trimmed).map_err(|e| {
                    FeedError::Parse(format!(
                        "{}:{}: invalid event JSON: {e}",
                        path.display(),
                        line_no + 1
                    ))
                })?;
                events.push(event);
            }
        }
        Ok(events)
    }
}

/// News feed that replays a committed fixture file (SS-18).
#[derive(Clone, Debug)]
pub struct FixtureNewsFeed {
    name: String,
    options: NewsFeedOptions,
    source: NewsSource,
}

impl FixtureNewsFeed {
    /// Point at a fixture file (or a directory of `.jsonl` files).
    ///
    /// # Errors
    ///
    /// Returns [`FeedError::Connection`] if the path cannot be resolved.
    pub fn new(
        name: impl Into<String>,
        fixture_path: impl AsRef<std::path::Path>,
        options: NewsFeedOptions,
    ) -> Result<Self, FeedError> {
        Ok(Self {
            name: name.into(),
            options,
            source: NewsSource::resolve(fixture_path.as_ref())?,
        })
    }

    /// The events this replay will produce, in order.
    ///
    /// Exposed for tests and for the SS-20 session report.
    ///
    /// # Errors
    ///
    /// Same as [`NewsSource::load_events`].
    pub fn events(&self) -> Result<Vec<NewsEvent>, FeedError> {
        self.source.load_events()
    }
}

#[async_trait::async_trait]
impl NewsFeed for FixtureNewsFeed {
    fn name(&self) -> &str {
        &self.name
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(self.options.polling_interval_ms.max(1))
    }

    async fn connect(&self) -> Result<mpsc::Receiver<NewsEvent>, FeedError> {
        let events = self.events()?;
        let (tx, rx) = mpsc::channel::<NewsEvent>(1_024);

        let feed_name = self.name.clone();
        let interval = self.polling_interval();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            for event in events {
                ticker.tick().await;
                if tx.send(event).await.is_err() {
                    tracing::info!(feed = %feed_name, "engine channel closed; replay ending");
                    return;
                }
            }
            tracing::info!(feed = %feed_name, "replay exhausted; closing channel");
            drop(tx);
        });

        Ok(rx)
    }
}

/// Deterministic, seeded quote series (SS-18).
///
/// Generates a random walk around a configurable base price per symbol, using
/// a simple splitmix64 PRNG so the same seed always produces the same series.
#[derive(Clone, Debug)]
pub struct DeterministicQuoteFeed {
    name: String,
    options: MarketDataOptions,
    base_price: f64,
    seed: u64,
}

impl DeterministicQuoteFeed {
    /// # Arguments
    /// - `base_price` — anchor price for the random walk.
    /// - `seed` — PRNG seed; identical seeds produce identical quote streams.
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        options: MarketDataOptions,
        base_price: f64,
        seed: u64,
    ) -> Self {
        Self {
            name: name.into(),
            options,
            base_price,
            seed,
        }
    }

    /// Build the full quote series (used by tests and reports).
    ///
    /// Layout: `TICKS × symbols` — for each tick, every symbol emits one quote,
    /// so the interleave is realistic and the timestamps are non-decreasing.
    #[must_use]
    pub fn series(&self) -> Vec<Quote> {
        if self.options.symbols.is_empty() {
            return Vec::new();
        }
        let ticks = 8usize;
        let mut quotes = Vec::with_capacity(ticks * self.options.symbols.len());
        for tick in 0..ticks {
            for (i, s) in self.options.symbols.iter().enumerate() {
                let symbol: Symbol = s.parse().expect("configured symbol must parse");
                let price = self.price_for(i as u64, tick as u64);
                quotes.push(Quote {
                    symbol,
                    bid_price: price - 0.025,
                    ask_price: price + 0.025,
                    bid_size: 100,
                    ask_size: 100,
                    previous_close: Some(self.base_price),
                    timestamp: Utc::now() + chrono::Duration::milliseconds((tick as i64) * 100),
                });
            }
        }
        quotes
    }

    fn price_for(&self, symbol_seed: u64, tick: u64) -> f64 {
        // splitmix64-style mixing — deterministic, no dependency.
        let mut state = self
            .seed
            .wrapping_add(0x9E37_79B9_7F4A_7C15_u64)
            .wrapping_add(symbol_seed ^ 0x2545_F491_4F6C_DD1D)
            .wrapping_add(tick.wrapping_mul(0xC2B2_AE3D_27D4_EB4F));
        state ^= state >> 12;
        state = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        state ^= state >> 27;
        state = state.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        state ^= state >> 31;
        let normalized = (state % 10_000) as f64 / 10_000.0; // 0.0 .. 1.0
        let drift = (tick as f64) * 0.001; // gentle uptrend
        (self.base_price + drift) * (0.99 + normalized * 0.02)
    }
}

#[async_trait::async_trait]
impl MarketDataFeed for DeterministicQuoteFeed {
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
        let interval = self.polling_interval();
        let series = self.series();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            for quote in series {
                ticker.tick().await;
                if quote_tx.send(quote).await.is_err() {
                    tracing::info!(feed = %feed_name, "engine quote channel closed; replay ending");
                    return;
                }
            }
            tracing::info!(feed = %feed_name, "quote replay exhausted; closing channel");
            drop(quote_tx);
        });

        Ok((quote_rx, trade_rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::market_data::MarketDataOptions;
    use crate::feeds::news::NewsFeedOptions;
    use std::path::Path;

    fn options() -> (NewsFeedOptions, MarketDataOptions) {
        (
            NewsFeedOptions {
                url: "fixture".into(),
                api_key: None,
                polling_interval_ms: 1,
            },
            MarketDataOptions {
                url: "fixture".into(),
                api_key: None,
                symbols: vec!["NOVO-B".into(), "DSV".into()],
                polling_interval_ms: 1,
            },
        )
    }

    #[test]
    fn fixture_loads_events_in_order() {
        let (n_opts, _) = options();
        let feed = FixtureNewsFeed::new(
            "test",
            Path::new("data/fixtures/strategy_replay.jsonl"),
            n_opts,
        )
        .expect("fixture must load");
        let events = feed.events().expect("events must parse");
        assert_eq!(events.len(), 5);
        assert_eq!(events[0].symbol, Symbol("NOVO-B"));
        assert_eq!(events[4].symbol, Symbol("ORSTED"));
    }

    #[test]
    fn quote_series_timestamps_are_non_decreasing() {
        let (_, m_opts) = options();
        let feed = DeterministicQuoteFeed::new("test", m_opts, 200.0, 42);
        let series = feed.series();
        assert_eq!(series.len(), 16); // 2 symbols × 8 ticks
        for window in series.windows(2) {
            assert!(window[1].timestamp >= window[0].timestamp);
        }
    }

    #[test]
    fn same_seed_gives_identical_quote_series() {
        let (_, m_opts) = options();
        let a = DeterministicQuoteFeed::new("a", m_opts.clone(), 200.0, 7).series();
        let b = DeterministicQuoteFeed::new("b", m_opts, 200.0, 7).series();
        let pa: Vec<f64> = a.iter().map(|q| q.bid_price).collect();
        let pb: Vec<f64> = b.iter().map(|q| q.bid_price).collect();
        assert_eq!(pa, pb);

        let c = DeterministicQuoteFeed::new("c", options().1, 200.0, 8).series();
        let pc: Vec<f64> = c.iter().map(|q| q.bid_price).collect();
        assert_ne!(pa, pc, "different seeds must diverge");
    }
}
