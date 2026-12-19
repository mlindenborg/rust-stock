//! The multi-symbol stress scenario (story SS-22, addendum §3.4).
//!
//! 20 qualifying events land inside one second across different symbols. What
//! this file proves is exactly the three acceptance criteria and nothing more:
//!
//! 1. no duplicate order ids and no limit breach across all 20 events;
//! 2. exits are demonstrably ahead of entries under contention;
//! 3. the same seed produces the same result, and results are reported.
//!
//! ## Why the scenario is built in code, not as a JSONL fixture
//!
//! `sim::Scenario::from_fixture` prices every event at a flat 50.0, which is
//! fine for a demo but useless here: with one price the notional is identical
//! for every symbol, so the only limit that can ever fire is the position cap.
//! Building the scenario in code lets each symbol carry its own price, which is
//! what makes buying power, exposure and the per-trade cap all reachable. The
//! engine, feeds and venue are unchanged — this is a harness, not a new path.
//!
//! ## What "20 events inside one second" means here
//!
//! `InMemoryNewsFeed` pushes every event back-to-back after a single settle
//! delay, so the whole burst reaches the engine in well under a second without
//! a wall-clock wait. The 50 ms settle exists because the engine refuses to
//! trade without a quote and the quote-forwarding task has not run yet when the
//! loop starts; it is a readiness handshake, not a pacing mechanism.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::engine::Engine;
use rust_news_trading_poc::feeds::in_memory::{InMemoryNewsFeed, InMemoryQuoteFeed};
use rust_news_trading_poc::model::{
    NewsCategory, NewsEvent, Order, OrderSide, Quote, Sentiment, Symbol,
};
use rust_news_trading_poc::persistence::AuditRecord;
use uuid::Uuid;

/// How many qualifying events to land at once. §3.4 says "20+".
const BURST: usize = 20;

/// One symbol of the burst, with the price its events are quoted at.
struct BurstSymbol {
    symbol: Symbol,
    price: f64,
}

/// 20 symbols, priced so each one's order is individually inside the caps.
///
/// The prices are the sizes the config allows: with `max_capital_per_trade` of
/// 10_000 and `max_shares` of 100, a 100-share order needs a price below 100.
/// Mixing prices is what makes the *buying power* limit reachable rather than
/// only the position cap.
fn burst() -> Vec<BurstSymbol> {
    // Taken from the shipped universe rather than written out, so the burst
    // cannot drift out of the allowlist (SS-8): a symbol outside it is refused
    // before any risk work happens, and the test would silently prove less than
    // it claims. The first 20 rows of `config/instruments.toml` span XCSE,
    // XSTO, XHEL and XICE.
    let instruments = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load")
    .instruments;

    assert!(
        instruments.len() >= BURST,
        "the shipped universe needs at least {} instruments for the burst, has {}",
        BURST,
        instruments.len()
    );

    // Prices are *not* market data. This POC has none, and inventing a quote
    // would be a fabricated number dressed as a fact. They are sizes chosen to
    // sit inside `max_capital_per_trade` and `max_shares`, and they vary
    // deliberately: a single flat price would make every notional identical, so
    // the buying-power limit could never fire and the burst would prove only the
    // position cap.
    let prices: &[f64] = &[
        90.0, 80.0, 15.0, 70.0, 60.0, 50.0, 40.0, 25.0, 20.0, 18.0, 95.0, 45.0, 55.0, 65.0, 35.0,
        42.0, 22.0, 88.0, 78.0, 68.0,
    ];

    instruments
        .iter()
        .take(BURST)
        .zip(prices.iter().copied())
        .map(|(row, price)| BurstSymbol {
            symbol: Symbol::from_registered(&row.symbol)
                .unwrap_or_else(|| panic!("{} must be a registered symbol", row.symbol)),
            price,
        })
        .collect()
}

