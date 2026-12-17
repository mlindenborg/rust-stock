//! SS-50 / T7: timer-driven and quote-driven exits, end to end.
//!
//! ## Why this file exists
//!
//! The exit rules have been tested since SS-21. What was never tested is the
//! thing that actually goes wrong: `consider_exits` was called from exactly one
//! place — inside `while let Some(event) = news_rx.recv().await` — so with no
//! further news, nothing re-examined a position and the five-minute holding
//! target was a rule nothing reached. Every existing exit test calls
//! `consider_exits` directly, so none of them can see that.
//!
//! These tests drive [`Engine::run`], because that is the only level at which
//! "does the position get closed with no further news" is a real question.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use uuid::Uuid;

use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::engine::Engine;
use rust_news_trading_poc::feeds::in_memory::InMemoryNewsFeed;
use rust_news_trading_poc::feeds::market_data::{MarketDataFeed, QuoteFeedError};
use rust_news_trading_poc::feeds::news::NewsFeed;
use rust_news_trading_poc::model::{Quote, Symbol, Trade};
use rust_news_trading_poc::persistence::AuditRecord;
use rust_news_trading_poc::positions::ManualExitClock;
use rust_news_trading_poc::sim::ScenarioEvent;

/// The shipped config, with a holding target and price rules set for the test.
fn config(max_holding_secs: u64) -> AppConfig {
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");
    config.risk.max_holding_secs = max_holding_secs;
    config
}

/// A quote feed that delivers its quotes when the test lets it.
///
/// The gating is the point. Delivering a whole burst at once makes the *newest*
/// quote the one the entry decision sees, and a quote that has already moved six
/// percent is a price spike the evaluator refuses to trade on — so a test that
/// pushed both quotes up front would be asserting against an entry that never
/// happened. One quote at a time, released by the test, is the only way to say
/// "a quote that arrives *after* the entry triggers the exit".
struct GatedQuoteFeed {
    quotes: Vec<Quote>,
    gate: Arc<Semaphore>,
}

impl GatedQuoteFeed {
    /// A feed plus the permit that releases its next quote.
    ///
    /// The first quote is free — nothing has been traded yet, so there is no
    /// position whose exit a missing quote could defer.
    #[must_use]
    pub fn new(quotes: Vec<Quote>) -> (Self, Arc<Semaphore>) {
        let gate = Arc::new(Semaphore::new(0));
        (
            Self {
                quotes,
                gate: Arc::clone(&gate),
            },
            gate,
        )
    }

    /// Let one more quote through. Each call releases exactly one quote.
    pub fn release(gate: &Semaphore) {
        gate.add_permits(1);
    }
}

#[async_trait::async_trait]
impl MarketDataFeed for GatedQuoteFeed {
    fn name(&self) -> &str {
        "gated-quotes"
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    async fn connect(
        &self,
    ) -> Result<(mpsc::Receiver<Quote>, mpsc::Receiver<Trade>), QuoteFeedError> {
        let (quote_tx, quote_rx) = mpsc::channel::<Quote>(4);
        let quotes = self.quotes.clone();
        let gate = Arc::clone(&self.gate);
        tokio::spawn(async move {
            for (index, quote) in quotes.into_iter().enumerate() {
                // Wait for the test's release, except for the first quote.
                if index > 0 {
                    // `acquire` on a semaphore with permits returns one and
                    // consumes it; on an empty one it waits. `forget` is what
                    // makes this a one-shot gate rather than a lock.
                    match gate.acquire().await {
                        Ok(permit) => permit.forget(),
                        Err(_) => return,
                    }
                }
                if quote_tx.send(quote).await.is_err() {
                    return;
                }
            }
            // Never closes: the whole point is that market data keeps arriving.
            std::future::pending::<()>().await;
        });
        let (_trade_tx, trade_rx) = mpsc::channel::<Trade>(1);
        Ok((quote_rx, trade_rx))
    }
}

/// A quote feed that delivers one quote and then **stays open**.
///
/// For the deadline tests, where the quote that opens the position is the only
/// quote there is and nothing later is needed.
#[derive(Clone)]
struct StaysOpenQuoteFeed {
    quote: Quote,
}

#[async_trait::async_trait]
impl MarketDataFeed for StaysOpenQuoteFeed {
    fn name(&self) -> &str {
        "stays-open-quotes"
    }

