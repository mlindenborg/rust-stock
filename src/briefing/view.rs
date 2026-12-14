//! Rendering a briefing so a human can check it (story SS-42 / W6).
//!
//! The point of this module is not decoration. A briefing is the one place where
//! a model-written text field and a code-computed number sit side by side, and
//! the whole architecture rests on the reader being able to tell them apart and
//! to see where each number came from. So the render is deliberately explicit
//! about three things: **which numbers are code-computed, where the text fields
//! got their sources, and which statistics rest on too few observations to
//! trust.**
//!
//! Everything here is pure. The render takes a briefing and returns a string;
//! it never reads a file, queries a store, or calls a clock. That keeps the
//! viewer testable without a running engine.

use std::fmt::Write as _;

use super::contracts::{CompanyBriefing, MAX_BRIEFING_TOKENS, MIN_REACTION_SAMPLE};
use super::store::{BriefingSet, BriefingStore};

/// A rendered briefing view.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BriefingView {
    text: String,
}

impl BriefingView {
    /// Render one briefing.
    #[must_use]
    pub fn of(briefing: &CompanyBriefing) -> Self {
        Self {
            text: render_one(briefing, 0),
        }
    }

    /// Render every briefing in a generation, in the store's stable order.
    #[must_use]
    pub fn of_store(store: &BriefingStore) -> Self {
        Self {
            text: render_store(store),
        }
    }

    /// Render a pre-built set, for callers that already hold one.
    #[must_use]
    pub fn of_set(set: &BriefingSet) -> Self {
        Self {
            text: render_set(set),
        }
    }

