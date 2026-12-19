//! Application configuration (spec §4, §15).
//!
//! Loaded from `config/strategy.toml`, `config/risk.toml` and
//! `config/instruments.toml`, then overlaid with `POC_`-prefixed environment
//! variables. Secrets come from the environment only: nothing in these files or
//! in the repository may hold an API key (spec §4, §10).
//!
//! ## Config versioning
//!
//! Every `AppConfig` carries a `config_version` (git describe --tags --dirty
//! at build time). This version is recorded on every `Decision` and `Order`
//! so that replay can reproduce the exact configuration that produced a result.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use serde::{Deserialize, Serialize};

use crate::execution::VirtualExchangeConfig;
use crate::fx::FxRateConfig;
use crate::model::instrument::{CorporateActionState, InstrumentType};
use crate::sources::SourceConfig;
use crate::venues::{
    Currency, EntitlementStatus, LotSize, OrderTypeSupport, SessionKind, TickSize,
    TimeInForceSupport, VenueMic, VenueSession,
};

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
    /// How far **above the ask** a buy limit may be placed, as a percentage.
    ///
    /// This is an order-*pricing* tolerance, read by
    /// [`crate::risk::RiskLimits::limit_price_for`] to compute the limit price.
    /// It used to be called `max_price_bump_pct`, which is the same name the
    /// evaluator's chase gate uses for something unrelated, so the two were
    /// impossible to tell apart in config (SS-52). It is renamed here to say
    /// what it does.
    ///
    /// Neither name appears in the governing documents — both are code-internal
    /// — so this rename is disambiguation, not a correction of a spec term.
    #[serde(default = "default_max_limit_slippage_pct")]
    pub max_limit_slippage_pct: f64,
    #[serde(default = "default_max_shares")]
    pub max_shares: u32,
    #[serde(default = "default_max_orders_per_minute")]
    pub max_orders_per_minute: u32,
    /// Where a losing position is force-closed, as a percentage **below** the
    /// entry price. `None` disables the rule.
    ///
    /// Default `None` is deliberate and is not an oversight: the governing
    /// documents specify a maximum *holding* target and nothing about a stop
    /// level, so inventing one would be inventing a policy the owner never set.
    /// The rule itself already existed in `positions::ExitManager` with no way
    /// to reach it — SS-50 wires it so a quote can trigger it, and leaves the
    /// value to the owner. `labels/builder.rs`'s `stop_loss_bps` is a
    /// *labelling* assumption, not a trading rule, and is not read here.
    #[serde(default)]
    pub stop_loss_pct: Option<f64>,
    /// Where a winning position is force-closed, as a percentage **above** the
    /// entry price. `None` disables the rule. Same reasoning as
    /// [`RiskConfig::stop_loss_pct`].
    #[serde(default)]
    pub take_profit_pct: Option<f64>,
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self {
            max_holding_secs: 300,
            max_positions: 1,
            max_capital_per_trade: 10_000.0,
            max_limit_slippage_pct: 0.5,
            max_shares: 100,
            max_orders_per_minute: 10,
            stop_loss_pct: None,
            take_profit_pct: None,
        }
    }
}

/// The strategy's own thresholds, from `config/strategy.toml`'s `[strategy]`
/// section (SS-52).
///
/// These are *qualification and sizing* knobs, distinct from `[risk]`'s hard
/// caps: the strategy decides how strong a signal must be, risk decides how big
/// an order may be. Keeping them apart is what makes a calibration sweep (spec
/// §13 Phase 2) possible without recompiling.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StrategyConfig {
    /// Minimum absolute sentiment score for an event to qualify.
    #[serde(default = "default_min_abs_sentiment")]
    pub min_abs_sentiment: f64,
    /// Minimum provider confidence for an event to qualify.
    #[serde(default = "default_min_confidence")]
    pub min_confidence: f64,
    /// How far a symbol may already have moved above its previous close before
    /// the evaluator refuses to chase it, as a percentage.
    ///
    /// Read against [`crate::model::Quote::ask_move_pct`], so this is the
    /// "don't buy something that already ran" gate. It is **not** the limit-price
    /// tolerance in `[risk]`; see `RiskConfig::max_limit_slippage_pct` for that.
    #[serde(default = "default_max_price_bump_pct")]
    pub max_price_bump_pct: f64,
    /// Shares the evaluator asks for on a qualifying event. The `[risk]` cap
    /// below is what actually clamps it, so this is a *request*, not a limit.
    #[serde(default = "default_max_shares")]
    pub max_shares: u32,
    /// Categories an event may be in to qualify.
    #[serde(default = "default_allowed_categories")]
    pub allowed_categories: Vec<String>,
    /// Headline tokens that must appear for an event to qualify. Empty means
    /// "any headline qualifies", which is what the replay feed relies on.
    #[serde(default)]
    pub keywords: Vec<String>,
}

fn default_min_abs_sentiment() -> f64 {
    0.5
}

fn default_min_confidence() -> f64 {
    0.7
}

fn default_max_price_bump_pct() -> f64 {
    3.0
}

fn default_allowed_categories() -> Vec<String> {
    vec![
        "earnings".into(),
        "guidance".into(),
        "merger_acquisition".into(),
        "regulatory".into(),
    ]
}

impl Default for StrategyConfig {
    fn default() -> Self {
        Self {
            min_abs_sentiment: default_min_abs_sentiment(),
            min_confidence: default_min_confidence(),
            max_price_bump_pct: default_max_price_bump_pct(),
            max_shares: default_max_shares(),
            allowed_categories: default_allowed_categories(),
            keywords: Vec::new(),
        }
    }
}

impl StrategyConfig {
    /// The allowlisted categories as the model type, dropping any name that
    /// does not parse.
    ///
    /// A bad category name is dropped rather than fatal: refusing to start over
    /// one typo would let an unparseable row disable the whole strategy. The
    /// operator sees it as an event class nothing can be in, which fails closed
    /// per class rather than globally.
    #[must_use]
    pub fn allowed_categories(&self) -> Vec<crate::model::NewsCategory> {
        self.allowed_categories
            .iter()
            .filter_map(|name| parse_news_category(name))
            .collect()
    }

