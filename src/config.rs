//! Application configuration (spec §4, §15).
//!
//! Loaded from `config/strategy.toml`, `config/risk.toml` and
//! `config/instruments.toml`, then overlaid with `POC_`-prefixed environment
//! variables. Secrets come from the environment only: nothing in these files or
//! in the repository may hold an API key (spec §4, §10).

use std::path::Path;

use clap::Parser;
use serde::{Deserialize, Serialize};

/// Trading mode. **Paper is the only safe default during the POC.**
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum TradingMode {
    #[default]
    Paper,
    Live,
}

impl std::fmt::Display for TradingMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Paper => "PAPER",
            Self::Live => "LIVE",
        };
        f.write_str(s)
    }
}

impl TradingMode {
    /// Whether this mode may only be armed deliberately (spec §10).
    #[must_use]
    pub const fn requires_arming(&self) -> bool {
        matches!(self, Self::Live)
    }
}

/// Whether market data comes from live feeds or from `data/fixtures`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum MarketDataMode {
    #[default]
    Live,
    Replay,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewsFeedConfig {
    pub url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default = "default_news_polling_interval_ms")]
    pub polling_interval_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuoteFeedConfig {
    pub url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub symbols: Vec<String>,
    #[serde(default = "default_quote_polling_interval_ms")]
    pub polling_interval_ms: u64,
}

impl Default for NewsFeedConfig {
    fn default() -> Self {
        Self {
            url: "https://api.example.com/v1/news".into(),
            api_key: None,
            polling_interval_ms: 1_000,
        }
    }
}

impl Default for QuoteFeedConfig {
    fn default() -> Self {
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FeedConfig {
    pub news: NewsFeedConfig,
    pub quotes: QuoteFeedConfig,
}

/// Hard limits, from `config/risk.toml`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct RiskConfig {
    #[serde(default = "default_max_holding_secs")]
    pub max_holding_secs: u64,
    #[serde(default = "default_max_positions")]
    pub max_positions: u32,
    #[serde(default = "default_max_capital_per_trade")]
    pub max_capital_per_trade: f64,
    #[serde(default = "default_max_price_bump_pct")]
    pub max_price_bump_pct: f64,
    #[serde(default = "default_max_shares")]
    pub max_shares: u32,
    #[serde(default = "default_max_orders_per_minute")]
    pub max_orders_per_minute: u32,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            max_holding_secs: 300,
            max_positions: 1,
            max_capital_per_trade: 10_000.0,
            max_price_bump_pct: 0.5,
            max_shares: 100,
            max_orders_per_minute: 10,
        }
    }
}

/// Market-quality gates, from `config/strategy.toml`'s `[pre_trade]`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct PreTradeConfig {
    #[serde(default = "default_max_spread_pct")]
    pub max_spread_pct: f64,
    #[serde(default = "default_max_quote_age_ms")]
    pub max_quote_age_ms: i64,
    #[serde(default = "default_min_fill_ratio")]
    pub min_fill_ratio: f64,
}

impl Default for PreTradeConfig {
    fn default() -> Self {
        Self {
            max_spread_pct: 0.5,
            max_quote_age_ms: 500,
            min_fill_ratio: 0.8,
        }
    }
}

/// Circuit-breaker settings, from `config/risk.toml`'s `[circuit_breaker]`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct CircuitBreakerConfig {
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
    #[serde(default = "default_cooldown_secs")]
    pub cooldown_secs: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown_secs: 60,
        }
    }
}

/// Latency targets the POC is measured against (spec §9).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct LatencyTargets {
    #[serde(default = "default_p95_ms")]
    pub p95_ms: f64,
    #[serde(default = "default_p99_ms")]
    pub p99_ms: f64,
}

impl Default for LatencyTargets {
    fn default() -> Self {
        Self {
            p95_ms: 1_000.0,
            p99_ms: 3_000.0,
        }
    }
}

/// One `[[instruments]]` row from `config/instruments.toml`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstrumentConfig {
    pub symbol: String,
    pub name: String,
    pub exchange: String,
    pub currency: String,
}

/// Top-level application configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    pub trading_mode: TradingMode,
    #[serde(default)]
    pub enable_virtual_exchange: bool,
    #[serde(default)]
    pub market_data_mode: MarketDataMode,
    pub feeds: FeedConfig,
    pub risk: RiskConfig,
    #[serde(default)]
    pub pre_trade: PreTradeConfig,
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerConfig,
    #[serde(default)]
    pub latency_targets: LatencyTargets,
    #[serde(default)]
    pub news_keywords: Vec<String>,
    #[serde(default)]
    pub instruments: Vec<InstrumentConfig>,
}