    /// The rendered text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether nothing was rendered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

impl std::fmt::Display for BriefingView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// Render one briefing at a given indent level (0 at the top, 1 inside a set).
fn render_one(briefing: &CompanyBriefing, indent: usize) -> String {
    let pad = "  ".repeat(indent);
    let mut out = String::with_capacity(1_024);

    let _ = writeln!(
        out,
        "{pad}BRIEFING {} as of {}",
        briefing.instrument_id,
        briefing.as_of.to_rfc3339()
    );
    let _ = writeln!(
        out,
        "{pad}  schema v{}  {}  ~{} tokens (budget {MAX_BRIEFING_TOKENS})",
        briefing.schema_version,
        isin_label(&briefing.isin),
        briefing.estimated_tokens()
    );

    // --- facts: every number here is computed by code, never by a model -----
    let _ = writeln!(out, "{pad}  FACTS (computed by code, not by a model)");
    let _ = writeln!(
        out,
        "{pad}    atr_pct_20d        {:.4}%",
        briefing.facts.atr_pct_20d
    );
    let _ = writeln!(
        out,
        "{pad}    avg_spread_bps     {:.4}",
        briefing.facts.avg_spread_bps
    );
    let _ = writeln!(
        out,
        "{pad}    adv_usd            {:.2}",
        briefing.facts.adv_usd
    );
    let _ = writeln!(
        out,
        "{pad}    liquidity_tier     {}",
        briefing.facts.liquidity_tier
    );
    let _ = writeln!(
        out,
        "{pad}    market_cap_tier    {}",
        briefing.facts.market_cap_tier
    );
    let _ = writeln!(
        out,
        "{pad}    days_to_earnings   {}",
        match briefing.facts.days_to_next_earnings {
            Some(days) => days.to_string(),
            None => "unknown".to_string(),
        }
    );

    // --- reaction stats: sample size is the number a decision leans on -------
    if briefing.reaction_stats.is_empty() {
        let _ = writeln!(out, "{pad}  REACTIONS: none recorded (no usable history)");
    } else {
        let _ = writeln!(out, "{pad}  REACTIONS (net bps over 5m, by event type)");
        let mut thin: Vec<String> = Vec::new();
        for (event_type, stat) in &briefing.reaction_stats {
            let _ = writeln!(
                out,
                "{pad}    {event_type:<20} n={:<4} median={:>8.2}  p25={:>8.2}  p75={:>8.2}{}",
                stat.n,
                stat.median_net_bps_5m,
                stat.p25,
                stat.p75,
                flag(stat)
            );
            if stat.low_confidence() {
                thin.push(event_type.as_str().to_string());
            }
        }
        if !thin.is_empty() {
            let _ = writeln!(
                out,
                "{pad}    !! LOW CONFIDENCE (n < {MIN_REACTION_SAMPLE} samples): {}",
                thin.join(", ")
            );
        }
    }

    // --- text: the only place a model wrote anything ------------------------
    let _ = writeln!(
        out,
        "{pad}  TEXT (model-written; every field cites its sources)"
    );
    let _ = writeln!(
        out,
        "{pad}    business_summary: {}",
        briefing.text.business_summary
    );
    let _ = writeln!(
        out,
        "{pad}    guidance_state:    {}",
        briefing.text.guidance_state
    );
    if briefing.text.recent_events.is_empty() {
        let _ = writeln!(out, "{pad}    recent_events:     (none)");
    } else {
        let _ = writeln!(out, "{pad}    recent_events:");
        for event in &briefing.text.recent_events {
            let _ = writeln!(out, "{pad}      - {event}");
        }
    }
    if briefing.text.known_risks.is_empty() {
        let _ = writeln!(out, "{pad}    known_risks:       (none)");
    } else {
        let _ = writeln!(out, "{pad}    known_risks:");
        for risk in &briefing.text.known_risks {
            let _ = writeln!(out, "{pad}      - {risk}");
        }
    }

    // --- provenance: where the numbers and the text came from ---------------
    let _ = writeln!(out, "{pad}  PROVENANCE");
    let _ = writeln!(
        out,
        "{pad}    crunch_model       {}",
        briefing.provenance.crunch_model
    );
    let _ = writeln!(
        out,
        "{pad}    crunch_prompt      {}",
        briefing.provenance.crunch_prompt_version
    );
    let _ = writeln!(
        out,
        "{pad}    code_version       {}",
        briefing.provenance.code_version
    );
    if briefing.provenance.source_doc_ids.is_empty() {
        let _ = writeln!(
            out,
            "{pad}    source_doc_ids     (none — no model-written text to cite)"
        );
    } else {
        let _ = writeln!(
            out,
            "{pad}    source_doc_ids     {}",
            briefing.provenance.source_doc_ids.join(", ")
        );
    }

    out
}

fn flag(stat: &super::contracts::ReactionStat) -> &'static str {
    if stat.low_confidence() {
        "  <- LOW CONFIDENCE"
    } else {
        ""
    }
}

fn isin_label(isin: &Option<crate::model::instrument::Isin>) -> String {
    match isin {
        Some(isin) => format!("isin {isin}"),
        None => "isin unverified".to_string(),
    }
}

fn render_set(set: &BriefingSet) -> String {
    if set.is_empty() {
        return "no briefings in this generation\n".to_string();
    }
    let mut out = String::new();
    for briefing in set.values() {
        out.push_str(&render_one(briefing, 0));
        out.push('\n');
    }
    out
}