    /// Validate the section at startup.
    ///
    /// # Errors
    ///
    /// Returns the name of the first field that cannot be used.
    pub fn validate(&self) -> Result<(), String> {
        if !self.min_abs_sentiment.is_finite() || self.min_abs_sentiment < 0.0 {
            return Err("strategy.min_abs_sentiment must be >= 0".to_string());
        }
        if !self.min_confidence.is_finite() || !(0.0..=1.0).contains(&self.min_confidence) {
            return Err("strategy.min_confidence must be within 0..=1".to_string());
        }
        if !self.max_price_bump_pct.is_finite() || self.max_price_bump_pct <= 0.0 {
            return Err("strategy.max_price_bump_pct must be positive".to_string());
        }
        if self.max_shares == 0 {
            return Err("strategy.max_shares must be positive".to_string());
        }
        if self.allowed_categories.is_empty() {
            return Err(
                "strategy.allowed_categories must not be empty: nothing could qualify".to_string(),
            );
        }
        Ok(())
    }
}

/// Parse a category name as it appears in `config/strategy.toml`.
fn parse_news_category(raw: &str) -> Option<crate::model::NewsCategory> {
    use crate::model::NewsCategory;
    Some(match raw.trim().to_ascii_lowercase().as_str() {
        "earnings" => NewsCategory::Earnings,
        "guidance" => NewsCategory::Guidance,
        "merger_acquisition" | "merger" | "acquisition" => NewsCategory::MergerAcquisition,
        "product_launch" | "product" => NewsCategory::ProductLaunch,
        "regulatory" => NewsCategory::Regulatory,
        "macro" => NewsCategory::Macro,
        "analyst_rating" | "analyst" => NewsCategory::AnalystRating,
        "other" => NewsCategory::Other,
        _ => return None,
    })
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

/// Which scoring backend the engine asks for (SS-25).
#[derive(Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScorerBackend {
    /// The deterministic gates. Always available; the baseline and fallback.
    #[default]
    Rules,
    /// The distilled encoder. Not implemented yet (L7).
    Encoder,
    /// The local LLM. Not implemented yet (L10).
    Llm,
}

impl ScorerBackend {
    /// The stable name used in config and logs.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::Encoder => "encoder",
            Self::Llm => "llm",
        }
    }
}

impl fmt::Display for ScorerBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The `[risk_governor]` config section: the limits that compete for capital
/// when several signals arrive at once (SS-22).
///
/// These are **new in SS-22 and are not spec values**. Addendum §3.4 asks for a
/// risk governor owning buying power, exposure, positions/day and daily loss,
/// but records no numbers for them, so the defaults here are chosen to make the
/// multi-symbol stress scenario assertable rather than to represent a real risk
/// appetite. `max_positions` is deliberately *not* here: it already lives in
/// `[risk]`, and the governor reads it from there so there is exactly one cap on
/// the same quantity. Adjust every value before any non-simulated use.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GovernorConfig {
    /// Total uncommitted capital available, in the base currency.
    #[serde(default = "default_buying_power")]
    pub buying_power: f64,
    /// Gross notional that may be open at once, in the base currency.
    #[serde(default = "default_max_gross_exposure")]
    pub max_gross_exposure: f64,
    /// Positions that may be *opened* in one day, however many are closed.
    #[serde(default = "default_max_positions_per_day")]
    pub max_positions_per_day: u32,
    /// Realised P&L after which no further entries are allowed, in the base
    /// currency. Unrealised moves never count against it.
    #[serde(default = "default_daily_loss_limit")]
    pub daily_loss_limit: f64,
}

fn default_buying_power() -> f64 {
    10_000.0
}

fn default_max_gross_exposure() -> f64 {
    20_000.0
}

fn default_max_positions_per_day() -> u32 {
    2
}

fn default_daily_loss_limit() -> f64 {
    500.0
}

impl Default for GovernorConfig {
    fn default() -> Self {
        Self {
            buying_power: default_buying_power(),
            max_gross_exposure: default_max_gross_exposure(),
            max_positions_per_day: default_max_positions_per_day(),
            daily_loss_limit: default_daily_loss_limit(),
        }
    }
}

impl GovernorConfig {
    /// Validate the section at startup.
    ///
    /// A zero or negative cap is refused rather than clamped, because a
    /// `buying_power` of 0 is a config typo and silently refusing every order
    /// looks exactly like a broken backend.
    ///
    /// # Errors
    ///
    /// Returns the name of the first field that cannot be used.
    pub fn validate(&self) -> Result<(), String> {
        if self.buying_power <= 0.0 {
            return Err("risk_governor.buying_power must be positive".to_string());
        }
        if self.max_gross_exposure <= 0.0 {
            return Err("risk_governor.max_gross_exposure must be positive".to_string());
        }
        if self.max_positions_per_day == 0 {
            return Err("risk_governor.max_positions_per_day must be positive".to_string());
        }
        if self.daily_loss_limit <= 0.0 {
            return Err("risk_governor.daily_loss_limit must be positive".to_string());
        }
        Ok(())
    }
}

/// The `[scorer]` config section (SS-25).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScorerConfig {
    /// Which backend to score with. Defaults to `rules`.
    #[serde(default)]
    pub backend: ScorerBackend,
    /// Per-event deadline in milliseconds.
    #[serde(default = "default_scorer_deadline_ms")]
    pub deadline_ms: u64,
    /// Maximum age of an event in milliseconds before it is skipped with
    /// `SCORER_STALE` (SS-34 / D4). Trading on stale data is fail-closed.
    #[serde(default = "default_max_event_age_ms")]
    pub max_event_age_ms: u64,
    /// Maximum number of scoring requests that may wait in the queue.
    /// When full, the oldest is dropped and `scorer_dropped` is incremented
    /// (SS-34 / L10).
    #[serde(default = "default_queue_depth")]
    pub queue_depth: u64,
    /// Maximum time to wait for a batch to fill before scoring, in
    /// milliseconds (SS-34 / L10). Capped at 5ms.
    #[serde(default = "default_batch_wait_ms")]
    pub batch_wait_ms: u64,
    /// Number of consecutive scoring failures before the circuit breaker
    /// trips (SS-34 / L10).
    #[serde(default = "default_circuit_breaker_threshold")]
    pub circuit_breaker_threshold: u64,
    /// Circuit breaker cooldown in milliseconds (SS-34 / L10).
    #[serde(default = "default_circuit_breaker_cooldown_ms")]
    pub circuit_breaker_cooldown_ms: u64,
    /// Maximum number of briefing prefixes to keep in the hot-tier cache
    /// (SS-34 / L10).
    #[serde(default = "default_hot_tier_size")]
    pub hot_tier_size: u64,
}

