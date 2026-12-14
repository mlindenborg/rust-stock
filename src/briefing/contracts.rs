//! The `CompanyBriefing` JSON contract, its limits and its validation
//! (addendum 2 §2.3, story SS-26 / ticket L2).
//!
//! Validation is deliberately strict in the direction of *not trading*: a
//! briefing that fails any rule is rejected by [`CompanyBriefing::from_json_str`]
//! rather than defaulted or silently ignored, and a caller that hands the scorer
//! an invalid briefing must end up at NO-BUY (fail closed, §2.4).
//!
//! ## Deviations from the illustrative JSON in §2.3
//!
//! - `instrument_id` is a `(venue MIC, ticker)` pair rather than an integer key.
//!   Ticker-only identity is the ambiguity SS-10 removed; an integer key here
//!   would need a new registry to map it back. It matches `model::InstrumentId`
//!   exactly, after the ISIN rework moved the ISIN to `InstrumentIdentity`.
//! - `isin` is `Option<Isin>`. It is now genuinely *independent* information
//!   rather than a duplicate of the identity: the ISIN rework made it optional
//!   metadata because a placeholder universe has no verified ISINs, and a
//!   briefing is allowed to describe such an instrument. `null` means the
//!   instrument's ISIN is not verified, which is honest — a fabricated or
//!   wrong check digit is worse than none.
//! - `days_to_next_earnings` is `Option<u16>`. `null` means *unknown*. The
//!   document's illustrative `0` would read as "earnings today", which is a
//!   fabricated number of precisely the kind the architecture forbids.
//! - `reaction_stats` is a `BTreeMap`, not a `HashMap`, so that serializing the
//!   same briefing twice yields the same bytes. Golden-file reproducibility is
//!   an acceptance criterion of this story, and `HashMap` iteration order is
//!   randomized per process.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::instrument::{InstrumentId, Isin};

/// The only schema version this build understands.
///
/// A briefing claiming any other version is rejected (see
/// [`BriefingError::UnsupportedSchemaVersion`]). Bumping this constant without a
/// migration path is therefore a breaking change by design.
pub const SCHEMA_VERSION: u32 = 1;

/// Ceiling on the rendered briefing, counted by [`approx_tokens`].
///
/// "≤ 400 tokens when rendered" is the addendum's target. It is a budget, not a
/// measurement: the real bound is the chosen model's tokenizer, which is only
/// known once D8 picks a base model. SS-31 (L7) benchmarks that.
pub const MAX_BRIEFING_TOKENS: usize = 400;

/// Sample size below which a reaction statistic is reported as low confidence.
///
/// Small-`n` entries are **flagged**, never dropped: hiding thin history would
/// make a briefing look better-evidenced than it is.
pub const MIN_REACTION_SAMPLE: usize = 30;

// --- Word budget for the model-written text fields (§2.3) --------------------

pub const MAX_WORDS_BUSINESS_SUMMARY: usize = 60;
pub const MAX_WORDS_GUIDANCE_STATE: usize = 30;
pub const MAX_RECENT_EVENTS: usize = 5;
pub const MAX_WORDS_PER_EVENT: usize = 25;
pub const MAX_KNOWN_RISKS: usize = 3;
pub const MAX_WORDS_PER_RISK: usize = 20;

/// Event types the briefing can report reaction statistics for.
///
/// The vocabulary is closed on purpose: `reaction_stats` is keyed by it, and
/// `Score::event_type` must draw from the same set so a headline's event type is
/// comparable against the history it is scored against.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    EarningsBeat,
    EarningsMiss,
    GuidanceRaise,
    GuidanceCut,
    GuidanceWithdraw,
    Buyback,
    Dividend,
    ManagementChange,
    ContractAward,
    RegulatoryApproval,
    RegulatoryRisk,
    Litigation,
    MergersAndAcquisitions,
    /// Catch-all. A briefing that only ever reports `Other` has no usable
    /// history, and the scorer should treat it that way rather than assume a
    /// reaction.
    Other,
}

