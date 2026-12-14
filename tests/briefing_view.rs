//! SS-42 acceptance tests: the viewer driven end-to-end from a committed fixture.
//!
//! These live in `tests/` because they are about the *whole path* — fixture file
//! → history source → point-in-time build → render — rather than about one
//! function. Each acceptance criterion of W6 is one test here.

use rust_news_trading_poc::briefing::{
    BriefingProvenance, BriefingStore, BriefingText, BriefingView, CompanyBriefing, FixtureHistory,
    HistorySource, build_generation,
};
use rust_news_trading_poc::model::instrument::InstrumentId;

const FIXTURE: &str = "data/fixtures/briefings/history_novo_b.jsonl";

fn provenance() -> BriefingProvenance {
    BriefingProvenance {
        source_doc_ids: vec![format!("history-fixture:{FIXTURE}")],
        crunch_model: "NOT-AVAILABLE: L4 owns the text-crunch pipeline".to_string(),
        crunch_prompt_version: "n/a".to_string(),
        code_version: "ss-42@test".to_string(),
    }
}

fn novo() -> InstrumentId {
    InstrumentId {
        venue_mic: "XCSE".parse().expect("valid MIC"),
        ticker: "NOVO-B".to_string(),
    }
}

fn at(day: u32) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(&format!("2026-12-{day:02}T06:00:00Z"))
        .expect("valid")
        .with_timezone(&chrono::Utc)
}

async fn store_at(path: &str, as_of: chrono::DateTime<chrono::Utc>) -> BriefingStore {
    let history = FixtureHistory::load(path).expect("fixture loads");
    let instruments = history.instruments().await;
    assert!(
        !instruments.is_empty(),
        "the fixture must carry instruments"
    );

    let set = build_generation(
        &history,
        &instruments,
        as_of,
        &provenance(),
        &BriefingText::default(),
    )
    .await
    .expect("generation builds");

    let store = BriefingStore::new();
    store.load(set);
    store
}

// --- AC1: the briefing shown is the one that existed at the chosen time -------

#[tokio::test]
async fn a_chosen_time_selects_the_briefing_that_existed_then() {
    let earlier = store_at(FIXTURE, at(7)).await;
    let later = store_at(FIXTURE, at(14)).await;

    let earlier_briefing = earlier.get(&novo()).expect("earlier briefing");
    let later_briefing = later.get(&novo()).expect("later briefing");

    assert_eq!(earlier_briefing.as_of, at(7));
    assert_eq!(later_briefing.as_of, at(14));

    // The 8th onward is not visible on the 7th, so fewer observations count.
    let earlier_n = earlier_briefing
        .reaction_stats
        .values()
        .map(|s| s.n)
        .sum::<usize>();
    let later_n = later_briefing
        .reaction_stats
        .values()
        .map(|s| s.n)
        .sum::<usize>();
    assert!(
        earlier_n < later_n,
        "the later instant must have more history: {earlier_n} vs {later_n}"
    );

    // And the render differs, which is what a viewer's reader actually sees.
    assert_ne!(
        BriefingView::of(&earlier_briefing).to_string(),
        BriefingView::of(&later_briefing).to_string(),
        "two instants must render differently"
    );
}

#[tokio::test]
async fn a_quote_after_the_chosen_time_is_not_included() {
    // The fixture's quotes are stamped 2026-12-13T15:30..15:32, so an as-of of
    // the 13th at 15:31 must include only the first two.
    let early = store_at(FIXTURE, at(13)).await;
    let briefing = early.get(&novo()).expect("briefing");
    assert_eq!(
        briefing.facts.avg_spread_bps, 0.0,
        "no quote was visible before 2026-12-13T15:30, so no spread exists"
    );

    let later = store_at(FIXTURE, at(14)).await;
    let briefing = later.get(&novo()).expect("briefing");
    assert!(
        briefing.facts.avg_spread_bps > 0.0,
        "the quotes become visible later, so a spread exists"
    );
}

// --- AC2: sample size shown, small n flagged ---------------------------------

#[tokio::test]
async fn every_reaction_entry_shows_n_and_small_n_is_flagged() {
    let store = store_at(FIXTURE, at(14)).await;
    let view = BriefingView::of_store(&store).to_string();

    assert!(view.contains("n=12"), "the large instrument's sample size");
    assert!(view.contains("n=2"), "the thin instrument's sample size");
    assert!(
        view.contains("LOW CONFIDENCE"),
        "the thin instrument's history must be flagged"
    );
    assert!(
        view.contains("n < 30 samples"),
        "the flag must explain its threshold"
    );
}