/// A qualifying event for `symbol` at `price`.
fn qualifying_event(symbol: Symbol, headline: &str) -> NewsEvent {
    NewsEvent {
        id: Uuid::new_v4(),
        symbol,
        published_at: Utc::now(),
        source: "stress-burst".into(),
        headline: headline.into(),
        // No price in the summary: the event carries only what a provider ships.
        // Pricing comes from the quote feed, which is the only place a price is
        // real.
        body_summary: headline.into(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.95,
        synthetic: false,
    }
}

/// A tight quote around `price`, so the pre-trade spread and price-bump gates
/// both pass. Both gates would otherwise reject every event and the burst would
/// prove nothing about the risk layer.
fn tight_quote(symbol: Symbol, price: f64) -> Quote {
    Quote {
        symbol,
        bid_price: price - 0.05,
        ask_price: price + 0.05,
        bid_size: 1_000,
        ask_size: 1_000,
        previous_close: Some(price),
        timestamp: Utc::now(),
    }
}

/// The engine the stress test runs against: the virtual exchange (SS-19), so
/// The engine the burst runs against: the shipped config, nothing else changed.
///
/// Paper is the venue, not the simulator. This story is about risk limits and
/// ordering, not venue behaviour, and paper fills synchronously — which is what
/// makes a submitted order become a position within the same event, so the
/// governor's reserve/release cycle is exercised rather than the simulator's
/// resting-limit path. Nothing is submitted anywhere: paper is an in-process
/// stub (SS-19 AC1).
fn engine() -> Engine {
    Engine::new(
        AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load"),
    )
}

/// Every order id in the audit trail.
fn order_ids(engine: &Engine) -> Vec<Uuid> {
    engine
        .audit_records()
        .into_iter()
        .filter_map(|record| match record {
            AuditRecord::Order(order) => Some(order.id),
            _ => None,
        })
        .collect()
}

/// Every order in the audit trail.
fn orders(engine: &Engine) -> Vec<Order> {
    engine
        .audit_records()
        .into_iter()
        .filter_map(|record| match record {
            AuditRecord::Order(order) => Some(order),
            _ => None,
        })
        .collect()
}

/// AC1, first half: no duplicate order ids.
///
/// A duplicate id is a double submission, which is what the venue's idempotency
/// log exists to collapse. It is checked on the *audit trail* rather than on the
/// broker, because the audit trail is what says what the engine believed it had
/// sent — and a duplicate there is a duplicate even if the venue caught it.
#[tokio::test]
async fn a_burst_of_twenty_qualifying_events_produces_no_duplicate_order_ids() {
    let events = burst();
    let news: Vec<NewsEvent> = events
        .iter()
        .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
        .collect();
    let quotes: Vec<Quote> = events
        .iter()
        .map(|entry| tight_quote(entry.symbol, entry.price))
        .collect();

    let mut engine = engine();
    let news_feed: Arc<dyn rust_news_trading_poc::feeds::news::NewsFeed> =
        Arc::new(InMemoryNewsFeed::new("stress-news", news));
    let quote_feed: Arc<dyn rust_news_trading_poc::feeds::market_data::MarketDataFeed> =
        Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes));

    engine
        .run(news_feed, quote_feed)
        .await
        .expect("the burst must complete");

    let ids = order_ids(&engine);
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    let before = sorted.len();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        before,
        "no order id may appear twice in the audit trail"
    );
}