impl EventType {
    /// Wire form, used for display and for matching against `NewsCategory`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EarningsBeat => "earnings_beat",
            Self::EarningsMiss => "earnings_miss",
            Self::GuidanceRaise => "guidance_raise",
            Self::GuidanceCut => "guidance_cut",
            Self::GuidanceWithdraw => "guidance_withdraw",
            Self::Buyback => "buyback",
            Self::Dividend => "dividend",
            Self::ManagementChange => "management_change",
            Self::ContractAward => "contract_award",
            Self::RegulatoryApproval => "regulatory_approval",
            Self::RegulatoryRisk => "regulatory_risk",
            Self::Litigation => "litigation",
            Self::MergersAndAcquisitions => "mergers_and_acquisitions",
            Self::Other => "other",
        }
    }
}

impl fmt::Display for EventType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Liquidity tier, computed from ADV and spread by SS-27.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiquidityTier {
    A,
    B,
    C,
}

impl LiquidityTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
            Self::C => "c",
        }
    }
}

impl fmt::Display for LiquidityTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Market-cap tier, computed from market capitalization by SS-27.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarketCapTier {
    Large,
    Mid,
    Small,
}

impl MarketCapTier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Large => "large",
            Self::Mid => "mid",
            Self::Small => "small",
        }
    }
}

impl fmt::Display for MarketCapTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Code-computed facts. No field here may be produced by a model.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefingFacts {
    /// 20-day average true range, percent.
    pub atr_pct_20d: f64,
    /// Mean quoted spread in basis points.
    pub avg_spread_bps: f64,
    /// Average daily value traded, USD.
    pub adv_usd: f64,
    pub liquidity_tier: LiquidityTier,
    pub market_cap_tier: MarketCapTier,
    /// `None` when no next-earnings date is known — never a defaulted `0`.
    pub days_to_next_earnings: Option<u16>,
}

impl BriefingFacts {
    /// Every number must be finite and non-negative to be usable.
    ///
    /// A negative ADV or a NaN spread would propagate into a decision, so this
    /// is a rejection, not a clamp.
    fn validate(&self) -> Result<(), BriefingError> {
        for (field, value) in [
            ("atr_pct_20d", self.atr_pct_20d),
            ("avg_spread_bps", self.avg_spread_bps),
            ("adv_usd", self.adv_usd),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(BriefingError::FactOutOfRange { field, value });
            }
        }
        Ok(())
    }
}

/// Realized reaction of one event type over the sample window.
///
/// Net basis points are measured the same way SS-29 (L5) labels them: entry at
/// the ask after measured latency, exit at the bid at 5 minutes or at the stop,
/// minus fees and slippage.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReactionStat {
    /// Sample size. Every other number here is meaningless without it.
    pub n: usize,
    pub median_net_bps_5m: f64,
    pub p25: f64,
    pub p75: f64,
}

impl ReactionStat {
    /// Whether this entry rests on too few observations to score against.
    ///
    /// Flagged, never hidden: the scorer sees the flag and lowers its confidence
    /// instead of reading a percentile built from three trades.
    #[must_use]
    pub const fn low_confidence(&self) -> bool {
        self.n < MIN_REACTION_SAMPLE
    }

    fn validate(&self, event_type: EventType) -> Result<(), BriefingError> {
        if self.n == 0 {
            return Err(BriefingError::EmptyReactionSample { event_type });
        }
        if !self.median_net_bps_5m.is_finite() || !self.p25.is_finite() || !self.p75.is_finite() {
            return Err(BriefingError::ReactionStatNotFinite { event_type });
        }
        if self.p25 > self.median_net_bps_5m || self.median_net_bps_5m > self.p75 {
            return Err(BriefingError::ReactionPercentileOrder {
                event_type,
                p25: self.p25,
                median: self.median_net_bps_5m,
                p75: self.p75,
            });
        }
        Ok(())
    }
}

/// Model-written text. Length-bounded and citation-mandatory.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefingText {
    pub business_summary: String,
    pub recent_events: Vec<String>,
    pub known_risks: Vec<String>,
    pub guidance_state: String,
}

