//! Versioned, point-in-time [`CompanyBriefing`] contract (addendum 2 §2.3).
//!
//! The contract types live in [`contracts`] and the raw inputs they are computed
//! from live in [`history`]; [`build`] turns one into the other with pure
//! arithmetic, and [`store`] holds the current generation behind an
//! `ArcSwap` so that a refresh never blocks the scoring path.
//!
//! The rule that shapes every module:
//!
//! **Every number comes from code, never from a model.** A briefing is only a
//! carrier. `facts` and `reaction_stats` are computed deterministically from
//! price history before the briefing exists, and `text` is never allowed to
//! influence a number. That is why `text` fields are capped by word count and
//! must cite their sources.
//!
//! **Point-in-time.** `as_of` is mandatory, and a briefing is only ever valid
//! for the instant it was frozen at. A replay at time T must use the version
//! that existed at T; [`build::filter_history`] is the single place where that
//! rule is enforced, so it cannot be half-applied.

pub mod build;
pub mod contracts;
pub mod crunch;
pub mod fixture;
pub mod history;
pub mod spotcheck;
pub mod store;
pub mod view;

pub use build::{
    ATR_WINDOW_DAYS, FxToUsd, InstrumentHistory, REACTION_LOOKBACK_DAYS, adv_usd, atr_pct,
    avg_spread_bps, classify_liquidity, classify_market_cap, compute_facts, compute_reaction_stats,
    daily_bar_is_available, days_to_next_earnings, filter_history, percentile_stats,
};
pub use contracts::{
    BriefingError, BriefingFacts, BriefingProvenance, BriefingText, CompanyBriefing, EventType,
    LiquidityTier, MAX_BRIEFING_TOKENS, MIN_REACTION_SAMPLE, MarketCapTier, ReactionStat,
    SCHEMA_VERSION, approx_tokens,
};
pub use crunch::{
    CrunchProvenance, DraftText, TRUNCATION_MARKER, count_words, crunch_provenance, crunch_text,
    is_empty_text, truncate_words,
};
pub use fixture::{FixtureHistory, HistoryRow};
pub use history::{
    DailyBar, EventOutcome, HistoryError, HistorySource, InstrumentMeta, QuoteSnapshot,
};
pub use spotcheck::{
    ReviewRecord, ReviewVerdict, SpotCheckReport, SpotCheckSample, build_report, draw_sample,
    render as render_spot_check,
};
pub use store::{
    BriefingSet, BriefingStore, BriefingStoreError, RefreshError, build_generation, generation_id,
    refresh_generation,
};
pub use view::BriefingView;
