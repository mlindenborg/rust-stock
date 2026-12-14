//! Versioned, point-in-time [`CompanyBriefing`] contract (addendum 2 §2.3).
//!
//! This module is **types only**. The builder that computes `facts` and
//! `reaction_stats` from price history is SS-27 (L3), the offline text-crunch
//! pipeline is SS-28 (L4), and the `ArcSwap` snapshot plus refresh task are also
//! SS-27. Nothing here reads a file or computes a statistical number.
//!
//! The two rules that shape the contract:
//!
//! 1. **Every number comes from code, never from a model.** A briefing is only
//!    a carrier: `facts` and `reaction_stats` are computed deterministically
//!    before the briefing exists, and `text` is never allowed to influence a
//!    number. That is why `text` fields are capped by word count and must cite
//!    their sources.
//! 2. **Point-in-time.** `as_of` is mandatory and a briefing is only ever valid
//!    for the instant it was frozen at. A replay at time T must use the version
//!    that existed at T (SS-27); nothing in this module caches or mutates a
//!    briefing after construction.

pub mod contracts;

pub use contracts::{
    BriefingError, BriefingFacts, BriefingProvenance, BriefingText, CompanyBriefing, EventType,
    LiquidityTier, MAX_BRIEFING_TOKENS, MIN_REACTION_SAMPLE, MarketCapTier, ReactionStat,
    SCHEMA_VERSION,
};