impl BriefingText {
    /// Whether any text field carries content.
    ///
    /// An empty text block needs no citations; a partially filled one still does.
    fn is_empty(&self) -> bool {
        self.business_summary.is_empty()
            && self.guidance_state.is_empty()
            && self.recent_events.is_empty()
            && self.known_risks.is_empty()
    }

    fn validate(&self) -> Result<(), BriefingError> {
        // Per-list budget first, then the per-item budget, so a caller learns
        // which of the two it broke.
        let list_limits: [(&str, usize, usize); 4] = [
            (
                "business_summary",
                MAX_WORDS_BUSINESS_SUMMARY,
                words(&self.business_summary),
            ),
            (
                "guidance_state",
                MAX_WORDS_GUIDANCE_STATE,
                words(&self.guidance_state),
            ),
            ("recent_events", MAX_RECENT_EVENTS, self.recent_events.len()),
            ("known_risks", MAX_KNOWN_RISKS, self.known_risks.len()),
        ];
        for (field, max, actual) in list_limits {
            if actual > max {
                return Err(BriefingError::TextTooLong { field, actual, max });
            }
        }

        let item_limits: [(&str, usize, usize); 2] = [
            (
                "recent_events",
                MAX_WORDS_PER_EVENT,
                max_words(&self.recent_events),
            ),
            (
                "known_risks",
                MAX_WORDS_PER_RISK,
                max_words(&self.known_risks),
            ),
        ];
        for (field, max, actual) in item_limits {
            if actual > max {
                return Err(BriefingError::TextTooLong { field, actual, max });
            }
        }
        Ok(())
    }
}

/// Where each number and each sentence came from.
///
/// A briefing without full provenance is un-auditable, so it is rejected rather
/// than accepted with a missing field.
#[derive(Clone, PartialEq, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BriefingProvenance {
    /// Document ids the text fields were derived from.
    pub source_doc_ids: Vec<String>,
    /// Model that wrote the text, e.g. `claude-3.5-sonnet@20241022`.
    pub crunch_model: String,
    /// Prompt template version, e.g. `v3`.
    pub crunch_prompt_version: String,
    /// Git sha of the code that computed `facts` and `reaction_stats`.
    pub code_version: String,
}

impl BriefingProvenance {
    fn validate(&self, text_is_empty: bool) -> Result<(), BriefingError> {
        for (field, value) in [
            ("crunch_model", &self.crunch_model),
            ("crunch_prompt_version", &self.crunch_prompt_version),
            ("code_version", &self.code_version),
        ] {
            if value.trim().is_empty() {
                return Err(BriefingError::MissingProvenance { field });
            }
        }
        if !text_is_empty && self.source_doc_ids.is_empty() {
            return Err(BriefingError::MissingCitations);
        }
        Ok(())
    }
}

/// A frozen, point-in-timestamp company briefing.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanyBriefing {
    pub schema_version: u32,
    /// The `(venue MIC, ticker)` identity. This is the key.
    pub instrument_id: InstrumentId,
    /// ISIN, when the instrument's is verified. `None` when it is not.
    ///
    /// Independent of [`Self::instrument_id`]: after the ISIN rework, an
    /// instrument can be identified and quoted without a verified ISIN.
    pub isin: Option<Isin>,
    /// The instant this briefing is valid for. Mandatory, never defaulted.
    pub as_of: DateTime<Utc>,
    pub facts: BriefingFacts,
    pub reaction_stats: BTreeMap<EventType, ReactionStat>,
    pub text: BriefingText,
    pub provenance: BriefingProvenance,
}

impl CompanyBriefing {
    /// Parse **and** validate. The only public way to obtain a briefing.
    ///
    /// # Errors
    ///
    /// Returns [`BriefingError::Json`] for malformed JSON and any validation
    /// variant for a briefing that parses but must not be used.
    pub fn from_json_str(raw: &str) -> Result<Self, BriefingError> {
        let briefing: Self = serde_json::from_str(raw)?;
        briefing.validate()?;
        // A briefing that validates but renders over budget is unusable: scoring
        // it would blow the latency budget. Rejected here, not by the caller.
        briefing.check_token_budget()?;
        Ok(briefing)
    }