fn default_scorer_deadline_ms() -> u64 {
    25
}

fn default_max_event_age_ms() -> u64 {
    2000
}

fn default_queue_depth() -> u64 {
    64
}

fn default_batch_wait_ms() -> u64 {
    5
}

fn default_circuit_breaker_threshold() -> u64 {
    3
}

fn default_circuit_breaker_cooldown_ms() -> u64 {
    60_000
}

fn default_hot_tier_size() -> u64 {
    43
}

impl Default for ScorerConfig {
    fn default() -> Self {
        Self {
            backend: ScorerBackend::Rules,
            deadline_ms: default_scorer_deadline_ms(),
            max_event_age_ms: default_max_event_age_ms(),
            queue_depth: default_queue_depth(),
            batch_wait_ms: default_batch_wait_ms(),
            circuit_breaker_threshold: default_circuit_breaker_threshold(),
            circuit_breaker_cooldown_ms: default_circuit_breaker_cooldown_ms(),
            hot_tier_size: default_hot_tier_size(),
        }
    }
}

impl ScorerConfig {
    /// The per-event deadline as a [`Duration`].
    ///
    /// A zero is clamped to 1 ms rather than rejected: a 0 ms `Duration` makes
    /// `timeout` return before the backend runs at all, which would look like a
    /// broken backend rather than a mis-configured budget.
    #[must_use]
    pub fn deadline(&self) -> Duration {
        Duration::from_millis(self.deadline_ms.max(1))
    }

    /// Validate the section at startup.
    ///
    /// A backend named in config but not built yet must refuse to start rather
    /// than silently degrade to a different one — the operator asked for `llm`
    /// and must be told it is not there (SS-25 AC2).
    ///
    /// # Errors
    ///
    /// Returns the first rule that fails, naming the field.
    pub fn validate(&self) -> Result<(), String> {
        if self.deadline_ms == 0 {
            return Err("deadline_ms must be positive".to_string());
        }
        if self.batch_wait_ms > 5 {
            return Err("batch_wait_ms must not exceed 5ms".to_string());
        }
        match self.backend {
            ScorerBackend::Rules => Ok(()),
            ScorerBackend::Encoder | ScorerBackend::Llm => Err(format!(
                "scorer backend '{}' is not implemented yet (L7/L10)",
                self.backend.as_str()
            )),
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
///
/// The allowlist side of the schema (`allow`, `exclusion_reason`, `source`,
/// `as_of`) is validated by [`crate::universe::Allowlist`] at startup; see that
/// module for how a bad row is handled.
///
/// `min_price` and `min_avg_daily_volume` are the pre-trade screening
/// thresholds from spec §7's market gates. They are validated here but read by
/// the risk layer once the pre-trade screening story lands — the universe
/// selection itself stays a manual, documented decision (SS-8).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InstrumentConfig {
    pub symbol: String,
    pub name: String,
    /// The venue the instrument is listed on, as a MIC code where one exists
    /// (`XCSE`, `XSTO`, `XHEL`, `XCOB`). SS-10 introduces the venue-qualified
    /// identity model this column feeds; a separate `venue` column would
    /// duplicate it.
    pub exchange: String,
    pub currency: String,
    /// ISIN, when known. Part of the venue-agnostic identity model (SS-10).
    #[serde(default)]
    pub isin: Option<String>,
    /// Human-readable provenance source, e.g. `"placeholder-eu-liquid"`
    /// (spec §6). Mandatory: a row without it is fail-closed.
    #[serde(default)]
    pub source: Option<String>,
    /// When the instrument was selected, as an RFC-3339 timestamp (spec §6).
    /// Mandatory: a row without it, or with an unparseable one, is fail-closed.
    #[serde(default)]
    pub as_of: Option<String>,
    /// Whether the instrument may be traded at all. Defaults to `true` so a
    /// row that omits it is a normal, allowed instrument.
    #[serde(default = "default_allow")]
    pub allow: bool,
    /// Why the instrument is excluded. Required when `allow = false`: an
    /// unexplained exclusion is fail-closed rather than honoured (spec §10).
    #[serde(default)]
    pub exclusion_reason: Option<String>,
    /// Minimum price for pre-trade screening. `0.0` means no threshold.
    #[serde(default)]
    pub min_price: f64,
    /// Minimum average daily volume in shares. `0.0` means no threshold.
    #[serde(default)]
    pub min_avg_daily_volume: f64,
    /// Price increment. Part of the venue-agnostic identity model (SS-10).
    ///
    /// `None` when the row omits it: [`crate::model::instrument::identity_from_config`]
    /// rejects such a row rather than defaulting to 0.0, which would silently
    /// break every rounding computation.
    #[serde(default)]
    pub tick_size: Option<f64>,
    /// Quantity multiple. Part of the venue-agnostic identity model (SS-10).
    ///
    /// `None` when the row omits it, rejected the same way as `tick_size`.
    #[serde(default)]
    pub lot_size: Option<u32>,
    /// What kind of instrument this is (SS-10). Defaults to
    /// [`InstrumentType::Equity`], the only tradable type in this POC.
    #[serde(default)]
    pub instrument_type: InstrumentType,
    /// Calendar identifier for the venue's session calendar (spec §6). Defaults
    /// to the venue MIC when the row omits it.
    #[serde(default)]
    pub calendar_id: Option<String>,
    /// Other spellings this instrument is quoted under (SS-10).
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Any corporate action in force (SS-10). Recorded, never acted on —
    /// corporate-action processing is the overnight intelligence epic's job.
    #[serde(default)]
    pub corporate_action: CorporateActionState,
}

fn default_allow() -> bool {
    true
}

/// One venue profile row from `config/venues.toml`.
///
/// The TOML shape of a [`crate::venues::VenueProfile`]. `instrument` is the
/// column name used on array-of-tables rows so it does not collide with the
/// top-level `venues` key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VenueProfileConfig {
    /// The venue's MIC.
    pub mic: String,
    /// Trading currency used to express notional on this venue.
    pub currency: String,
    /// Default tick size for instruments that do not override it.
    pub default_tick_size: f64,
    /// Default lot size for instruments that do not override it.
    pub default_lot_size: u32,
    /// Trading sessions, in venue-local time.
    pub sessions: Vec<VenueSessionConfig>,
    /// Order types the venue accepts.
    pub order_types: Vec<String>,
    /// Time-in-force values the venue accepts.
    pub time_in_force: Vec<String>,
    /// Market-data entitlement status for this account.
    #[serde(default)]
    pub entitlement: EntitlementStatus,
    /// Calendar identifier.
    pub calendar_id: String,
}

/// One session row from `config/venues.toml`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VenueSessionConfig {
    /// Which kind of session this is.
    pub kind: SessionKind,
    /// Inclusive start as `"HH:MM"` in venue-local time.
    pub start_local: String,
    /// Exclusive end as `"HH:MM"` in venue-local time.
    pub end_local: String,
    /// The venue's fixed UTC offset in seconds, east positive.
    pub offset_secs: i32,
}