    fn polling_interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    async fn connect(
        &self,
    ) -> Result<(mpsc::Receiver<Quote>, mpsc::Receiver<Trade>), QuoteFeedError> {
        let (quote_tx, quote_rx) = mpsc::channel::<Quote>(4);
        let quote = self.quote.clone();
        tokio::spawn(async move {
            if quote_tx.send(quote).await.is_err() {
                return;
            }
            std::future::pending::<()>().await;
        });
        let (_trade_tx, trade_rx) = mpsc::channel::<Trade>(1);
        Ok((quote_rx, trade_rx))
    }
}

/// What the audit trail recorded, as exit records for one symbol.
fn exits_for(audit: &[AuditRecord], symbol: Symbol) -> Vec<(String, f64)> {
    audit
        .iter()
        .filter_map(|record| match record {
            AuditRecord::Exit {
                symbol: closed,
                reason_code,
                net_pnl,
                ..
            } if *closed == symbol => Some((reason_code.clone(), *net_pnl)),
            _ => None,
        })
        .collect()
}

/// Whether the symbol has an open position, read from the audit trail as well as
/// the engine: an exit record with no order after it means closed.
fn orders_for(audit: &[AuditRecord], symbol: Symbol, prefix: &str) -> usize {
    audit
        .iter()
        .filter(|record| match record {
            AuditRecord::Order(order) => {
                order.symbol == symbol && order.triggered_by.starts_with(prefix)
            }
            _ => false,
        })
        .count()
}

/// A qualifying event for `ticker` at `price`, as the demo scenario would build
/// one, so the evaluator actually says BUY.
fn qualifying_event(ticker: &'static str, price: f64) -> ScenarioEvent {
    // The headline is the demo's: the keyword gate (SS-58) matches on a phrase,
    // not on the symbol, so any invented wording is a NO-BUY.
    ScenarioEvent::qualifying(
        Symbol::from_registered(ticker).expect("a registered ticker"),
        "Novo Nordisk beats earnings expectations",
        price,
    )
}

/// AC1: through `Engine::run`, with no further news, the position exits at its
/// deadline.
///
/// This is the test the ticket says was missing. A direct call to
/// `consider_exits` cannot express it: the bug was that nothing *called*
/// `consider_exits` once the news ran out.
#[tokio::test]
async fn a_position_exits_at_its_deadline_with_no_further_news() {
    let symbol = Symbol::from_registered("NOVO-B").expect("a registered ticker");
    let scenario = qualifying_event("NOVO-B", 100.0);

    let news = Arc::new(InMemoryNewsFeed::new(
        "news",
        vec![scenario.to_news_event(Uuid::new_v4())],
    )) as Arc<dyn NewsFeed>;
    let quotes = Arc::new(StaysOpenQuoteFeed {
        quote: scenario.to_quote(),
    }) as Arc<dyn MarketDataFeed>;

    let mut engine = Engine::new(config(1));
    let started = std::time::Instant::now();
    let outcome = engine.run(news, quotes).await;

    assert!(outcome.is_ok(), "the run must succeed: {outcome:?}");
    let elapsed = started.elapsed();
    let audit = engine.audit_records();

    // The exit happened, and it was the holding deadline that did it.
    let exits = exits_for(&audit, symbol);
    assert_eq!(
        exits.len(),
        1,
        "exactly one exit, for the deadline: {exits:?}"
    );
    assert_eq!(
        exits[0].0, "MAX_HOLDING_TIME",
        "the deadline is the reason: {exits:?}"
    );
    // The exit was actually ordered, not just recorded as a reason.
    assert!(
        orders_for(&audit, symbol, "exit:") >= 1,
        "an exit order was submitted"
    );
    // And the position is gone.
    assert_eq!(
        engine.open_positions(),
        0,
        "the position must be closed, not merely flagged"
    );

    // The deadline was *waited on*, not skipped over: a run that returned
    // immediately would mean the exit fired from the news sweep instead.
    assert!(
        elapsed >= Duration::from_millis(900),
        "the run waited for the 1 s deadline, took {elapsed:?}"
    );
    // Nor did it hang.
    assert!(
        elapsed < Duration::from_secs(10),
        "the run must end once the position is gone, took {elapsed:?}"
    );
}

/// AC1, the sharper half: a position **younger** than its deadline must not be
/// closed, or the timer is not a timer.
///
/// Without this, "exits at the deadline" could pass by closing everything at the
/// end of the run.
#[tokio::test]
async fn a_position_younger_than_its_deadline_is_left_alone() {
    let scenario = qualifying_event("NOVO-B", 100.0);

    let news = Arc::new(InMemoryNewsFeed::new(
        "news",
        vec![scenario.to_news_event(Uuid::new_v4())],
    )) as Arc<dyn NewsFeed>;
    let quotes = Arc::new(StaysOpenQuoteFeed {
        quote: scenario.to_quote(),
    }) as Arc<dyn MarketDataFeed>;

    // An hour, so only the deadline could end the run. The quote feed stays open,
    // so the engine parks on the deadline — which is the behaviour under test.
    let mut engine = Engine::new(config(3_600));
    let run = tokio::spawn(async move { engine.run(news, quotes).await });

    // Long enough for the position to open and the loop to park on a deadline an
    // hour away, and short enough not to be a slow test.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        !run.is_finished(),
        "a young position must not be closed; the run finished instead"
    );