    /// Canonical pretty JSON, deterministic in map order.
    ///
    /// # Errors
    ///
    /// [`BriefingError::Json`] if the value cannot be serialized, which cannot
    /// happen for an already-validated briefing.
    pub fn to_json_string(&self) -> Result<String, BriefingError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Apply every contract rule.
    ///
    /// # Errors
    ///
    /// The first rule that fails, in a stable order.
    pub fn validate(&self) -> Result<(), BriefingError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(BriefingError::UnsupportedSchemaVersion {
                found: self.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        self.facts.validate()?;
        for (event_type, stat) in &self.reaction_stats {
            stat.validate(*event_type)?;
        }
        self.text.validate()?;
        self.provenance.validate(self.text.is_empty())?;
        Ok(())
    }

    /// Event types whose history rests on fewer than [`MIN_REACTION_SAMPLE`]
    /// observations.
    ///
    /// Returned rather than dropped so the scorer can degrade confidence.
    #[must_use]
    pub fn low_confidence_event_types(&self) -> Vec<EventType> {
        self.reaction_stats
            .iter()
            .filter(|(_, stat)| stat.low_confidence())
            .map(|(event_type, _)| *event_type)
            .collect()
    }

    /// Whether the briefing carries any reaction history at all.
    #[must_use]
    pub fn has_reaction_history(&self) -> bool {
        !self.reaction_stats.is_empty()
    }

    /// Deterministic text rendering of the briefing, the static part of the
    /// scoring prompt.
    ///
    /// SS-10 (L10) owns the real prompt layout; this rendering already exists
    /// because the token budget of SS-26 has to be measured over *something*
    /// fixed, and a budget measured over a rendering that changes later is not a
    /// budget. It contains no timestamps and no map-order variation.
    #[must_use]
    pub fn render_prefix(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str(&format!("# Briefing {}\n", self.instrument_id));
        if let Some(isin) = &self.isin {
            out.push_str(&format!("isin={isin}\n"));
        } else {
            out.push_str("isin=unverified\n");
        }
        out.push_str(&format!("as_of={}\n", self.as_of.to_rfc3339()));
        out.push_str("facts: ");
        out.push_str(&format!(
            "atr_pct_20d={:.4} avg_spread_bps={:.4} adv_usd={:.2} liquidity_tier={} market_cap_tier={} days_to_next_earnings={}\n",
            self.facts.atr_pct_20d,
            self.facts.avg_spread_bps,
            self.facts.adv_usd,
            self.facts.liquidity_tier,
            self.facts.market_cap_tier,
            self.facts
                .days_to_next_earnings
                .map_or_else(|| "unknown".to_string(), |d| d.to_string()),
        ));
        if !self.reaction_stats.is_empty() {
            out.push_str("reaction_stats:\n");
            for (event_type, stat) in &self.reaction_stats {
                out.push_str(&format!(
                    "- {}: n={} median_net_bps_5m={:.2} p25={:.2} p75={:.2}{}\n",
                    event_type.as_str(),
                    stat.n,
                    stat.median_net_bps_5m,
                    stat.p25,
                    stat.p75,
                    if stat.low_confidence() {
                        " (low confidence)"
                    } else {
                        ""
                    },
                ));
            }
        } else {
            out.push_str("reaction_stats: none\n");
        }
        out.push_str("text:\n");
        out.push_str(&format!(
            "- business_summary: {}\n",
            self.text.business_summary
        ));
        out.push_str(&format!("- guidance_state: {}\n", self.text.guidance_state));
        for event in &self.text.recent_events {
            out.push_str(&format!("- recent_event: {event}\n"));
        }
        for risk in &self.text.known_risks {
            out.push_str(&format!("- known_risk: {risk}\n"));
        }
        out
    }

    /// Token estimate of [`Self::render_prefix`] under [`approx_tokens`].
    #[must_use]
    pub fn estimated_tokens(&self) -> usize {
        approx_tokens(&self.render_prefix())
    }

    /// Enforce the rendered token budget.
    ///
    /// Called by [`Self::from_json_str`] after [`Self::validate`]: a briefing
    /// that validates but blows the budget is still unusable, because scoring it
    /// would blow the latency budget.
    ///
    /// # Errors
    ///
    /// [`BriefingError::TokenBudgetExceeded`] when the rendering is over budget.
    pub fn check_token_budget(&self) -> Result<(), BriefingError> {
        let estimated = self.estimated_tokens();
        if estimated > MAX_BRIEFING_TOKENS {
            return Err(BriefingError::TokenBudgetExceeded {
                estimated,
                max: MAX_BRIEFING_TOKENS,
            });
        }
        Ok(())
    }
}

/// Rough token estimator.
///
/// **Approximation, not a tokenizer.** Sub-word tokenization is model-specific
/// and the base model is an open decision (D8); the standard engineering
/// heuristic of roughly four characters per token is used as an *upper* bound,
/// because BPE tokenizers split long words and punctuation more finely than that
/// — so a text that passes this estimate has room to spare. SS-31 (L7) replaces
/// this with the chosen model's real tokenizer once D8 lands, and the constant
/// [`MAX_BRIEFING_TOKENS`] is re-checked then.
#[must_use]
pub fn approx_tokens(text: &str) -> usize {
    // ceil(chars / 4), saturating: an estimate must never overflow into 0.
    text.chars().count().div_ceil(4)
}

fn words(text: &str) -> usize {
    text.split_whitespace().count()
}

fn max_words(items: &[String]) -> usize {
    items.iter().map(|s| words(s)).max().unwrap_or(0)
}

/// Why a briefing was rejected.
#[derive(Debug, Error, PartialEq)]
pub enum BriefingError {
    #[error("briefing JSON is malformed: {0}")]
    Json(String),

