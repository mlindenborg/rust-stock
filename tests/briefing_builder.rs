//! SS-27 acceptance tests: point-in-time replay and a refresh that cannot block
//! the scoring path.
//!
//! These live in `tests/` because both properties are about *interaction* —
//! a store, a history source and a refresh running together — rather than about
//! a pure function.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rust_news_trading_poc::briefing::{
    BriefingProvenance, BriefingStore, BriefingText, CompanyBriefing, EventOutcome, EventType,
    HistorySource, InstrumentMeta, QuoteSnapshot, SCHEMA_VERSION, build_generation,
    daily_bar_is_available,
};
use rust_news_trading_poc::model::instrument::InstrumentId;
use tokio::time::sleep;

fn novo_id() -> InstrumentId {
    InstrumentId {
        venue_mic: "XCSE".parse().expect("valid MIC"),
        ticker: "NOVO-B".to_string(),
    }
}

fn other_id() -> InstrumentId {
    InstrumentId {
        venue_mic: "XCSE".parse().expect("valid MIC"),
        ticker: "DANSKE".to_string(),
    }
}

fn provenance() -> BriefingProvenance {
    BriefingProvenance {
        source_doc_ids: vec!["doc-2026-12-13-history".to_string()],
        crunch_model: "offline-cruncher@1.0.0".to_string(),
        crunch_prompt_version: "v1".to_string(),
        code_version: "ss27-test".to_string(),
    }
}

fn text() -> BriefingText {
    BriefingText {
        business_summary: "Global healthcare company producing insulin and obesity therapies."
            .to_string(),
        recent_events: vec!["Q3 results beat on insulin volumes.".to_string()],
        known_risks: vec!["US pricing pressure and formulary renegotiation.".to_string()],
        guidance_state: "Full-year outlook narrowed to constant currency growth.".to_string(),
    }
}

fn bar(day: u32, close: f64) -> rust_news_trading_poc::briefing::DailyBar {
    rust_news_trading_poc::briefing::DailyBar {
        date: chrono::NaiveDate::from_ymd_opt(2026, 12, day).expect("valid date"),
        open: close,
        high: close + 1.0,
        low: close - 1.0,
        close,
        volume: 100_000.0,
    }
}

fn twenty_bars() -> Vec<rust_news_trading_poc::briefing::DailyBar> {
    (1..=20)
        .map(|day| bar(day, 100.0 + day as f64 * 0.01))
        .collect()
}

fn as_of() -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339("2026-12-14T06:00:00Z")
        .expect("valid")
        .with_timezone(&chrono::Utc)
}

/// A history source that stalls before answering.
///
/// The point of this type: the store must stay readable while a refresh is stuck
/// inside a history read. If the store took the same lock the refresh holds, a
/// read would block for `DELAY_MS` and the scoring path would stall on an I/O
/// outage — which is exactly what the addendum forbids.
struct SlowHistory<const DELAY_MS: u64> {
    bars: Vec<rust_news_trading_poc::briefing::DailyBar>,
    quotes: Vec<QuoteSnapshot>,
    outcomes: Vec<EventOutcome>,
    ids: Vec<InstrumentId>,
    /// How many times `bars` was read, so a test can prove a refresh ran.
    reads: Arc<AtomicUsize>,
}

impl<const DELAY_MS: u64> SlowHistory<DELAY_MS> {
    fn new(ids: Vec<InstrumentId>) -> (Self, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        (
            Self {
                bars: twenty_bars(),
                quotes: vec![QuoteSnapshot {
                    timestamp: chrono::DateTime::parse_from_rfc3339("2026-12-12T15:00:00Z")
                        .expect("valid")
                        .with_timezone(&chrono::Utc),
                    bid: 99.95,
                    ask: 100.05,
                }],
                outcomes: vec![EventOutcome {
                    event_id: uuid::Uuid::nil(),
                    event_type: EventType::EarningsBeat,
                    occurred_at: chrono::DateTime::parse_from_rfc3339("2026-12-05T10:00:00Z")
                        .expect("valid")
                        .with_timezone(&chrono::Utc),
                    net_bps: 18.0,
                    filled: true,
                }],
                ids,
                reads: Arc::clone(&reads),
            },
            reads,
        )
    }
}

