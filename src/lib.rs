//! # rust_news_trading_poc
//!
//! A small, measurable Rust application that:
//! 1. Captures news and quote streams,
//! 2. Evaluates a deterministic rule set on each qualifying event,
//! 3. Submits orders (paper by default), and
//! 4. Manages exits with a five-minute maximum holding target.
//!
//! ## Safety defaults
//!
//! - Paper trading only unless explicitly armed for live via config plus the
//!   arming procedure (spec §10).
//! - No ML anywhere in the critical path during the POC.
//! - All latency targets are measured application-side only (spec §9).
//!
//! ## Module map (spec §11)
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`model`] | Domain types: event, quote, decision, order, position, symbol, instrument identity |
//! | [`feeds`] | News and market-data capture, plus the reconnect policy |
//! | [`venues`] | Venue profiles: MIC, sessions, tick and lot-size rules (SS-10) |
//! | [`fx`] | FX rates into the base currency, with staleness (SS-10) |
//! | [`cache`] | Instrument reference data and precomputed feature snapshots |
<<<<<<< HEAD
//! | [`briefing`] | `CompanyBriefing` contract, its code-computed builder, and the lock-free store (SS-26, SS-27) |
//! | [`scoring`] | Score request/outcome contract across the scoring seam (SS-26), plus the L7 inference benchmark matrix |
//! | [`strategy`] | Symbol resolution, event qualification, deterministic evaluation |
//! | [`risk`] | Hard sizing limits, pre-trade market checks, circuit breaker |
//! | [`execution`] | Broker and provider-adapter seams, order tracking, idempotency |
//! | [`positions`] | Position tracking and the exit policy |
//! | [`persistence`] | Audit schema and the off-critical-path writer |
//! | [`capture`]   | Append-only JSONL sinks, schema-versioned writers, parquet export stub |
//! | [`telemetry`] | Latency percentiles and structured logging |
//! | [`config`] | File + environment configuration |
//! | [`clock`] | Monotonic timestamps for durations |
//! | [`engine`] | The event loop that orders the layers |
//!
//! See `README.md` for deviations from spec §11.

pub mod baselines;
pub mod bias;
pub mod briefing;
pub mod cache;
pub mod capture;
pub mod clock;
pub mod company;
pub mod config;
pub mod engine;
pub mod execution;
pub mod explain;
pub mod feeds;
/// FX conversion into the base currency, with rate staleness (SS-10).
pub mod fx;
pub mod ingest;
pub mod labels;
pub mod model;
pub mod persistence;
pub mod playground;
pub mod positions;
pub mod promotion;
pub mod publish;
pub mod risk;
pub mod sandbox;
/// Scoring contract: what crosses the scoring boundary (SS-26).
pub mod scoring;
/// One-shot demo run mode and its session report (SS-20).
pub mod sim;
pub mod sources;
pub mod strategy;
pub mod telemetry;
pub mod training;
/// Allowlist lookup — allowed / excluded / unknown (SS-8).
pub mod universe;
/// Venue profiles: MIC, sessions, tick and lot-size rules (SS-10).
pub mod venues;
pub mod view;
pub mod walkforward;

pub use briefing::{
    BriefingStore, CompanyBriefing, EventType, MAX_BRIEFING_TOKENS, SCHEMA_VERSION,
};
pub use config::{AppConfig, CliConfig, ConfigValidationError, TradingMode};
pub use engine::Engine;
pub use execution::{Broker, PaperBroker, VirtualExchange, VirtualExchangeConfig};
pub use feeds::market_data::{HttpQuoteFeed, MarketDataFeed, MarketDataOptions};
pub use feeds::news::{HttpPollFeed, NewsFeed, NewsFeedOptions};
pub use feeds::replay::{DeterministicQuoteFeed, FixtureNewsFeed};
pub use labels::{CostAssumptions, LabelAssumptions, LabelStats, NetReturnLabel, build_dataset};
pub use model::{
    KNOWN_SYMBOLS, NewsCategory, NewsEvent, Order, OrderSide, OrderStatus, OrderType, Position,
    Quote, RuleDecision, Sentiment, Symbol,
};
pub use scoring::{Score, ScoreOutcome, ScoreRequest};
pub use strategy::Evaluator;
pub use telemetry::metric_registry::{
    DECISION_TO_ORDER_SUBMIT_MS, NEWS_EVENT_AGE_MS, NEWS_RECEIVE_TO_DECISION_MS,
    STAGE_CACHE_LOOKUP_MS, STAGE_RULES_MS,
};
pub use universe::{Allowlist, Coverage, Provenance, UniverseStatus};

/// Crate version, for startup logs and `--version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