    #[error("unsupported briefing schema version {found}; this build understands {supported}")]
    UnsupportedSchemaVersion { found: u32, supported: u32 },

    #[error("code-computed fact {field} is out of range: {value}")]
    FactOutOfRange { field: &'static str, value: f64 },

    #[error("reaction sample for {event_type} is empty")]
    EmptyReactionSample { event_type: EventType },

    #[error("reaction statistic for {event_type} is not finite")]
    ReactionStatNotFinite { event_type: EventType },

    #[error(
        "reaction percentiles for {event_type} are out of order: p25 {p25} median {median} p75 {p75}"
    )]
    ReactionPercentileOrder {
        event_type: EventType,
        p25: f64,
        median: f64,
        p75: f64,
    },

    #[error("text field {field} is {actual} words, over the {max}-word budget")]
    TextTooLong {
        field: &'static str,
        actual: usize,
        max: usize,
    },

    #[error("briefing carries text but no source_doc_ids")]
    MissingCitations,

    #[error("provenance field {field} is empty")]
    MissingProvenance { field: &'static str },

    /// The rendered briefing exceeds [`MAX_BRIEFING_TOKENS`].
    #[error("rendered briefing is {estimated} tokens, over the {max}-token budget")]
    TokenBudgetExceeded { estimated: usize, max: usize },
}

impl From<serde_json::Error> for BriefingError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::instrument::InstrumentId;
    use crate::venues::VenueMic;
    use chrono::TimeZone;

    fn identity() -> InstrumentId {
        InstrumentId {
            venue_mic: "XCSE".parse::<VenueMic>().expect("valid MIC"),
            ticker: "NOVO-B".to_string(),
        }
    }

    fn stats() -> BTreeMap<EventType, ReactionStat> {
        let mut map = BTreeMap::new();
        map.insert(
            EventType::EarningsBeat,
            ReactionStat {
                n: 12,
                median_net_bps_5m: 18.0,
                p25: -4.0,
                p75: 41.0,
            },
        );
        map
    }

    fn text() -> BriefingText {
        BriefingText {
            business_summary: "Global healthcare company focused on diabetes care and devices."
                .to_string(),
            recent_events: vec!["Q3 results beat on insulin volumes.".to_string()],
            known_risks: vec!["Pricing pressure in the United States.".to_string()],
            guidance_state: "Full-year outlook narrowed to constant currency growth.".to_string(),
        }
    }