impl VenueSessionConfig {
    fn parse_clock(raw: &str) -> Option<(u32, u32)> {
        let (h, m) = raw.trim().split_once(':')?;
        let h: u32 = h.trim().parse().ok()?;
        let m: u32 = m.trim().parse().ok()?;
        Some((h, m))
    }

    /// Convert to the model type, or explain what is wrong.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigValidationError::InvalidVenueProfile`] naming the first
    /// field that cannot be parsed.
    pub fn to_session(&self) -> Result<VenueSession, ConfigValidationError> {
        let start = Self::parse_clock(&self.start_local).ok_or_else(|| {
            ConfigValidationError::InvalidVenueProfile {
                mic: String::new(),
                reason: format!("session start {:?} is not HH:MM", self.start_local),
            }
        })?;
        let end = Self::parse_clock(&self.end_local).ok_or_else(|| {
            ConfigValidationError::InvalidVenueProfile {
                mic: String::new(),
                reason: format!("session end {:?} is not HH:MM", self.end_local),
            }
        })?;
        let offset = chrono::FixedOffset::east_opt(self.offset_secs).ok_or_else(|| {
            ConfigValidationError::InvalidVenueProfile {
                mic: String::new(),
                reason: format!("offset {} is out of range", self.offset_secs),
            }
        })?;

        Ok(VenueSession {
            kind: self.kind,
            start_local: start,
            end_local: end,
            offset,
        })
    }
}

/// One FX rate row from `config/fx.toml`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FxConfig {
    /// The currency every notional is normalised into.
    pub base_currency: String,
    /// The oldest rate that is still usable, in seconds.
    pub max_rate_age_secs: u64,
    /// The rates themselves.
    #[serde(default)]
    pub rates: Vec<FxRateConfig>,
}

/// Top-level application configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    /// Configuration version (git describe --tags --dirty at build time).
    /// Recorded on every Decision and Order for reproducibility.
    #[serde(default = "default_config_version")]
    pub config_version: String,
    pub trading_mode: TradingMode,
    #[serde(default)]
    pub enable_virtual_exchange: bool,
    #[serde(default)]
    pub market_data_mode: MarketDataMode,
    /// News fixture to replay when `market_data_mode = replay` (SS-18).
    #[serde(default)]
    pub replay_fixture: Option<PathBuf>,
    /// Seed for deterministic quote generation during replay (SS-18).
    #[serde(default = "default_replay_seed")]
    pub replay_seed: u64,
    pub feeds: FeedConfig,
    pub risk: RiskConfig,
    /// Strategy thresholds, from `config/strategy.toml`'s `[strategy]` (SS-52).
    #[serde(default)]
    pub strategy: StrategyConfig,
    #[serde(default)]
    pub pre_trade: PreTradeConfig,
    /// Scoring backend and per-event deadline (SS-25).
    #[serde(default)]
    pub scorer: ScorerConfig,
    /// Risk-governor limits (SS-22). See [`GovernorConfig`] for why these
    /// numbers are scenario choices, not spec values.
    #[serde(default)]
    pub risk_governor: GovernorConfig,
    #[serde(default)]
    pub circuit_breaker: CircuitBreakerConfig,
    #[serde(default)]
    pub latency_targets: LatencyTargets,
    #[serde(default)]
    pub news_keywords: Vec<String>,
    #[serde(default)]
    pub instruments: Vec<InstrumentConfig>,
    /// Venue profiles, from `config/venues.toml` (SS-10).
    #[serde(default)]
    pub venues: Vec<VenueProfileConfig>,
    /// Document source registry rows, from config/sources.toml (SS-65).
    #[serde(default)]
    pub sources: Vec<SourceConfig>,
    /// FX configuration, from `config/fx.toml` (SS-10).
    #[serde(default)]
    pub fx: Option<FxConfig>,
    /// Virtual exchange configuration, from `config/strategy.toml`'s
    /// `[profiles.virtual_exchange]` (SS-19).
    #[serde(default)]
    pub virtual_exchange: VirtualExchangeConfig,
    /// Maximum age of a briefing in hours before it is considered stale
    /// (SS-69 / D4). A briefing older than this causes NO-BUY with
    /// `BRIEFING_STALE`; a missing briefing causes `BRIEFING_MISSING`.
    #[serde(default = "default_max_briefing_age_hours")]
    pub max_briefing_age_hours: u64,
    /// Per-process token required for sandbox injection (SS-40 / W4).
    /// Read from `POC_SANDBOX_TOKEN` at startup. When unset, sandbox
    /// injection is refused with `BadToken`.
    #[serde(default)]
    pub sandbox_token: Option<String>,
}