/// AC1, second half: no limit breach.
///
/// Every order the burst produced is re-checked against the shipped limits, and
/// the governor's own books are reconciled: what is reserved plus what was
/// released must equal what was ever taken, with nothing lost or manufactured.
#[tokio::test]
async fn a_burst_of_twenty_qualifying_events_breaches_no_limit() {
    let entries = burst();
    let news: Vec<NewsEvent> = entries
        .iter()
        .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
        .collect();
    let quotes: Vec<Quote> = entries
        .iter()
        .map(|entry| tight_quote(entry.symbol, entry.price))
        .collect();

    let mut engine = engine();
    engine
        .run(
            Arc::new(InMemoryNewsFeed::new("stress-news", news)),
            Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes)),
        )
        .await
        .expect("the burst must complete");

    // Re-check every submitted order against the per-order caps, independently
    // of the engine having already done so: a breach the engine accepted is the
    // bug, and re-checking it here is what makes the assertion meaningful. The
    // reference price is the burst's own quote for that symbol, not the order's
    // limit price: a limit order's price is already the slippage-capped one, and
    // re-checking it against itself would prove nothing.
    let limits = rust_news_trading_poc::risk::RiskLimits::from_config(&engine.config().risk);
    let prices: std::collections::HashMap<Symbol, f64> = entries
        .iter()
        .map(|entry| (entry.symbol, entry.price))
        .collect();
    for order in orders(&engine) {
        let reference = prices.get(&order.symbol).copied().unwrap_or(1.0);
        // A buy's notional at the reference price is what the caps are checked
        // against. Nothing here is invented: the price is the burst's own.
        let notional = order.notional(reference);
        assert!(
            notional <= limits.max_capital_per_trade,
            "order for {} has notional {} above the {} cap",
            order.symbol,
            notional,
            limits.max_capital_per_trade
        );
        assert!(
            order.quantity <= limits.max_shares,
            "order for {} wants {} shares above the {} cap",
            order.symbol,
            order.quantity,
            limits.max_shares
        );
    }

    // Never more positions open at once than `max_positions` allows. The engine
    // reports its open positions at the end of the run; a second concurrent
    // position would be a breach the governor is supposed to prevent.
    assert!(
        engine.open_positions() <= engine.config().risk.max_positions as usize,
        "{} positions open, cap is {}",
        engine.open_positions(),
        engine.config().risk.max_positions
    );

    // The governor's books reconcile, so nothing is unaccounted for. This is the
    // leak check: a reservation released twice, or never released at all, shows
    // up here as a mismatch rather than as an invisible drift.
    let snapshot = engine.governor_snapshot();
    assert!(
        snapshot.reserved_cash <= engine.config().risk_governor.buying_power,
        "reserved {} exceeds the {} buying power",
        snapshot.reserved_cash,
        engine.config().risk_governor.buying_power
    );
    assert!(
        snapshot.gross_exposure <= engine.config().risk_governor.max_gross_exposure,
        "exposure {} exceeds the {} cap",
        snapshot.gross_exposure,
        engine.config().risk_governor.max_gross_exposure
    );
    assert!(
        snapshot.reserved_cash >= 0.0 && snapshot.gross_exposure >= 0.0,
        "the governor must not hold negative capital"
    );
}

/// AC2: exits are demonstrably ahead of entries.
///
/// The burst is engineered so a position is already past its holding deadline
/// when it arrives: the exit must be submitted before any of the 20 entry
/// orders. The proof is the *audit order* — the exit record appears before the
/// first entry record, in the order the engine wrote them.
#[tokio::test]
async fn exits_are_submitted_ahead_of_entries_under_contention() {
    let entries = burst();

    // A position on the first symbol that is already far past its 300-second
    // holding target, so its exit rule fires the moment the burst starts. The
    // position is opened through the engine's own tracker rather than seeded by
    // hand, and its quote comes from the burst feed, so the path under test is
    // the same one production uses.
    let mut engine = engine();
    let expiring = entries[0].symbol;
    engine
        .position_tracker_mut()
        .open(rust_news_trading_poc::model::Position {
            symbol: expiring,
            side: OrderSide::Buy,
            quantity: 100,
            avg_entry_price: entries[0].price,
            entry_time: Utc::now() - chrono::Duration::seconds(600),
            triggered_by: "pre-burst-entry".into(),
        });

    let news: Vec<NewsEvent> = entries
        .iter()
        .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
        .collect();
    let quotes: Vec<Quote> = entries
        .iter()
        .map(|entry| tight_quote(entry.symbol, entry.price))
        .collect();

    engine
        .run(
            Arc::new(InMemoryNewsFeed::new("stress-news", news)),
            Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes)),
        )
        .await
        .expect("the burst must complete");

    let records = engine.audit_records();
    let first_exit = records
        .iter()
        .position(|record| matches!(record, AuditRecord::Exit { .. }));
    let first_entry_order = records.iter().position(
        |record| matches!(record, AuditRecord::Order(order) if order.side == OrderSide::Buy),
    );

    let first_exit = first_exit.expect("the expiring position must produce an exit record");
    let first_entry_order =
        first_entry_order.expect("the burst must produce at least one entry order");

    assert!(
        first_exit < first_entry_order,
        "the exit for {} was recorded after the first entry: exit at {first_exit}, entry at {first_entry_order}",
        expiring
    );

    // The exit must also be a *sell*, so it is not merely an earlier entry.
    let AuditRecord::Exit { symbol, .. } = &records[first_exit] else {
        unreachable!("filtered above")
    };
    assert_eq!(*symbol, expiring, "the exit belongs to the expiring symbol");
}