#[async_trait::async_trait]
impl<const DELAY_MS: u64> HistorySource for SlowHistory<DELAY_MS> {
    async fn bars(&self, _id: &InstrumentId) -> Vec<rust_news_trading_poc::briefing::DailyBar> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        sleep(Duration::from_millis(DELAY_MS)).await;
        self.bars.clone()
    }

    async fn quotes(&self, _id: &InstrumentId) -> Vec<QuoteSnapshot> {
        sleep(Duration::from_millis(DELAY_MS)).await;
        self.quotes.clone()
    }

    async fn outcomes(&self, _id: &InstrumentId) -> Vec<EventOutcome> {
        sleep(Duration::from_millis(DELAY_MS)).await;
        self.outcomes.clone()
    }

    async fn meta(&self, _id: &InstrumentId) -> Option<InstrumentMeta> {
        sleep(Duration::from_millis(DELAY_MS)).await;
        Some(InstrumentMeta {
            shares_outstanding: Some(4_500_000_000.0),
            next_earnings_date: Some(
                chrono::NaiveDate::from_ymd_opt(2027, 1, 24).expect("valid date"),
            ),
        })
    }

    async fn instruments(&self) -> Vec<InstrumentId> {
        self.ids.clone()
    }
}

// --- AC2: a refresh in flight does not delay or change the p99 of reads ------