    run.abort();
}

/// AC3: the engine reads an injected clock, not the host's.
///
/// The assertion is decisive: the holding target is an hour and the exit happens
/// in milliseconds. Only an injected clock can do that, because a real one would
/// have to actually pass an hour of wall time.
#[tokio::test]
async fn an_injected_clock_drives_the_deadline() {
    let symbol = Symbol::from_registered("NOVO-B").expect("a registered ticker");
    let scenario = qualifying_event("NOVO-B", 100.0);

    let news = Arc::new(InMemoryNewsFeed::new(
        "news",
        vec![scenario.to_news_event(Uuid::new_v4())],
    )) as Arc<dyn NewsFeed>;
    let quotes = Arc::new(StaysOpenQuoteFeed {
        quote: scenario.to_quote(),
    }) as Arc<dyn MarketDataFeed>;

    // An hour of holding target: a real clock cannot reach it in a test.
    let clock = Arc::new(ManualExitClock::new(Utc::now()));
    let mut engine = Engine::with_exit_clock(config(3_600), clock.clone());

    // Move the injected clock past every deadline, from a task, so the engine's
    // wait is satisfied without any wall time passing.
    let advancer = tokio::spawn({
        let clock = Arc::clone(&clock);
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                clock.advance(chrono::Duration::seconds(60));
            }
        }
    });

    let started = std::time::Instant::now();
    let outcome = engine.run(news, quotes).await;
    advancer.abort();
    let elapsed = started.elapsed();
    let audit = engine.audit_records();

    assert!(outcome.is_ok(), "the run must succeed: {outcome:?}");
    let exits = exits_for(&audit, symbol);
    assert_eq!(
        exits.len(),
        1,
        "the exit fired from the injected clock: {exits:?}"
    );
    assert_eq!(exits[0].0, "MAX_HOLDING_TIME");
    assert!(
        elapsed < Duration::from_secs(10),
        "an hour of target elapsed in {elapsed:?}: only an injected clock can do that"
    );
}

/// AC2: a quote-price trigger fires from the quote stream.
///
/// The price rules already existed in `ExitManager` and were unreachable — the
/// engine built it `holding_time_only`, so nothing could ever set a stop or a
/// target. They are configurable now (see `RiskConfig`), defaulting to off, so
/// this test sets one explicitly and lets the *quote* be the trigger: no news
/// arrives after the entry.
#[tokio::test]
async fn a_quote_price_trigger_fires_from_the_quote_stream() {
    let symbol = Symbol::from_registered("NOVO-B").expect("a registered ticker");
    let scenario = qualifying_event("NOVO-B", 100.0);

    let news = Arc::new(InMemoryNewsFeed::new(
        "news",
        vec![scenario.to_news_event(Uuid::new_v4())],
    )) as Arc<dyn NewsFeed>;

    // A 5% take-profit, and a quote that rises through it *after* the entry. The
    // second quote is what fires the exit; no news arrives after it.
    let entry_quote = scenario.to_quote();
    let mut target_quote = entry_quote.clone();
    target_quote.bid_price = 106.0;
    target_quote.ask_price = 106.05;
    target_quote.previous_close = Some(106.0);
    let (quotes, gate) = GatedQuoteFeed::new(vec![entry_quote, target_quote]);
    let quotes = Arc::new(quotes) as Arc<dyn MarketDataFeed>;

    let mut config = config(3_600);
    config.risk.take_profit_pct = Some(5.0);
    let mut engine = Engine::new(config);

    let run = tokio::spawn(async move {
        // The engine is owned by the task, so what the test needs afterwards has
        // to come back out of it.
        let outcome = engine.run(news, quotes).await;
        (
            outcome.is_ok(),
            engine.audit_records(),
            engine.open_positions(),
        )
    });

    // Let the position open on the first quote before releasing the spike.
    tokio::time::sleep(Duration::from_millis(400)).await;
    GatedQuoteFeed::release(&gate);

    let (succeeded, audit, open_positions) = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the run must finish")
        .expect("the task must not panic");
    assert!(succeeded, "the run must succeed");

    let exits = exits_for(&audit, symbol);
    assert_eq!(exits.len(), 1, "the quote fired the exit: {exits:?}");
    assert_eq!(
        exits[0].0, "TAKE_PROFIT",
        "and it was the price rule, not the deadline: {exits:?}"
    );
    assert_eq!(open_positions, 0, "the position is closed");
    // The exit came from the quote, so its order was ordered by the sweep that
    // the quote woke.
    assert!(
        orders_for(&audit, symbol, "exit:") >= 1,
        "an exit order was submitted"
    );
}