fn default_max_briefing_age_hours() -> u64 {
    24
}

fn default_replay_seed() -> u64 {
    42
}

fn default_config_version() -> String {
    // At build time, this could be set via build.rs or env var.
    // For now, use a placeholder that gets replaced by build script.
    option_env!("POC_CONFIG_VERSION")
        .unwrap_or("dev")
        .to_string()
}

impl Default for AppConfig {
    /// Built-in defaults, used when the `config/` files are absent.
    fn default() -> Self {
        Self {
            config_version: default_config_version(),
            trading_mode: TradingMode::Paper,
            enable_virtual_exchange: false,
            market_data_mode: MarketDataMode::Live,
            replay_fixture: Some(PathBuf::from("data/fixtures/strategy_replay.jsonl")),
            replay_seed: default_replay_seed(),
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
            strategy: StrategyConfig::default(),
            sources: Vec::new(),
            pre_trade: PreTradeConfig::default(),
            scorer: ScorerConfig::default(),
            risk_governor: GovernorConfig::default(),
            circuit_breaker: CircuitBreakerConfig::default(),
            latency_targets: LatencyTargets::default(),
            news_keywords: vec![],
            instruments: crate::model::KNOWN_SYMBOLS
                .iter()
                .map(|s| InstrumentConfig {
                    symbol: (*s).to_string(),
                    name: format!("{s} (auto-generated)"),
                    exchange: "XNAS".into(),
                    currency: "USD".into(),
                    isin: None,
                    // No `as_of`: the built-in fallback is not an audited
                    // selection, so every row is fail-closed until a real
                    // `config/instruments.toml` is shipped (SS-8, spec §6).
                    source: Some("default-universe".into()),
                    as_of: None,
                    allow: true,
                    exclusion_reason: None,
                    min_price: 0.0,
                    min_avg_daily_volume: 0.0,
                    // No tick or lot either: the built-in fallback is reference
                    // data that the identity model (SS-10) rejects rather than
                    // rounding against a zero.
                    tick_size: None,
                    lot_size: None,
                    instrument_type: InstrumentType::Equity,
                    calendar_id: None,
                    aliases: vec![],
                    corporate_action: CorporateActionState::None,
                })
                .collect(),
            venues: Vec::new(),
            fx: None,
            virtual_exchange: VirtualExchangeConfig::default(),
            max_briefing_age_hours: default_max_briefing_age_hours(),
            sandbox_token: None,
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
        default_value = "config/strategy.toml,config/risk.toml,config/instruments.toml,config/venues.toml,config/fx.toml,config/sources.toml"
    )]
    pub config: Vec<String>,

    /// Replace the watchlist from the CLI instead of using the configured one.
    #[arg(long, value_delimiter = ',')]
    pub symbols: Option<Vec<String>>,

    /// Run in capture-only mode (no order submission, produces status report).
    #[arg(long, default_value_t = false)]
    pub capture_only: bool,

    /// Duration of capture session in seconds (for capture-only mode).
    #[arg(long, default_value_t = 0)]
    pub capture_duration_secs: u64,

    /// Path to a JSONL fixture of news events for offline replay (SS-18).
    #[arg(long, value_name = "PATH")]
    pub fixture: Option<String>,

    /// Seed for deterministic quote generation during replay (SS-18).
    #[arg(long, default_value_t = 42)]
    pub seed: u64,

    /// Run the seeded demo scenario once and print a session report, then exit.
    /// No network, no broker, no capital (SS-20).
    #[arg(long, default_value_t = false)]
    pub sim: bool,

    /// Serve Prometheus metrics on `ADDR` (e.g. `127.0.0.1:9090`), then exit.
    ///
    /// Implies `--sim`: the demo session runs first, and its numbers are folded
    /// into a registry the endpoint serves, so `curl` returns real figures
    /// rather than an empty document. (SS-38)
    #[arg(long, value_name = "ADDR")]
    pub serve_metrics: Option<String>,

    /// How long to serve after the scenario completes, in seconds. `0` runs
    /// until the process is interrupted (SS-38).
    #[arg(long, default_value_t = 0)]
    pub serve_duration_secs: u64,

    /// Serve the read-only live view on `ADDR` (e.g. `127.0.0.1:8080`), then
    /// exit. Serves `/metrics` and `/healthz` alongside it, plus `/` for the
    /// page and `/events` for its event stream.
    ///
    /// Implies `--sim`: the demo session runs first, and its events are
    /// published through W1's bounded channel, so the page shows a real session
    /// rather than an empty one (SS-39).
    #[arg(long, value_name = "ADDR")]
    pub serve_view: Option<String>,

    /// Render the briefings built from a history fixture, then exit (SS-42).
    ///
    /// Point-in-time: the briefing shown is the one that existed at `--as-of`,
    /// not the one that exists now. Use with `--as-of`.
    #[arg(long, value_name = "PATH")]
    pub briefing: Option<String>,

    /// Point-in-time instant for `--briefing`, as an RFC 3339 timestamp.
    /// Defaults to now, which is the only sensible default for a live viewer
    /// and the wrong default for a replay (SS-42).
    #[arg(long, value_name = "RFC3339")]
    pub as_of: Option<String>,

    /// Restrict `--briefing` to one instrument, as `VENUE.TICKER` (SS-42).
    #[arg(long, value_name = "VENUE.TICKER")]
    pub briefing_instrument: Option<String>,

    /// Run one nightly ingestion pass (SS-67, ticket D1).
    ///
    /// Fetches new documents for every enabled source, archives them, rebuilds
    /// the briefings of the instruments that gained one and swaps the snapshot.
    /// Exits non-zero when a step fails, so a systemd timer or a cron entry can
    /// alert on it.
    ///
    /// Idempotent: a second run with no new documents does nothing and exits
    /// zero. Nothing is persisted beyond the archive and the briefing store.
    #[arg(long, default_value_t = false)]
    pub ingest: bool,

    /// Where the document archive lives (SS-67). Defaults to the audit
    /// database's directory, so one host has one data directory.
    ///
    /// One path, one database: `--ingest` writes it and `--serve-view`'s
    /// company pages read it (SS-70), so a host that runs both names it once
    /// rather than through two flags that could disagree.
    #[arg(long, value_name = "PATH")]
    pub archive: Option<String>,