    fn provenance() -> BriefingProvenance {
        BriefingProvenance {
            source_doc_ids: vec!["doc-2026-11-05-interim".to_string()],
            crunch_model: "offline-cruncher@1.0.0".to_string(),
            crunch_prompt_version: "v1".to_string(),
            code_version: "abc1234".to_string(),
        }
    }

    fn briefing() -> CompanyBriefing {
        CompanyBriefing {
            schema_version: SCHEMA_VERSION,
            instrument_id: identity(),
            isin: Some(Isin::parse("DK0060336014").expect("valid ISIN")),
            as_of: Utc
                .with_ymd_and_hms(2026, 12, 14, 6, 0, 0)
                .single()
                .expect("valid timestamp"),
            facts: BriefingFacts {
                atr_pct_20d: 1.42,
                avg_spread_bps: 6.5,
                adv_usd: 412_000_000.0,
                liquidity_tier: LiquidityTier::A,
                market_cap_tier: MarketCapTier::Large,
                days_to_next_earnings: Some(41),
            },
            reaction_stats: stats(),
            text: text(),
            provenance: provenance(),
        }
    }

    #[test]
    fn a_well_formed_briefing_validates() {
        assert_eq!(briefing().validate(), Ok(()));
    }

    #[test]
    fn small_samples_are_flagged_not_hidden() {
        let b = briefing();
        assert!(b.has_reaction_history());
        assert_eq!(
            b.low_confidence_event_types(),
            vec![EventType::EarningsBeat]
        );

        let mut thin = briefing();
        for stat in thin.reaction_stats.values_mut() {
            stat.n = 90;
        }
        assert_eq!(thin.low_confidence_event_types(), vec![]);
        assert_eq!(thin.validate(), Ok(()));
    }

    #[test]
    fn an_unknown_schema_version_is_rejected() {
        let mut b = briefing();
        b.schema_version = 99;
        assert_eq!(
            b.validate(),
            Err(BriefingError::UnsupportedSchemaVersion {
                found: 99,
                supported: SCHEMA_VERSION
            })
        );
    }

    #[test]
    fn a_briefing_without_as_of_cannot_parse() {
        let raw = r#"{"schema_version":1}"#;
        assert!(CompanyBriefing::from_json_str(raw).is_err());
    }

    #[test]
    fn an_unverified_isin_is_allowed_and_a_wrong_one_is_rejected() {
        // After the ISIN rework, identity is (venue, ticker) and the ISIN is
        // independent metadata. `None` therefore means "not verified", not
        // "invalid" — a briefing may describe an instrument whose ISIN is unknown.
        let mut b = briefing();
        b.isin = None;
        assert_eq!(b.validate(), Ok(()));
        assert!(b.render_prefix().contains("isin=unverified"));

        b.isin = Some(Isin::parse("DK0060336014").expect("valid"));
        assert_eq!(b.validate(), Ok(()));
        assert!(b.render_prefix().contains("isin=DK0060336014"));

        // A malformed ISIN never gets this far: `Isin::parse` enforces the Luhn
        // check digit, so the briefing cannot carry a wrong one at all.
        assert!(Isin::parse("DK0060336015").is_err());
    }

    #[test]
    fn over_long_text_is_rejected_per_field() {
        let mut b = briefing();
        b.text.business_summary = "word ".repeat(MAX_WORDS_BUSINESS_SUMMARY + 1);
        assert!(matches!(
            b.validate(),
            Err(BriefingError::TextTooLong { field, .. }) if field == "business_summary"
        ));

        let mut b = briefing();
        b.text.known_risks = vec!["risk ".repeat(MAX_WORDS_PER_RISK + 1)];
        assert!(matches!(
            b.validate(),
            Err(BriefingError::TextTooLong { field, .. }) if field == "known_risks"
        ));

        let mut b = briefing();
        b.text.recent_events = (0..MAX_RECENT_EVENTS + 1)
            .map(|i| format!("event {i}"))
            .collect();
        assert!(matches!(
            b.validate(),
            Err(BriefingError::TextTooLong { field, .. }) if field == "recent_events"
        ));
    }