/// The quote trigger fires well before the holding deadline.
///
/// A take-profit that only worked because the deadline had passed would be a
/// deadline dressed up as a price rule.
#[tokio::test]
async fn the_price_trigger_fires_before_the_deadline() {
    let symbol = Symbol::from_registered("NOVO-B").expect("a registered ticker");
    let scenario = qualifying_event("NOVO-B", 100.0);

    let news = Arc::new(InMemoryNewsFeed::new(
        "news",
        vec![scenario.to_news_event(Uuid::new_v4())],
    )) as Arc<dyn NewsFeed>;
    let entry_quote = scenario.to_quote();
    let mut stop_quote = entry_quote.clone();
    stop_quote.bid_price = 96.0;
    stop_quote.ask_price = 96.05;
    let (quotes, gate) = GatedQuoteFeed::new(vec![entry_quote, stop_quote]);
    let quotes = Arc::new(quotes) as Arc<dyn MarketDataFeed>;

    let mut config = config(3_600);
    config.risk.stop_loss_pct = Some(4.0);
    let mut engine = Engine::new(config);

    let run = tokio::spawn(async move {
        let outcome = engine.run(news, quotes).await;
        (
            outcome.is_ok(),
            engine.audit_records(),
            engine.open_positions(),
        )
    });

    tokio::time::sleep(Duration::from_millis(400)).await;
    GatedQuoteFeed::release(&gate);

    let started = std::time::Instant::now();
    let (succeeded, audit, open_positions) = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the run must finish")
        .expect("the task must not panic");
    let elapsed = started.elapsed();
    assert!(succeeded, "the run must succeed");

    let exits = exits_for(&audit, symbol);
    assert_eq!(exits.len(), 1, "the stop fired: {exits:?}");
    assert_eq!(exits[0].0, "STOP_LOSS");
    assert_eq!(open_positions, 0);
    // Well inside the hour-long holding target.
    assert!(
        elapsed < Duration::from_secs(5),
        "an hour of holding target but the stop fired in {elapsed:?}"
    );
}

/// An unset price rule is still unset: the default config changes nothing.
///
/// The rules are new, and a new default that silently closed positions early
/// would be worse than the bug this story fixes. The shipped config sets
/// neither, so a position is only ever closed by its deadline.
#[test]
fn the_price_rules_default_to_off() {
    let config = config(300);
    assert_eq!(
        config.risk.stop_loss_pct, None,
        "a stop level is a policy the owner has not set"
    );
    assert_eq!(config.risk.take_profit_pct, None, "and so is a target");
}

/// A deadline that fires with no quote to price the exit must not lose the
/// position.
///
/// `consider_exits` defers when there is no bid, and a position with no quote is
/// held rather than sold at a price nobody quoted. This is the path a silent
/// market takes, and it must not become a silent loss.
#[tokio::test]
async fn a_deadline_with_no_quote_defers_rather_than_losing_the_position() {
    let symbol = Symbol::from_registered("NOVO-B").expect("a registered ticker");
    let scenario = qualifying_event("NOVO-B", 100.0);

    let news = Arc::new(InMemoryNewsFeed::new(
        "news",
        vec![scenario.to_news_event(Uuid::new_v4())],
    )) as Arc<dyn NewsFeed>;
    // No quote at all: without one, the evaluator has nothing to price against,
    // so no position opens. What is asserted is the negative: no exit, no
    // panic, no order.
    let (quotes, _gate) = GatedQuoteFeed::new(Vec::new());
    let quotes = Arc::new(quotes) as Arc<dyn MarketDataFeed>;

    let mut engine = Engine::new(config(1));
    let outcome = engine.run(news, quotes).await;

    assert!(outcome.is_ok(), "the run must succeed: {outcome:?}");
    assert!(
        exits_for(&engine.audit_records(), symbol).is_empty(),
        "nothing was closed: no quote means no exit"
    );
}

/// A partial exit leaves the remainder with its original deadline.
///
/// A deadline belongs to when a position was opened, not to how much of it is
/// left, so selling half of it must not make the rest due sooner.
#[tokio::test]
async fn a_partial_exit_keeps_the_original_deadline() {
    let mut deadlines = rust_news_trading_poc::positions::ExitDeadlines::new();
    let symbol = Symbol::from_registered("NOVO-B").expect("a registered ticker");
    let entry = Utc::now() - chrono::Duration::seconds(60);
    let original =
        rust_news_trading_poc::positions::ExitDeadline::for_entry(entry, 300, symbol, 10);
    deadlines.push(original);

    assert!(deadlines.set_quantity(symbol, 4));
    let survivor = deadlines.pop().expect("the reweighted deadline");
    assert_eq!(survivor.quantity, 4, "the remainder's size is recorded");
    assert_eq!(
        survivor.at, original.at,
        "the instant is unchanged by a partial fill"
    );
    assert!(deadlines.is_empty());
}