    /// Serve the sandbox injection endpoint on `ADDR` (e.g. `127.0.0.1:9091`),
    /// then exit. Runs the engine with sandbox mode enabled so synthetic events
    /// pushed through `POST /sandbox/inject` flow through the same decision path
    /// as real feed events (SS-40 / W4).
    ///
    /// Requires `POC_SANDBOX_TOKEN` to be set; every injection must carry it.
    /// Only accepts connections from loopback. Rejects requests when live is
    /// armed or the broker backend is not the virtual exchange (SS-40).
    #[arg(long, value_name = "ADDR")]
    pub serve_sandbox: Option<String>,

    /// Rebuild every instrument rather than only the ones that gained a
    /// document. For a first run, or after a schema change.
    #[arg(long, default_value_t = false)]
    pub ingest_full: bool,

    /// Pretend it is this instant for the market-hours guard, as RFC 3339.
    ///
    /// Not a debug knob. The guard makes the only runnable instant one
    /// *outside* the configured session, so without this a nightly job could
    /// never be exercised on a machine that is awake during market hours.
    #[arg(long, value_name = "RFC3339")]
    pub ingest_now: Option<String>,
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
        let cfg = builder
            .add_source(
                config::Environment::with_prefix("POC")
                    .separator("__")
                    .try_parsing(true),
            )
            .build()?
            .try_deserialize::<Self>()?;