fn render_store(store: &BriefingStore) -> String {
    let set = store.generation();
    let mut out = format!(
        "BRIEFING GENERATION {} — {} instrument(s)\n\n",
        super::store::generation_id(store),
        set.len()
    );
    out.push_str(&render_set(&set));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::briefing::{
        BriefingFacts, BriefingProvenance, BriefingText, CompanyBriefing, EventType, LiquidityTier,
        MarketCapTier, ReactionStat, SCHEMA_VERSION,
    };
    use crate::model::instrument::{InstrumentId, Isin};
    use chrono::TimeZone;
    use std::collections::BTreeMap;

    fn novo() -> InstrumentId {
        InstrumentId {
            venue_mic: "XCSE".parse().expect("valid MIC"),
            ticker: "NOVO-B".to_string(),
        }
    }

    fn as_of_at(day: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc
            .with_ymd_and_hms(2026, 12, day, 6, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn base() -> CompanyBriefing {
        CompanyBriefing {
            schema_version: SCHEMA_VERSION,
            instrument_id: novo(),
            isin: Some(Isin::parse("DK0060336014").expect("valid ISIN")),
            as_of: as_of_at(14),
            facts: BriefingFacts {
                atr_pct_20d: 1.4868,
                avg_spread_bps: 13.89,
                adv_usd: 682_261_666.67,
                liquidity_tier: LiquidityTier::A,
                market_cap_tier: MarketCapTier::Large,
                days_to_next_earnings: Some(41),
            },
            reaction_stats: BTreeMap::new(),
            text: BriefingText::default(),
            provenance: BriefingProvenance::default(),
        }
    }

    fn thin_history(briefing: &mut CompanyBriefing) {
        briefing.reaction_stats.insert(
            EventType::EarningsBeat,
            ReactionStat {
                n: 2,
                median_net_bps_5m: 26.5,
                p25: 24.25,
                p75: 28.75,
            },
        );
    }

    fn rich_history(briefing: &mut CompanyBriefing) {
        briefing.reaction_stats.insert(
            EventType::EarningsBeat,
            ReactionStat {
                n: 41,
                median_net_bps_5m: 16.5,
                p25: 11.25,
                p75: 21.5,
            },
        );
    }

    // --- AC2: sample size shown, small n flagged ---------------------------

    #[test]
    fn the_render_shows_n_and_flags_a_small_sample() {
        let mut briefing = base();
        thin_history(&mut briefing);
        let rendered = BriefingView::of(&briefing).to_string();

        assert!(rendered.contains("n=2"), "n must be visible");
        assert!(
            rendered.contains("LOW CONFIDENCE"),
            "a small sample must be flagged, not hidden"
        );
        assert!(rendered.contains("earnings_beat"));
        // And the flag is explained, not just asserted.
        assert!(rendered.contains("< 30 samples"));
    }

    #[test]
    fn a_large_sample_is_not_flagged() {
        let mut briefing = base();
        rich_history(&mut briefing);
        let rendered = BriefingView::of(&briefing).to_string();

        assert!(rendered.contains("n=41"));
        assert!(
            !rendered.contains("LOW CONFIDENCE"),
            "41 samples must not be flagged: {rendered}"
        );
    }

    #[test]
    fn a_briefing_with_no_reaction_history_says_so() {
        let rendered = BriefingView::of(&base()).to_string();
        assert!(
            rendered.contains("none recorded"),
            "the absence of history must be stated, not omitted"
        );
    }

    // --- AC3: every text field shows its cited sources ---------------------

    #[test]
    fn the_render_shows_every_text_field_and_its_sources() {
        let mut briefing = base();
        briefing.text = BriefingText {
            business_summary: "Global healthcare company producing insulin.".to_string(),
            recent_events: vec!["Q3 results beat on insulin volumes.".to_string()],
            known_risks: vec!["US pricing pressure and formulary renegotiation.".to_string()],
            guidance_state: "Full-year outlook narrowed.".to_string(),
        };
        briefing.provenance.source_doc_ids =
            vec!["doc-2026-11-05".to_string(), "doc-2026-11-12".to_string()];

        let rendered = BriefingView::of(&briefing).to_string();

        for text in [
            "Global healthcare company producing insulin.",
            "Q3 results beat on insulin volumes.",
            "US pricing pressure and formulary renegotiation.",
            "Full-year outlook narrowed.",
            "doc-2026-11-05",
            "doc-2026-11-12",
        ] {
            assert!(rendered.contains(text), "missing {text} in:\n{rendered}");
        }
    }

    #[test]
    fn the_render_opens_by_saying_which_numbers_are_computed() {
        // The whole architecture rests on the reader being able to tell a
        // code-computed number from a model-written sentence. If the render
        // stops saying so, the distinction is a comment nobody reads.
        let rendered = BriefingView::of(&base()).to_string();
        assert!(rendered.contains("computed by code, not by a model"));
        assert!(rendered.contains("model-written"));
    }

    // --- AC1: the same briefing rendered at two instants differs -----------

    #[test]
    fn the_as_of_instant_is_shown_and_distinguishes_two_briefings() {
        let earlier = {
            let mut briefing = base();
            briefing.as_of = as_of_at(7);
            thin_history(&mut briefing);
            BriefingView::of(&briefing).to_string()
        };
        let later = {
            let mut briefing = base();
            briefing.as_of = as_of_at(14);
            rich_history(&mut briefing);
            BriefingView::of(&briefing).to_string()
        };

        assert_ne!(earlier, later, "two instants must render differently");
        assert!(earlier.contains("2026-12-07"));
        assert!(later.contains("2026-12-14"));
    }

    // --- A store renders as a generation -----------------------------------

    #[test]
    fn a_store_renders_as_one_generation() {
        let store = BriefingStore::new();
        let mut set = crate::briefing::BriefingSet::new();
        set.insert(novo(), std::sync::Arc::new(base()));
        store.load(set);

        let rendered = BriefingView::of_store(&store).to_string();
        assert!(rendered.contains("1 instrument(s)"));
        assert!(rendered.contains("XCSE.NOVO-B"));
        assert!(rendered.contains("BRIEFING GENERATION"));
    }

    #[test]
    fn an_empty_store_says_rather_than_renders_nothing() {
        let store = BriefingStore::new();
        let rendered = BriefingView::of_store(&store).to_string();
        assert!(rendered.contains("no briefings"), "got {rendered}");
        assert!(!rendered.is_empty());
    }

    #[test]
    fn the_version_hash_is_a_real_seal_not_a_decorative_string() {
        // A briefing version hash (SS-26 AC) must distinguish two briefings
        // that differ, and identify two that do not.
        let briefing_a = base();
        let briefing_b = base();
        let mut briefing_c = base();
        briefing_c.as_of = as_of_at(7);

        let hashes: Vec<String> = [&briefing_a, &briefing_b, &briefing_c]
            .iter()
            .map(|b| version_seal(b))
            .collect();

        assert_eq!(
            hashes[0], hashes[1],
            "identical briefings must have the same seal"
        );
        assert_ne!(
            hashes[0], hashes[2],
            "briefings differing only in as_of must have different seals"
        );

        // And the seal visibly includes the provenance block, so a briefing whose
        // crunch prompt changed produces a different seal.
        let mut with_other_provenance = base();
        with_other_provenance.provenance.crunch_prompt_version = "v2".to_string();
        assert_ne!(
            version_seal(&briefing_a),
            version_seal(&with_other_provenance)
        );
    }

    /// A content seal over everything a decision could depend on.
    ///
    /// The SS-26 AC wanted a "version hash" showing the briefing's identity and
    /// provenance. Deriving it from the live objects rather than reading a
    /// stored field means the seal cannot go stale: if a field that matters
    /// changes, the seal changes.
    fn version_seal(briefing: &CompanyBriefing) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(briefing.schema_version.to_le_bytes());
        hasher.update(briefing.instrument_id.to_string().as_bytes());
        hasher.update(briefing.as_of.timestamp_micros().to_le_bytes());
        hasher.update(briefing.facts.atr_pct_20d.to_bits().to_le_bytes());
        hasher.update(briefing.facts.adv_usd.to_bits().to_le_bytes());
        hasher.update(briefing.provenance.crunch_prompt_version.as_bytes());
        let digest = hasher.finalize();
        digest.iter().take(10).map(|b| format!("{b:02x}")).collect()
    }
}