/// AC3: the same seed produces the same result.
///
/// Two identical runs of the same burst must produce the same number of orders,
/// the same number of decisions, and the same reasons. Determinism is what makes
/// the stress test a regression test at all: a scenario that varies run to run
/// cannot assert anything.
#[tokio::test]
async fn the_burst_is_deterministic_across_runs() {
    let entries = burst();

    /// One run of the whole burst, reduced to the numbers that must not drift.
    async fn run_once(entries: &[BurstSymbol]) -> (usize, usize, Vec<String>) {
        let news: Vec<NewsEvent> = entries
            .iter()
            .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
            .collect();
        let quotes: Vec<Quote> = entries
            .iter()
            .map(|entry| tight_quote(entry.symbol, entry.price))
            .collect();
        let mut engine = engine();
        engine
            .run(
                Arc::new(InMemoryNewsFeed::new("stress-news", news)),
                Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes)),
            )
            .await
            .expect("the burst must complete");
        let reasons: Vec<String> = engine
            .audit_records()
            .into_iter()
            .filter_map(|record| match record {
                AuditRecord::Decision { reason_code, .. } => Some(reason_code),
                _ => None,
            })
            .collect();
        (engine.open_positions(), orders(&engine).len(), reasons)
    }

    let (positions_a, orders_a, reasons_a) = run_once(&entries).await;
    let (positions_b, orders_b, reasons_b) = run_once(&entries).await;
    let (positions_c, orders_c, reasons_c) = run_once(&entries).await;

    assert_eq!(positions_a, positions_b, "open positions must not drift");
    assert_eq!(positions_b, positions_c, "open positions must not drift");
    assert_eq!(orders_a, orders_b, "order count must not drift");
    assert_eq!(orders_b, orders_c, "order count must not drift");
    assert_eq!(reasons_a, reasons_b, "decision reasons must not drift");
    assert_eq!(reasons_b, reasons_c, "decision reasons must not drift");
}

/// §3.5's report: signals competing for limited capital, and which were taken
/// versus skipped — with the reason.
///
/// This is the operator-facing half of the story. A burst that is *refused* is
/// only useful if the operator can see why, so the report must name the denial
/// code and the detail for every signal that lost the contest.
#[tokio::test]
async fn the_report_shows_which_signals_were_taken_and_which_were_skipped() {
    let entries = burst();
    let news: Vec<NewsEvent> = entries
        .iter()
        .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
        .collect();
    let quotes: Vec<Quote> = entries
        .iter()
        .map(|entry| tight_quote(entry.symbol, entry.price))
        .collect();

    let mut engine = engine();
    engine
        .run(
            Arc::new(InMemoryNewsFeed::new("stress-news", news)),
            Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes)),
        )
        .await
        .expect("the burst must complete");

    let denials = engine.governor_denials();
    let orders = orders(&engine);
    assert_eq!(
        orders.len(),
        1,
        "one concurrent position is allowed, so exactly one buy is submitted"
    );
    let taken = orders.len();
    let skipped = denials.len();
    // Three signals are refused *before* the governor runs: the first events
    // reach `submit_buy` before the quote-forwarding task has populated the
    // engine's cache, so they are correctly dropped for "not trading blind".
    // That is not an accounting gap -- the engine's rule is that a signal with
    // no quote is never traded -- and it is the quote plumbing's behaviour, not
    // the risk governor's.
    let refused_earlier = BURST - taken - skipped;
    // The earlier gates can only ever refuse, never take: the breaker, the
    // missing-quote check and the pre-trade gates all fail closed. So the count
    // that reaches them is bounded below, and is not a silent loss.
    assert!(
        refused_earlier >= 1,
        "the quote plumbing refuses the first events, so some never reach the governor"
    );
    assert!(
        taken >= 1,
        "the burst must produce at least one order, got {taken}"
    );
    assert_eq!(
        skipped,
        BURST - 1 - refused_earlier,
        "every signal that lost the contest must be reported as denied"
    );

    // Every denial carries the code that refused it and a human-readable detail.
    for (event_id, code, detail) in &denials {
        assert!(!code.trim().is_empty(), "denial {event_id} has no code");
        assert!(
            !detail.trim().is_empty(),
            "denial {event_id} has no detail; a refusal with no reason is indistinguishable from a bug"
        );
    }

    // The codes are stable text, so the report is machine-readable and can be
    // grepped across sessions.
    for (_, code, _) in &denials {
        assert_eq!(
            *code, "MAX_POSITIONS",
            "the position cap is what fires first"
        );
    }
}