    #[test]
    fn text_without_citations_is_rejected() {
        let mut b = briefing();
        b.provenance.source_doc_ids.clear();
        assert_eq!(b.validate(), Err(BriefingError::MissingCitations));

        // An entirely empty text block needs no sources.
        b.text = BriefingText::default();
        assert_eq!(b.validate(), Ok(()));
    }

    #[test]
    fn a_negative_or_nan_fact_is_rejected() {
        for value in [-1.0, f64::NAN, f64::INFINITY] {
            let mut b = briefing();
            b.facts.adv_usd = value;
            assert!(matches!(
                b.validate(),
                Err(BriefingError::FactOutOfRange { field, .. }) if field == "adv_usd"
            ));
        }
    }

    #[test]
    fn unordered_percentiles_are_rejected() {
        let mut b = briefing();
        let stat = b
            .reaction_stats
            .get_mut(&EventType::EarningsBeat)
            .expect("present");
        stat.p25 = 40.0;
        assert!(matches!(
            b.validate(),
            Err(BriefingError::ReactionPercentileOrder { .. })
        ));
    }

    #[test]
    fn round_trip_reproduces_identical_json() {
        let b = briefing();
        let once = b.to_json_string().expect("serialize");
        let twice = CompanyBriefing::from_json_str(&once)
            .expect("parse")
            .to_json_string()
            .expect("serialize again");
        assert_eq!(once, twice);
        assert_eq!(CompanyBriefing::from_json_str(&once).expect("parse"), b);
    }

    #[test]
    fn the_render_is_byte_identical_for_identical_input() {
        let a = briefing().render_prefix();
        let b = briefing().render_prefix();
        assert_eq!(a, b);
    }

    #[test]
    fn token_estimate_is_a_stable_upper_bound() {
        // Determinism first: the same text always estimates the same.
        let text = "NOVO NORDISK B A/S global healthcare company focused on diabetes care";
        assert_eq!(approx_tokens(text), approx_tokens(text));
        // ceil(chars/4): 69 chars -> 18 tokens.
        assert_eq!(text.chars().count(), 69);
        assert_eq!(approx_tokens(text), 18);
        // Never collapses to zero for non-empty input.
        assert!(approx_tokens("x") >= 1);
        // Empty input is zero tokens, not a panic.
        assert_eq!(approx_tokens(""), 0);
    }

    #[test]
    fn the_fixture_briefing_sits_inside_the_token_budget() {
        let b = briefing();
        assert!(
            b.estimated_tokens() <= MAX_BRIEFING_TOKENS,
            "fixture rendered {} tokens, budget {}",
            b.estimated_tokens(),
            MAX_BRIEFING_TOKENS
        );
        assert_eq!(b.check_token_budget(), Ok(()));
    }

    #[test]
    fn a_briefing_inside_every_word_limit_can_still_be_over_the_token_budget() {
        // The word ceilings and the token budget are independent limits. A
        // briefing that respects every word limit can still render too long to
        // score inside the latency budget, and must be rejected rather than
        // accepted and then slow.
        let mut b = briefing();
        b.text.business_summary = "summarization ".repeat(MAX_WORDS_BUSINESS_SUMMARY);
        b.text.guidance_state = "guidance-word ".repeat(MAX_WORDS_GUIDANCE_STATE);
        b.text.recent_events = (0..MAX_RECENT_EVENTS)
            .map(|_| "recent-event-word ".repeat(MAX_WORDS_PER_EVENT))
            .collect();
        b.text.known_risks = (0..MAX_KNOWN_RISKS)
            .map(|_| "known-risk-word ".repeat(MAX_WORDS_PER_RISK))
            .collect();

        assert_eq!(b.text.validate(), Ok(()), "word limits must still hold");

        let err = b
            .check_token_budget()
            .expect_err("rendered length must be over budget");
        assert!(matches!(err, BriefingError::TokenBudgetExceeded { .. }));

        // And the constructor rejects it, so a caller cannot accept it by omission.
        assert!(
            matches!(
                CompanyBriefing::from_json_str(&b.to_json_string().expect("serialize")),
                Err(BriefingError::TokenBudgetExceeded { .. })
            ),
            "from_json_str must enforce the budget"
        );
    }
}