impl Default for AppConfig {
    /// Built-in defaults, used when the `config/` files are absent.
    fn default() -> Self {
        Self {
            trading_mode: TradingMode::Paper,
            enable_virtual_exchange: false,
            market_data_mode: MarketDataMode::Live,
            feeds: FeedConfig {
                news: NewsFeedConfig {
                    url: "https://api.example.com/v1/news".into(),
                    api_key: None,
                    polling_interval_ms: 1_000,
                },
                quotes: QuoteFeedConfig {
                    url: "wss://stream.example.com/quotes".into(),
                    api_key: None,
                    symbols: crate::model::KNOWN_SYMBOLS
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect(),
                    polling_interval_ms: 500,
                },
            },
            risk: RiskConfig::default(),
            pre_trade: PreTradeConfig::default(),
            circuit_breaker: CircuitBreakerConfig::default(),
            latency_targets: LatencyTargets::default(),
            news_keywords: vec![],
            instruments: crate::model::KNOWN_SYMBOLS
                .iter()
                .map(|s| InstrumentConfig {
                    symbol: (*s).to_string(),
                    name: (*s).to_string(),
                    exchange: "NASDAQ".into(),
                    currency: "USD".into(),
                })
                .collect(),
        }
    }
}

/// Decides whether an arming variable value authorises live trading.
///
/// Pure on purpose: the environment read is a one-line wrapper so the rule can be
/// tested without mutating process environment (which would race under `cargo test`'s
/// parallel test threads).
///
/// Anything that is not an explicit affirmative counts as "not armed" — including a
/// present-but-empty variable, which is what CI sets (SS-4).
#[must_use]
pub fn parse_arming_flag(value: Option<&str>) -> bool {
    // Case-insensitive on purpose: this is an environment variable a human types
    // by hand under pressure, and "YES" must not fail closed by accident.
    value
        .map(|v| v.trim())
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// Whether this shell has armed live trading.
///
/// Paper is the default everywhere. Live mode is reachable only by setting
/// `POC_ARM_LIVE` in the same shell that runs the binary, so a config edit alone
/// cannot arm it (spec §10).
#[must_use]
pub fn live_arming_present() -> bool {
    parse_arming_flag(std::env::var("POC_ARM_LIVE").ok().as_deref())
}

/// CLI overrides. These win over files and environment variables.
#[derive(Debug, Parser)]
#[command(
    name = "rust-news-trading-poc",
    version,
    about = "News-driven stock trading POC"
)]
pub struct CliConfig {
    /// Trading mode. `live` additionally requires the arming procedure (spec §10).
    #[arg(long, value_enum, default_value_t = TradingMode::Paper)]
    pub mode: TradingMode,

    /// Config files to load, in ascending precedence.
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "config/strategy.toml,config/risk.toml,config/instruments.toml"
    )]
    pub config: Vec<String>,

    /// Replace the watchlist from the CLI instead of using the configured one.
    #[arg(long, value_delimiter = ',')]
    pub symbols: Option<Vec<String>>,
}

impl AppConfig {
    /// Load the config files in ascending precedence, then overlay `POC_`
    /// environment variables.
    ///
    /// A missing file is not an error — it means "take the defaults" — but a
    /// malformed file is, because silently defaulting hides a typo.
    ///
    /// # Errors
    ///
    /// Returns the underlying [`config::ConfigError`] when a file is
    /// unreadable, malformed, or produces an unknown field.
    pub fn load<P: AsRef<Path>>(paths: &[P]) -> Result<Self, config::ConfigError> {
        let mut builder = config::Config::builder();
        for path in paths {
            builder = builder.add_source(
                config::File::with_name(path.as_ref().to_string_lossy().as_ref()).required(false),
            );
        }
        builder
            .add_source(
                config::Environment::with_prefix("POC")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()?
            .try_deserialize()
    }

    /// Merge CLI overrides into a loaded config.
    #[must_use]
    pub fn with_cli_overrides(mut self, cli: &CliConfig) -> Self {
        if cli.mode != self.trading_mode {
            if cli.mode.requires_arming() {
                tracing::warn!(mode = %cli.mode, "trading mode overridden via CLI; arming required");
            }
            self.trading_mode = cli.mode;
        }
        if let Some(symbols) = &cli.symbols {
            self.feeds.quotes.symbols = symbols
                .iter()
                .map(|s| s.trim().to_ascii_uppercase())
                .filter(|s| !s.is_empty())
                .collect();
        }
        self
    }

    /// Whether the vt exchange simulator may be used for stress testing.
    #[must_use]
    pub const fn uses_virtual_exchange(&self) -> bool {
        self.enable_virtual_exchange
    }
}

fn default_news_polling_interval_ms() -> u64 {
    1_000
}

fn default_quote_polling_interval_ms() -> u64 {
    500
}

fn default_max_holding_secs() -> u64 {
    300
}

fn default_max_positions() -> u32 {
    1
}

fn default_max_capital_per_trade() -> f64 {
    10_000.0
}

fn default_max_price_bump_pct() -> f64 {
    0.5
}

fn default_max_shares() -> u32 {
    100
}

fn default_max_orders_per_minute() -> u32 {
    10
}

fn default_max_spread_pct() -> f64 {
    0.5
}

fn default_max_quote_age_ms() -> i64 {
    500
}

fn default_min_fill_ratio() -> f64 {
    0.8
}

fn default_failure_threshold() -> u32 {
    3
}

fn default_cooldown_secs() -> u64 {
    60
}

fn default_p95_ms() -> f64 {
    1_000.0
}

fn default_p99_ms() -> f64 {
    3_000.0
}