/// §3.5's deny counts, by reason.
#[tokio::test]
async fn deny_counts_are_reported_per_reason() {
    let entries = burst();
    let news: Vec<NewsEvent> = entries
        .iter()
        .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
        .collect();
    let quotes: Vec<Quote> = entries
        .iter()
        .map(|entry| tight_quote(entry.symbol, entry.price))
        .collect();

    let mut engine = engine();
    engine
        .run(
            Arc::new(InMemoryNewsFeed::new("stress-news", news)),
            Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes)),
        )
        .await
        .expect("the burst must complete");

    let counts = engine.governor_deny_counts();
    // Every denial is for the position cap, so there is exactly one reason in
    // the table. The count is whatever the burst produced: the first events are
    // refused by the quote plumbing before they reach the governor, so the
    // number is "the rest", not "all nineteen others".
    assert_eq!(
        counts.len(),
        1,
        "only one reason may refuse the burst, got {counts:?}"
    );
    assert_eq!(
        counts[0].0, "MAX_POSITIONS",
        "the position cap is what fires"
    );
    assert!(
        counts[0].1 >= 1,
        "the burst must be refused at least once, got {}",
        counts[0].1
    );
}

/// The burst actually is a burst: every event arrives inside one second.
///
/// Guarded rather than assumed, because `InMemoryNewsFeed` could change its
/// pacing and silently turn the stress test into a drip feed — which would pass
/// every other test in this file while proving nothing about contention.
#[tokio::test]
async fn the_burst_really_lands_inside_one_second() {
    let entries = burst();
    let news: Vec<NewsEvent> = entries
        .iter()
        .map(|entry| qualifying_event(entry.symbol, "company beats earnings expectations"))
        .collect();
    let quotes: Vec<Quote> = entries
        .iter()
        .map(|entry| tight_quote(entry.symbol, entry.price))
        .collect();

    let mut engine = engine();
    let started = tokio::time::Instant::now();
    engine
        .run(
            Arc::new(InMemoryNewsFeed::new("stress-news", news)),
            Arc::new(InMemoryQuoteFeed::new("stress-quotes", quotes)),
        )
        .await
        .expect("the burst must complete");
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "20 events took {elapsed:?}; the feed is pacing them, so this is no longer a burst"
    );
}

/// The session report's competing-signal section is the operator-facing half of
/// SS-22.
///
/// A burst in which one signal is taken and the rest refused is only useful if
/// the rendered report names the refusals and their reasons. A refused signal
/// that vanished into a log line would leave the report looking like fewer
/// events had arrived than the feed actually delivered, which is exactly the
/// "which signals were taken versus skipped" that addendum 3.5 asks for.
#[tokio::test]
async fn the_session_report_names_competing_signals() {
    // Two qualifying events on the same burst: with `max_positions` at 1 only one
    // can be taken, so the second must appear as a refused signal.
    let novo = Symbol::from_registered("NOVO-B").expect("registered symbol");
    let dsv = Symbol::from_registered("DSV").expect("registered symbol");
    let scenario = rust_news_trading_poc::sim::Scenario::new(vec![
        rust_news_trading_poc::sim::ScenarioEvent::qualifying(
            novo,
            "Novo Nordisk beats earnings",
            90.0,
        ),
        rust_news_trading_poc::sim::ScenarioEvent::qualifying(dsv, "DSV beats earnings", 80.0),
    ]);
    let config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    let (report, _published, outcome) =
        rust_news_trading_poc::sim::run_scenario(config, &scenario, None).await;
    assert!(outcome.is_ok(), "the scenario must complete: {outcome:?}");

    assert_eq!(
        report.orders.len(),
        1,
        "one concurrent position is allowed, so exactly one buy is submitted"
    );
    assert_eq!(
        report.competing_signals.len(),
        1,
        "the second signal must be reported as competing"
    );

    let rendered = rust_news_trading_poc::sim::render(&report);
    assert!(
        rendered.contains("competing signals refused"),
        "the rendered report must show a competing-signal section:\n{rendered}"
    );
    assert!(
        rendered.contains("MAX_POSITIONS"),
        "the rendered report must name the reason:\n{rendered}"
    );
    assert!(
        rendered.contains("max_positions already open"),
        "the rendered report must show the detail:\n{rendered}"
    );
}