#[tokio::test]
async fn a_thin_instrument_is_present_and_not_hidden() {
    // The fixture carries DEMANTA with two filled outcomes. A viewer that only
    // rendered confident briefings would quietly drop it.
    let store = store_at(FIXTURE, at(14)).await;
    let generated = store.generation();
    assert_eq!(generated.len(), 2, "both instruments must be present");

    let thin = InstrumentId {
        venue_mic: "XCSE".parse().expect("valid MIC"),
        ticker: "DEMANTA".to_string(),
    };
    let briefing = generated
        .get(&thin)
        .expect("the thin instrument must render");
    assert_eq!(
        briefing.reaction_stats.values().map(|s| s.n).sum::<usize>(),
        2
    );
    assert_eq!(
        briefing.low_confidence_event_types().len(),
        1,
        "its single event type must be flagged low confidence"
    );
    assert!(briefing.has_reaction_history());
}

// --- AC3: every text field shows its cited sources ---------------------------

#[tokio::test]
async fn the_view_shows_the_text_fields_and_their_sources() {
    // The committed fixture route produces no text (L4 is not built), so this
    // drives a briefing that *does* carry text plus citations, proving the render
    // displays them rather than the fixture being special-cased.
    let briefing = CompanyBriefing {
        schema_version: rust_news_trading_poc::briefing::SCHEMA_VERSION,
        instrument_id: novo(),
        isin: None,
        as_of: at(14),
        facts: rust_news_trading_poc::briefing::BriefingFacts {
            atr_pct_20d: 1.4868,
            avg_spread_bps: 13.89,
            adv_usd: 682_261_666.67,
            liquidity_tier: rust_news_trading_poc::briefing::LiquidityTier::A,
            market_cap_tier: rust_news_trading_poc::briefing::MarketCapTier::Large,
            days_to_next_earnings: Some(41),
        },
        reaction_stats: Default::default(),
        text: BriefingText {
            business_summary: "Global healthcare company producing insulin.".to_string(),
            recent_events: vec!["Q3 results beat on insulin volumes.".to_string()],
            known_risks: vec!["US pricing pressure and formulary renegotiation.".to_string()],
            guidance_state: "Full-year outlook narrowed.".to_string(),
        },
        provenance: BriefingProvenance {
            source_doc_ids: vec!["doc-2026-11-05".to_string()],
            crunch_model: "cruncher@1.0.0".to_string(),
            crunch_prompt_version: "v1".to_string(),
            code_version: "abc".to_string(),
        },
    };
    briefing
        .validate()
        .expect("a briefing with text must validate");

    let view = BriefingView::of(&briefing).to_string();
    for expected in [
        "Global healthcare company producing insulin.",
        "Q3 results beat on insulin volumes.",
        "US pricing pressure and formulary renegotiation.",
        "Full-year outlook narrowed.",
        "doc-2026-11-05",
        "cruncher@1.0.0",
    ] {
        assert!(view.contains(expected), "missing {expected} in:\n{view}");
    }
}

// --- The fixture route is honest about what it cannot show --------------------

#[tokio::test]
async fn a_briefing_with_no_text_says_rather_than_implying_it() {
    // L4 owns the text-crunch pipeline. Until it exists, the viewer must not
    // render an empty text block as if a model had written it.
    let store = store_at(FIXTURE, at(14)).await;
    let view = BriefingView::of_store(&store).to_string();

    assert!(
        view.contains("NOT-AVAILABLE"),
        "provenance must not fake a model"
    );
    assert!(view.contains("(none)"), "empty text lists must say so");
}

#[tokio::test]
async fn the_committed_fixture_loads_and_the_header_matches() {
    let history = FixtureHistory::load(FIXTURE).expect("fixture loads");
    assert_eq!(history.instrument_count(), 2);
    assert_eq!(
        history.instruments().await,
        {
            let mut v = history.instruments().await;
            v.sort();
            v
        },
        "instruments come back in a stable order"
    );

    // The fixture's own documented point: the 2026-12-13 bar is invisible until
    // midnight on the 14th.
    let bars = history.bars(&novo()).await;
    let last = bars.last().expect("bars present");
    assert_eq!(last.date.to_string(), "2026-12-13");
}

// --- The instrument filter ---------------------------------------------------

#[tokio::test]
async fn a_generation_renders_both_instruments() {
    // The filter is exercised by the CLI path, which cannot be driven from an
    // integration test. What is asserted here is that the unfiltered
    // generation carries both, so a filter working on an incomplete set would
    // still be visible.
    let store = store_at(FIXTURE, at(14)).await;
    assert_eq!(store.len(), 2);

    let view = BriefingView::of_store(&store).to_string();
    assert!(view.contains("XCSE.NOVO-B"));
    assert!(view.contains("XCSE.DEMANTA"));
}
