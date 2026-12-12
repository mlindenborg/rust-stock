//! Binary entry point (spec §11 `src/main.rs`).
//!
//! Wires configuration, telemetry and the two feeds into [`Engine`], then runs.
//! Every failure is a hard stop: the POC is allowed to refuse to start.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;

use rust_news_trading_poc::{
    AppConfig, CliConfig, Engine, HttpPollFeed, HttpQuoteFeed, MarketDataFeed, MarketDataOptions,
    NewsFeed, NewsFeedOptions, VERSION,
};

#[tokio::main]
async fn main() -> Result<()> {
    rust_news_trading_poc::telemetry::tracing::init_tracing();

    let cli = CliConfig::parse();
    tracing::info!(version = VERSION, "rust-news-trading-poc starting");

    let config = AppConfig::load(&cli.config)
        .with_context(|| format!("failed to load configuration from {:?}", cli.config))?;
    let config = config.with_cli_overrides(&cli);

    // Spec §10: live mode is never reachable by accident. The environment
    // variable must be set in the same shell that runs the binary, so a stray
    // config edit cannot arm the engine on its own.
    if config.trading_mode.requires_arming() && !armed_from_environment() {
        bail!(
            "live trading requested but not armed. Set POC_ARM_LIVE=1 in the \
             same shell to acknowledge live risk, then re-run."
        );
    }
    if config.uses_virtual_exchange() {
        tracing::warn!("virtual exchange simulator enabled: orders are simulated, not sent");
    }

    let feed_config = config.feeds.clone();
    let engine = Engine::new(config);

    let news_feed: Arc<dyn NewsFeed> = Arc::new(HttpPollFeed::new(
        "news",
        NewsFeedOptions {
            url: feed_config.news.url.clone(),
            api_key: feed_config.news.api_key.clone(),
            polling_interval_ms: feed_config.news.polling_interval_ms,
        },
    ));

    let quote_feed: Arc<dyn MarketDataFeed> = Arc::new(HttpQuoteFeed::new(
        "market-data",
        MarketDataOptions {
            url: feed_config.quotes.url.clone(),
            api_key: feed_config.quotes.api_key.clone(),
            symbols: feed_config.quotes.symbols.clone(),
            polling_interval_ms: feed_config.quotes.polling_interval_ms,
        },
    ));

    engine.run(news_feed, quote_feed).await?;
    Ok(())
}

/// Whether the operator has explicitly armed live trading in this shell.
fn armed_from_environment() -> bool {
    std::env::var("POC_ARM_LIVE")
        .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
        .unwrap_or(false)
}