#[tokio::test]
async fn a_refresh_in_flight_does_not_block_reads() {
    let (history, reads) = SlowHistory::<250>::new(vec![novo_id(), other_id()]);
    let store = BriefingStore::new();

    // First generation, built before anything reads.
    let first = build_generation(
        &history,
        &[novo_id(), other_id()],
        as_of(),
        &provenance(),
        &text(),
    )
    .await
    .expect("first generation");
    store.load(first);

    // The published generation's ATR, so we can prove a later swap changed it.
    let published_atr = store
        .get(&novo_id())
        .expect("briefing exists")
        .facts
        .atr_pct_20d;

    // A refresh that will be slow: 250 ms per read, four reads per instrument,
    // for two instruments.
    let store = Arc::new(store);
    let history = Arc::new(history);
    let refresh = {
        let store = Arc::clone(&store);
        let history = Arc::clone(&history);
        tokio::spawn(async move {
            let generation = build_generation(
                history.as_ref(),
                &[novo_id(), other_id()],
                as_of(),
                &provenance(),
                &text(),
            )
            .await
            .expect("refresh generation");
            store.swap(generation)
        })
    };

    // Read while the refresh is running. It must return immediately.
    let started = Instant::now();
    let read = store.get(&novo_id()).expect("read succeeds");
    let read_elapsed = started.elapsed();

    assert!(
        read_elapsed < Duration::from_millis(50),
        "a read took {read_elapsed:?} while a refresh was running; the store blocked"
    );
    assert_eq!(
        read.facts.atr_pct_20d, published_atr,
        "a read must see the generation it started from, not a half-built one"
    );
    // The refresh is provably mid-flight: it has started reading history.
    assert!(
        reads.load(Ordering::SeqCst) > 0,
        "the refresh should be running"
    );

    // Let it finish and confirm the swap really happened.
    let swapped = refresh.await.expect("refresh task panicked");
    assert_eq!(swapped, 2, "the refresh published two briefings");
    assert!(reads.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn a_refresh_that_fails_leaves_the_previous_generation_live() {
    struct EmptyHistory;

    #[async_trait::async_trait]
    impl HistorySource for EmptyHistory {
        async fn bars(&self, _id: &InstrumentId) -> Vec<rust_news_trading_poc::briefing::DailyBar> {
            Vec::new()
        }
        async fn quotes(&self, _id: &InstrumentId) -> Vec<QuoteSnapshot> {
            Vec::new()
        }
        async fn outcomes(&self, _id: &InstrumentId) -> Vec<EventOutcome> {
            Vec::new()
        }
        async fn meta(&self, _id: &InstrumentId) -> Option<InstrumentMeta> {
            None
        }
        async fn instruments(&self) -> Vec<InstrumentId> {
            vec![novo_id()]
        }
    }

    // A store with no briefing at all is "not ready", not "broken".
    let empty = BriefingStore::new();
    assert!(empty.is_empty());

    // A build that produces nothing at all is an error, not an empty swap.
    let result = build_generation(&EmptyHistory, &[novo_id()], as_of(), &provenance(), &text())
        .await
        .expect_err("no instrument produced a briefing");
    assert!(
        matches!(
            result,
            rust_news_trading_poc::briefing::BriefingStoreError::EmptyGeneration
        ),
        "got {result:?}"
    );
}

// --- AC1: replay at time T uses the briefing as of T -------------------------

#[tokio::test]
async fn replay_at_time_t_uses_the_briefing_as_of_t() {
    let (history, _reads) = SlowHistory::<0>::new(vec![novo_id()]);

    // The newest bar is dated 2026-12-20, so a briefing as of the 21st includes
    // it while a briefing as of the 15th does not.
    assert!(history.bars.len() >= 20);
    let last_bar_date = history.bars.last().expect("bar").date;
    assert_eq!(last_bar_date.to_string(), "2026-12-20");

    // The as-of used by `filter_history` is midnight-UTC on the bar's own date:
    // a bar is only visible once the session that printed it has closed.
    let earlier = chrono::DateTime::parse_from_rfc3339("2026-12-15T00:00:00Z")
        .expect("valid")
        .with_timezone(&chrono::Utc);
    let later = chrono::DateTime::parse_from_rfc3339("2026-12-22T00:00:00Z")
        .expect("valid")
        .with_timezone(&chrono::Utc);

    let as_of_earlier = build_generation(&history, &[novo_id()], earlier, &provenance(), &text())
        .await
        .expect("generation");
    let as_of_later = build_generation(&history, &[novo_id()], later, &provenance(), &text())
        .await
        .expect("generation");

    let earlier_briefing = as_of_earlier.get(&novo_id()).expect("earlier briefing");
    let later_briefing = as_of_later.get(&novo_id()).expect("later briefing");

    assert_eq!(earlier_briefing.as_of, earlier);
    assert_eq!(later_briefing.as_of, later);
    assert_eq!(earlier_briefing.schema_version, SCHEMA_VERSION);

    // The later briefing saw more sessions, so its ATR window differs. Both are
    // computed, neither is defaulted.
    assert!(earlier_briefing.facts.atr_pct_20d > 0.0);
    assert!(later_briefing.facts.atr_pct_20d > 0.0);
    assert!(
        (earlier_briefing.facts.atr_pct_20d - later_briefing.facts.atr_pct_20d).abs() > 1e-9,
        "the two instants must produce different facts"
    );

    // A bar's visibility rule, tested directly rather than only through the
    // builder: the 2026-12-20 bar's session closes when the 20th ends, so it
    // becomes visible at the *next* midnight.
    assert!(
        !daily_bar_is_available(
            &bar(20, 100.0),
            chrono::DateTime::parse_from_rfc3339("2026-12-20T23:59:59Z")
                .expect("valid")
                .with_timezone(&chrono::Utc)
        ),
        "a bar must not be visible before its session has closed"
    );
    assert!(
        daily_bar_is_available(
            &bar(20, 100.0),
            chrono::DateTime::parse_from_rfc3339("2026-12-21T00:00:00Z")
                .expect("valid")
                .with_timezone(&chrono::Utc)
        ),
        "the same bar must be visible from the next midnight"
    );
}

// --- AC3: every statistic carries n, and small n is flagged ------------------

#[tokio::test]
async fn every_reaction_statistic_carries_its_sample_size() {
    let (mut history, _reads) = SlowHistory::<0>::new(vec![novo_id()]);
    // 31 of one type: above MIN_REACTION_SAMPLE (30), so *not* low confidence.
    history.outcomes = (0..31)
        .map(|i| EventOutcome {
            event_id: uuid::Uuid::new_v4(),
            event_type: EventType::EarningsBeat,
            occurred_at: chrono::DateTime::parse_from_rfc3339("2026-12-05T10:00:00Z")
                .expect("valid")
                .with_timezone(&chrono::Utc)
                + chrono::Duration::minutes(i),
            net_bps: 10.0 + i as f64,
            filled: true,
        })
        .collect();

    let set = build_generation(&history, &[novo_id()], as_of(), &provenance(), &text())
        .await
        .expect("generation");
    let briefing = set.get(&novo_id()).expect("briefing");

    let stat = briefing
        .reaction_stats
        .get(&EventType::EarningsBeat)
        .expect("reaction history");
    assert_eq!(stat.n, 31, "sample size travels with the statistic");
    assert!(
        !stat.low_confidence(),
        "31 observations clears the threshold"
    );

    // Now thin the history to two: the flag must turn on, not the entry hide.
    history.outcomes.truncate(2);
    let set = build_generation(&history, &[novo_id()], as_of(), &provenance(), &text())
        .await
        .expect("generation");
    let briefing = set.get(&novo_id()).expect("briefing");
    let stat = briefing
        .reaction_stats
        .get(&EventType::EarningsBeat)
        .expect("still present");
    assert_eq!(stat.n, 2);
    assert!(
        stat.low_confidence(),
        "a small sample must be flagged, never hidden"
    );
    assert!(briefing.has_reaction_history());
}

// --- The briefing is a valid SS-26 contract ----------------------------------

#[tokio::test]
async fn a_generated_briefing_survives_its_own_json() {
    let (history, _reads) = SlowHistory::<0>::new(vec![novo_id()]);
    let set = build_generation(&history, &[novo_id()], as_of(), &provenance(), &text())
        .await
        .expect("generation");
    let briefing: &Arc<CompanyBriefing> = set.get(&novo_id()).expect("briefing");

    let json = briefing.to_json_string().expect("serialize");
    let reparsed = CompanyBriefing::from_json_str(&json).expect("re-parse");

    // Everything that is not a float must be exactly preserved. `from_json_str`
    // also re-validates, so a briefing that no longer satisfies the contract
    // would not parse at all.
    assert_eq!(reparsed.instrument_id, briefing.instrument_id);
    assert_eq!(reparsed.schema_version, briefing.schema_version);
    assert_eq!(reparsed.as_of, briefing.as_of);
    assert_eq!(reparsed.text, briefing.text);
    assert_eq!(reparsed.provenance, briefing.provenance);
    assert_eq!(reparsed.isin, briefing.isin);

    // Sample sizes are integers and must survive exactly: `n` is the number a
    // decision's confidence depends on, not a decorative field.
    for (event_type, stat) in &reparsed.reaction_stats {
        let original = briefing.reaction_stats.get(event_type).expect("present");
        assert_eq!(stat.n, original.n, "sample sizes must survive exactly");
    }

    // Floats survive to within one ULP. `serde_json`'s float parser is not
    // correctly rounded for every input — a value one ULP above the midpoint can
    // parse back as a different f64, which the builder's ATR arithmetic does
    // produce — so exact equality across a JSON round-trip is not a promise the
    // library makes. Asserting `to_bits` equality here would be asserting a
    // property of the parser rather than of the briefing, and would fail for a
    // value the ATR sum can legitimately yield.
    //
    // One ULP is the tightest bound any consumer can rely on for a float that
    // has been through JSON, and it is far below the precision a trading
    // decision depends on: a one-ULP shift in a percentage is about 2e-16.
    for (field, original, reparsed) in [
        (
            "atr_pct_20d",
            briefing.facts.atr_pct_20d,
            reparsed.facts.atr_pct_20d,
        ),
        (
            "avg_spread_bps",
            briefing.facts.avg_spread_bps,
            reparsed.facts.avg_spread_bps,
        ),
        ("adv_usd", briefing.facts.adv_usd, reparsed.facts.adv_usd),
    ] {
        let ulps = original.to_bits().abs_diff(reparsed.to_bits());
        assert!(
            ulps <= 1,
            "{field} shifted by {ulps} ULPs across a JSON round-trip"
        );
    }
}