        // Validate after loading (fail-closed, secrets from env only)
        cfg.validate()
            .map_err(|e| config::ConfigError::Message(e.to_string()))?;
        Ok(cfg)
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
        // SS-18: a fixture path implies offline replay mode.
        if let Some(path) = &cli.fixture {
            self.market_data_mode = MarketDataMode::Replay;
            self.replay_fixture = Some(PathBuf::from(path));
        }
        self.replay_seed = cli.seed;
        self
    }

    /// Whether the vt exchange simulator may be used for stress testing.
    #[must_use]
    pub const fn uses_virtual_exchange(&self) -> bool {
        self.enable_virtual_exchange
    }

    /// Validate configuration after loading (fail-closed).
    ///
    /// Checks:
    /// 1. Paper is the default trading mode (fail-closed).
    /// 2. Live mode requires explicit arming via `POC_ARM_LIVE`.
    /// 3. Secrets (api_key) must come from environment variables, not config files.
    /// 4. Required config sections are present.
    /// 5. The instrument universe is unambiguous (SS-8).
    ///
    /// # Errors
    ///
    /// Returns a descriptive error if validation fails.
    pub fn validate(&self) -> Result<(), ConfigValidationError> {
        // 1. Paper is the only safe default (fail-closed)
        if self.trading_mode == TradingMode::Live && !live_arming_present() {
            return Err(ConfigValidationError::LiveRequiresArming);
        }

        // 2. Secrets must come from environment, not config files.
        // The config crate with try_parsing(true) will parse `api_key = ""` as empty string.
        // We check that api_key is not set in the config file (empty string means it was explicitly set to empty).
        if let Some(news_key) = &self.feeds.news.api_key
            && !news_key.is_empty()
        {
            return Err(ConfigValidationError::SecretInConfigFile {
                field: "feeds.news.api_key".to_string(),
            });
        }
        if let Some(quote_key) = &self.feeds.quotes.api_key
            && !quote_key.is_empty()
        {
            return Err(ConfigValidationError::SecretInConfigFile {
                field: "feeds.quotes.api_key".to_string(),
            });
        }

        // 3. Instruments list must not be empty
        if self.instruments.is_empty() {
            return Err(ConfigValidationError::EmptyInstrumentsList);
        }

        // 4. The universe must be unambiguous: one ticker per instrument, and
        // every row must name one. A duplicate would make the allowlist a
        // silent coin flip (spec §10). Row-level problems do not abort
        // startup — they fail that row closed, see `universe::Allowlist`.
        crate::universe::Allowlist::build(&self.instruments)?;

        // 4. Risk limits must be positive
        if self.risk.max_positions == 0 {
            return Err(ConfigValidationError::InvalidRiskLimit {
                field: "risk.max_positions".to_string(),
            });
        }
        if self.risk.max_shares == 0 {
            return Err(ConfigValidationError::InvalidRiskLimit {
                field: "risk.max_shares".to_string(),
            });
        }

        // 5. Duplicate tickers in the instrument universe. `Allowlist::build` above
        // also rejects them, so this runs first only to report the symbol by
        // name rather than through the allowlist wrapper (SS-8).
        let mut seen = std::collections::HashSet::new();
        for instr in &self.instruments {
            if !seen.insert(&instr.symbol) {
                return Err(ConfigValidationError::DuplicateInstrument {
                    symbol: instr.symbol.clone(),
                });
            }
        }

        // 6. Venue profiles must parse and validate. A malformed profile is a
        // hard stop: instruments would otherwise resolve against venue rules
        // that were never checked (SS-10).
        self.venue_registry()?;

        // 7. The scoring section must name a backend that exists. Selecting
        // `encoder` or `llm` before it is built refuses to start rather than
        // silently degrading to another backend (SS-25 AC2).
        if let Err(reason) = self.scorer.validate() {
            return Err(ConfigValidationError::InvalidScorerConfig { reason });
        }

        // 8. The risk governor must have room to trade. A zero buying power is
        // a config typo, and refusing every order looks like a broken venue.
        if let Err(reason) = self.risk_governor.validate() {
            return Err(ConfigValidationError::InvalidGovernorConfig { reason });
        }

        // 9. The strategy thresholds must be usable. An empty category allowlist
        // would refuse every event, which looks like a broken feed.
        if let Err(reason) = self.strategy.validate() {
            return Err(ConfigValidationError::InvalidStrategyConfig { reason });
        }

        // 10. The document source registry must be internally consistent. An
        // unapproved or malformed source refuses to start: an archive of
        // documents we may not hold, discovered later, is worse than a
        // startup failure (SS-65 AC3).
        if let Err(reason) = validate_sources(&self.sources) {
            return Err(ConfigValidationError::InvalidSourceRegistry { reason });
        }

        Ok(())
    }

    /// Build the venue registry from `config/venues.toml` (SS-10).
    ///
    /// # Errors
    ///
    /// Returns [`ConfigValidationError::InvalidVenueProfile`] when a row cannot
    /// be parsed or fails [`crate::venues::VenueProfile::validate`].
    pub fn venue_registry(&self) -> Result<crate::venues::VenueRegistry, ConfigValidationError> {
        let mut profiles = Vec::with_capacity(self.venues.len());
        for row in &self.venues {
            profiles.push(self.venue_profile(row)?);
        }
        let registry = crate::venues::VenueRegistry::build(&profiles);

        // A profile that failed validation is a config bug the operator must
        // fix. Dropping it silently would make that venue's instruments
        // unresolvable — fail-closed, but invisibly so (SS-10).
        if let Some(rejected) = registry.rejected().first() {
            return Err(ConfigValidationError::InvalidVenueProfile {
                mic: rejected.mic.clone(),
                reason: rejected.reason.clone(),
            });
        }
        Ok(registry)
    }

    fn venue_profile(
        &self,
        row: &VenueProfileConfig,
    ) -> Result<crate::venues::VenueProfile, ConfigValidationError> {
        let mic = row.mic.trim().to_ascii_uppercase();
        let invalid = |reason: String| ConfigValidationError::InvalidVenueProfile {
            mic: mic.clone(),
            reason,
        };

        let currency =
            Currency::parse(&row.currency).map_err(|err| invalid(format!("currency: {err}")))?;
        let default_tick_size = TickSize::parse(row.default_tick_size)
            .map_err(|err| invalid(format!("tick size: {err}")))?;
        let default_lot_size = LotSize::parse(row.default_lot_size)
            .map_err(|err| invalid(format!("lot size: {err}")))?;
        let sessions = row
            .sessions
            .iter()
            .map(|session| session.to_session())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| invalid(format!("session: {err}")))?;

        let order_types = row
            .order_types
            .iter()
            .map(|name| {
                parse_order_type(name).ok_or_else(|| invalid(format!("order type: {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let time_in_force = row
            .time_in_force
            .iter()
            .map(|name| {
                parse_time_in_force(name).ok_or_else(|| invalid(format!("time in force: {name}")))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let venue_mic = VenueMic::parse(&mic).map_err(|err| invalid(format!("MIC: {err}")))?;

        Ok(crate::venues::VenueProfile {
            mic: venue_mic,
            currency,
            default_tick_size,
            default_lot_size,
            sessions,
            order_types,
            time_in_force,
            entitlement: row.entitlement,
            calendar_id: row.calendar_id.trim().to_string(),
        })
    }

    /// Build the FX cache from `config/fx.toml` (SS-10).
    ///
    /// Returns the cache and how many rate rows were rejected. A rejected row
    /// is not stored, so its currency fails closed on conversion.
    #[must_use]
    pub fn fx_cache(&self) -> (crate::fx::FxRateCache, crate::fx::FxCoverage) {
        let Some(fx) = &self.fx else {
            return (
                crate::fx::FxRateCache::new(
                    Currency::parse("DKK").expect("DKK is a valid currency"),
                    std::time::Duration::from_secs(3_600),
                    Vec::new(),
                )
                .expect("an empty FX cache is always constructible"),
                crate::fx::FxCoverage::default(),
            );
        };

        let base = Currency::parse(&fx.base_currency)
            .unwrap_or_else(|_| Currency::parse("DKK").expect("DKK is a valid currency"));
        let max_age = std::time::Duration::from_secs(fx.max_rate_age_secs);
        crate::fx::build_from_config(base, max_age, &fx.rates)
    }
}

/// Parse an order-type name from config.
fn parse_order_type(raw: &str) -> Option<OrderTypeSupport> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "MARKET" => Some(OrderTypeSupport::Market),
        "LIMIT" => Some(OrderTypeSupport::Limit),
        "STOP" => Some(OrderTypeSupport::Stop),
        "STOP_LIMIT" | "STOPLIMIT" => Some(OrderTypeSupport::StopLimit),
        _ => None,
    }
}

/// Parse a time-in-force name from config.
fn parse_time_in_force(raw: &str) -> Option<TimeInForceSupport> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "DAY" => Some(TimeInForceSupport::Day),
        "GTC" => Some(TimeInForceSupport::Gtc),
        "GTD" => Some(TimeInForceSupport::Gtd),
        "IOC" => Some(TimeInForceSupport::Ioc),
        "FOK" => Some(TimeInForceSupport::Fok),
        _ => None,
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigValidationError {
    #[error("live trading mode requires POC_ARM_LIVE=1 in the same shell (spec §10)")]
    LiveRequiresArming,
    #[error(
        "secret '{field}' must be set via environment variable (POC_...), not in config file (spec §4)"
    )]
    SecretInConfigFile { field: String },
    #[error("instruments list cannot be empty (spec §11)")]
    EmptyInstrumentsList,
    #[error("invalid risk limit for '{field}': must be positive")]
    InvalidRiskLimit { field: String },
    /// A venue profile row could not be parsed or validated (SS-10).
    #[error("invalid venue profile for '{mic}': {reason}")]
    InvalidVenueProfile { mic: String, reason: String },
    #[error("duplicate instrument symbol '{symbol}' in universe (spec §10)")]
    DuplicateInstrument { symbol: String },
    /// The universe could not be built (SS-8).
    #[error(transparent)]
    Universe(#[from] crate::universe::AllowlistError),
    /// The `[scorer]` section is invalid (SS-25).
    #[error("invalid scorer configuration: {reason}")]
    InvalidScorerConfig { reason: String },

    /// The `[risk_governor]` section is invalid (SS-22).
    #[error("invalid risk governor configuration: {reason}")]
    InvalidGovernorConfig { reason: String },

    /// The `[strategy]` section is invalid (SS-52).
    #[error("invalid strategy configuration: {reason}")]
    InvalidStrategyConfig { reason: String },

    /// The document source registry is invalid (SS-65).
    #[error("invalid document source registry: {reason}")]
    InvalidSourceRegistry { reason: String },
}

/// Validate the document source registry rows (SS-65).
///
/// A row is *valid config* when its fields are complete and its verdict is
/// approved. An empty registry is valid and means no source has been
/// registered yet: nothing can be stored, and the coverage report says so.
///
/// A free function rather than a method because Vec is foreign: the orphan
/// rule blocks an inherent impl, and a newtype wrapper for a config slice
/// would be a type that exists only to satisfy the borrow checker.
///
/// # Errors
///
/// Returns the first problem found, naming the source, so a refused startup
/// points at the row to fix.
pub fn validate_sources(sources: &[SourceConfig]) -> Result<(), String> {
    for source in sources {
        let errors = crate::sources::validate_source(source);
        if let Some(first) = errors.first() {
            return Err(first.to_string());
        }
    }
    Ok(())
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

fn default_max_limit_slippage_pct() -> f64 {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A well-formed, allowed row.
    fn row(symbol: &str) -> InstrumentConfig {
        InstrumentConfig {
            symbol: symbol.to_string(),
            name: format!("{symbol} A/S"),
            exchange: "XCSE".into(),
            currency: "DKK".into(),
            isin: None,
            source: Some("test-source".into()),
            as_of: Some("2026-01-05T00:00:00Z".to_string()),
            allow: true,
            exclusion_reason: None,
            min_price: 10.0,
            min_avg_daily_volume: 5_000_000.0,
            tick_size: Some(0.01),
            lot_size: Some(1),
            instrument_type: crate::model::instrument::InstrumentType::Equity,
            calendar_id: None,
            aliases: vec![],
            corporate_action: crate::model::instrument::CorporateActionState::None,
        }
    }

    fn config_with(instruments: Vec<InstrumentConfig>) -> AppConfig {
        AppConfig {
            instruments,
            ..AppConfig::default()
        }
    }

    /// AC2: the default section is valid, so existing configs keep starting.
    #[test]
    fn the_default_scorer_section_is_valid() {
        ScorerConfig::default()
            .validate()
            .expect("the defaults must be a usable configuration");
    }

    /// AC2: selecting a backend that does not exist refuses to start rather
    /// than silently degrading to another one.
    #[test]
    fn selecting_an_unimplemented_backend_is_refused() {
        for backend in [ScorerBackend::Encoder, ScorerBackend::Llm] {
            let config = ScorerConfig {
                backend,
                ..ScorerConfig::default()
            };
            let err = config
                .validate()
                .expect_err("an unimplemented backend must be refused");
            assert!(
                err.contains(config.backend.as_str()),
                "the error must name the backend: {err}"
            );
        }
    }

    /// AC2: the refusal reaches startup through `AppConfig::validate`, so a bad
    /// section cannot be loaded by any caller that skips the section check.
    #[test]
    fn an_unimplemented_backend_aborts_config_validation() {
        let config = AppConfig {
            scorer: ScorerConfig {
                backend: ScorerBackend::Llm,
                ..ScorerConfig::default()
            },
            ..AppConfig::default()
        };

        let err = config
            .validate()
            .expect_err("an unimplemented backend must abort startup");
        assert!(
            matches!(err, ConfigValidationError::InvalidScorerConfig { .. }),
            "got: {err}"
        );
        assert!(err.to_string().contains("llm"), "got: {err}");
    }

    /// A zero deadline is refused at start-up, and the accessor clamps it to 1 ms
    /// rather than 0. A 0 ms `Duration` makes `timeout` return before the
    /// backend runs at all, which would look like a broken backend.
    #[test]
    fn a_zero_deadline_is_refused_and_clamped() {
        // `validate` refuses a zero so start-up fails loudly; `deadline()` would
        // otherwise clamp it to 1 ms and the system would look broken instead.
        let config = ScorerConfig {
            deadline_ms: 0,
            ..ScorerConfig::default()
        };
        assert!(config.validate().is_err());
        assert_eq!(config.deadline(), Duration::from_millis(1));
    }

    /// AC1: an ambiguous universe aborts startup. Config validation is the
    /// gate `AppConfig::load` runs, so this is the "fails startup" half.
    #[test]
    fn a_duplicate_ticker_aborts_config_validation() {
        let config = config_with(vec![row("AAPL"), row("AAPL")]);

        let err = config
            .validate()
            .expect_err("a duplicate ticker must abort validation");
        assert!(
            matches!(err, ConfigValidationError::Universe(_)),
            "got: {err}"
        );
        assert!(err.to_string().contains("AAPL"), "got: {err}");
    }

    /// AC1: row-level problems do not abort startup - they fail that row
    /// closed, which is the other permitted behaviour.
    #[test]
    fn a_row_without_provenance_still_lets_the_rest_of_the_universe_load() {
        let config = config_with(vec![
            InstrumentConfig {
                source: None,
                ..row("AAPL")
            },
            row("MSFT"),
        ]);

        config
            .validate()
            .expect("a missing-provenance row must not abort startup");

        let allowlist =
            crate::universe::Allowlist::build(&config.instruments).expect("the universe builds");
        assert!(!allowlist.lookup("AAPL").is_allowed());
        assert_eq!(
            allowlist.lookup("MSFT"),
            crate::universe::UniverseStatus::Allowed
        );
    }

    /// AC3: the shipped universe must carry provenance on every row, or the
    /// whole POC universe fails closed.
    #[test]
    fn the_built_in_universe_carries_provenance_on_every_row() {
        let config = AppConfig::default();

        for cfg in &config.instruments {
            assert!(cfg.source.is_some(), "{} has no source", cfg.symbol);
            // No `as_of` by design: the built-in fallback is not an audited
            // selection, so it fails closed until `config/instruments.toml` is
            // loaded. Shipping a date in code would fake provenance.
        }

        let allowlist =
            crate::universe::Allowlist::build(&config.instruments).expect("the universe builds");
        assert_eq!(
            allowlist.coverage().total_rows,
            config.instruments.len(),
            "the built-in universe covers every row"
        );
    }
}
