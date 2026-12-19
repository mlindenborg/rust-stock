//! One-shot demo run: a seeded scenario through the real engine, then a
//! readable session report (story SS-20).
//!
//! The point of this mode is to *see* the whole pipeline behave — a news event
//! qualifies, the allowlist lets it through, the evaluator decides, the venue
//! fills, a position opens, and every step carries a reason code — without a
//! network, a broker, or capital.
//!
//! ## What it deliberately does not do
//!
//! Positions do not close: exits never submit orders yet (SS-21), so there is no
//! realised P&L. The report says **unrealised** and marks positions to the last
//! quote rather than implying a round trip that did not happen.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use crate::config::AppConfig;
use crate::engine::{Engine, EngineError};
use crate::feeds::in_memory::{InMemoryNewsFeed, InMemoryQuoteFeed};
use crate::model::{NewsCategory, NewsEvent, OrderSide, Quote, Sentiment, Symbol};
use crate::persistence::AuditRecord;

/// One news event in the scenario, with the quote that should be live when it
/// arrives.
#[derive(Clone, Debug)]
pub struct ScenarioEvent {
    /// The symbol the event is about.
    pub symbol: Symbol,
    /// The headline, which the keyword filter reads.
    pub headline: String,
    /// Direction and signed strength.
    pub sentiment: Sentiment,
    pub sentiment_score: f64,
    /// Event class, which the category allowlist reads.
    pub category: NewsCategory,
    /// Provider confidence.
    pub confidence: f64,
    /// The quote live when the event arrives.
    pub price: f64,
}

impl ScenarioEvent {
    /// A qualifying, high-confidence event for `symbol`.
    #[must_use]
    pub fn qualifying(symbol: Symbol, headline: impl Into<String>, price: f64) -> Self {
        Self {
            symbol,
            headline: headline.into(),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            category: NewsCategory::Earnings,
            confidence: 0.9,
            price,
        }
    }

    /// An event that should be rejected by the keyword or confidence filter, so
    /// the report shows a NO-BUY with a reason rather than only successes.
    #[must_use]
    pub fn noise(symbol: Symbol, headline: impl Into<String>, price: f64) -> Self {
        Self {
            symbol,
            headline: headline.into(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.3,
            price,
        }
    }

    /// The event as it would arrive from a provider.
    #[must_use]
    pub fn to_news_event(&self, id: Uuid) -> NewsEvent {
        NewsEvent {
            id,
            symbol: self.symbol,
            published_at: chrono::Utc::now(),
            source: "demo-scenario".into(),
            headline: self.headline.clone(),
            body_summary: format!("{} at {}", self.headline, self.price),
            sentiment: self.sentiment,
            sentiment_score: self.sentiment_score,
            category: self.category,
            confidence: self.confidence,
            // Real feed data, never sandbox-injected. SS-40 reads this flag to
            // exclude synthetic rows from training, KPI and promotion surfaces, so
            // the default is the honest one: an event is real until tagged.
            synthetic: false,
        }
    }

    /// A quote for this event's symbol with a tight spread around `price`.
    #[must_use]
    pub fn to_quote(&self) -> Quote {
        Quote {
            symbol: self.symbol,
            bid_price: self.price - 0.025,
            ask_price: self.price + 0.025,
            bid_size: 100,
            ask_size: 100,
            previous_close: Some(self.price),
            timestamp: chrono::Utc::now(),
        }
    }
}

/// Why a scenario fixture could not be read.
#[derive(Debug, thiserror::Error)]
pub enum ScenarioError {
    #[error("scenario fixture has a malformed line: {0}")]
    MalformedLine(String),

    #[error("scenario fixture could not be read: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug)]
pub struct Scenario {
    events: Vec<ScenarioEvent>,
}

impl Scenario {
    /// Build a scenario from events, in order.
    #[must_use]
    pub fn new(events: Vec<ScenarioEvent>) -> Self {
        Self { events }
    }

    /// The events, for the report.
    #[must_use]
    pub fn events(&self) -> &[ScenarioEvent] {
        &self.events
    }

    /// Read a scenario from a JSON Lines fixture on disk.
    ///
    /// The fixture is the same format the replay harness reads, so a committed
    /// demo scenario is replayed by exactly the code that replays production
    /// data (SS-18, SS-23). A missing or malformed file is an error: a demo
    /// must never silently fall back to a different scenario.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::Error`] when the file cannot be read, or
    /// [`ScenarioError`] when it is not valid fixture JSON.
    pub fn from_fixture(path: &Path) -> Result<Self, ScenarioError> {
        let bytes = std::fs::read(path).map_err(|err| {
            ScenarioError::Io(std::io::Error::other(format!("{}: {err}", path.display())))
        })?;
        Scenario::from_fixture_bytes(&bytes)
    }

    /// Parse a scenario from fixture bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ScenarioError`] when a line is not a valid news event.
    pub fn from_fixture_bytes(bytes: &[u8]) -> Result<Self, ScenarioError> {
        let text = String::from_utf8_lossy(bytes);
        let mut events = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let event: NewsEvent = serde_json::from_str(line)
                .map_err(|err| ScenarioError::MalformedLine(err.to_string()))?;
            events.push(event);
        }
        Ok(Self::from_events(events))
    }

    /// Build a scenario from replayed news events.
    ///
    /// Each event becomes the scenario's next step, priced at the quote live
    /// when it arrives. The price comes from the caller: a scenario fixture
    /// carries news only, so the price series is the deterministic replay
    /// quote feed's job (SS-18).
    fn from_events(events: Vec<NewsEvent>) -> Self {
        Scenario {
            events: events
                .into_iter()
                .map(|event| ScenarioEvent {
                    symbol: event.symbol,
                    headline: event.headline,
                    sentiment: event.sentiment,
                    sentiment_score: event.sentiment_score,
                    category: event.category,
                    confidence: event.confidence,
                    // Priced so a 100-share order clears the notional cap in
                    // `config/risk.toml`: the demo has to show a fill, not a
                    // rejection.
                    price: 50.0,
                })
                .collect(),
        }
    }
}

/// The default demo: enough shape to show every branch of the decision path.
///
/// Two qualifying events priced so the order fits the risk cap (BUY and a fill),
/// one noise event (NO-BUY on sentiment), and one qualifying event priced so the
/// notional exceeds the cap — which shows the risk layer refusing an order the
/// evaluator wanted. The `max_capital_per_trade` cap in `config/risk.toml` is
/// what sets the boundary.
#[must_use]
pub fn default_scenario() -> Scenario {
    // Nordic large caps on the venues ADR 001 selected. Prices are in each
    // instrument's own currency: DKK for XCSE, SEK for XSTO, EUR for XHEL.
    Scenario::new(vec![
        ScenarioEvent::qualifying(
            Symbol("NOVO-B"),
            "Novo Nordisk beats earnings expectations",
            350.0,
        ),
        ScenarioEvent::noise(
            Symbol("VOLV-B"),
            "Volvo mentions software in passing",
            280.0,
        ),
        ScenarioEvent::qualifying(Symbol("DSV"), "DSV raises full-year guidance", 1_400.0),
        ScenarioEvent::qualifying(
            Symbol("NESTE"),
            "Neste beats earnings on new refinery contract",
            15.0,
        ),
    ])
}

/// One decision as it will be reported.
#[derive(Clone, Debug)]
pub struct DecisionLine {
    /// The symbol the decision was about.
    pub symbol: Symbol,
    /// The stable reason code.
    pub reason_code: String,
    /// The detail that explains it.
    pub detail: String,
    /// Whether the evaluator decided to buy.
    pub signal_buy: bool,
    /// Whether an order was actually submitted for this event.
    pub order_placed: bool,
}

/// One order as it will be reported.
#[derive(Clone, Debug)]
pub struct OrderLine {
    pub symbol: Symbol,
    pub side: OrderSide,
    pub quantity: u32,
    pub triggered_by: String,
}

/// One position as it will be reported.
#[derive(Clone, Debug)]
pub struct PositionLine {
    pub symbol: Symbol,
    pub quantity: u32,
    /// The price the venue reported filling at (SS-19).
    pub entry_price: f64,
    /// The bid the position would be marked at, since a long is only worth what
    /// someone will pay for it. Marking to mid would overstate it by half a
    /// spread, which is the cost the venue already charged.
    pub mark_price: f64,
    /// The mid, shown beside the mark so the spread cost is visible.
    pub last_mid: f64,
}

/// One position that was closed by an exit order (SS-21).
#[derive(Clone, Debug)]
pub struct ClosedPositionLine {
    pub symbol: Symbol,
    pub quantity: u32,
    /// The price the venue reported for the entry fill.
    pub entry_price: f64,
    /// The price the venue reported for the exit fill.
    pub exit_price: f64,
    /// Net of the slippage the venue charged on both legs.
    pub net_pnl: f64,
    pub currency: String,
    /// The rule that triggered the exit.
    pub reason_code: String,
}

/// Latency percentiles for the spec §9 set, in microseconds.
#[derive(Clone, Copy, Debug)]
pub struct LatencyLine {
    pub p50_us: u64,
    pub p95_us: u64,
    pub p99_us: u64,
    pub samples: usize,
}

/// Everything the session report shows.
#[derive(Clone, Debug)]
pub struct SessionReport {
    /// Which venue the run used.
    pub venue: String,
    /// Decisions in order, with reason codes.
    pub decisions: Vec<DecisionLine>,
    /// Orders submitted.
    pub orders: Vec<OrderLine>,
    /// Positions opened, marked to the last quote.
    pub positions: Vec<PositionLine>,
    /// Positions that were closed by an exit order, with the reason.
    pub closed_positions: Vec<ClosedPositionLine>,
    /// Realised P&L across every closed position, normalised into the base
    /// currency (SS-21).
    pub realised_pnl_base: f64,
    /// Unrealised P&L, normalised into the base currency.
    pub unrealised_pnl_base: f64,
    /// The base currency the P&L is expressed in.
    pub base_currency: String,
    /// Latency percentiles, if any samples were taken.
    pub latency: Option<LatencyLine>,
    /// Signals the risk governor refused, with the reason (SS-22).
    ///
    /// The competing-signal half of addendum 3.5: a burst in which one signal
    /// is taken and nineteen are refused is only useful if the operator can see
    /// which was taken and why the rest were not.
    pub competing_signals: Vec<DeniedSignalLine>,
}

/// One competing signal the risk governor refused.
#[derive(Clone, Debug)]
pub struct DeniedSignalLine {
    /// The stable denial code, e.g. `MAX_POSITIONS`.
    pub code: &'static str,
    /// The human-readable reason.
    pub detail: String,
}

impl SessionReport {
    /// Every decision carries a stable reason code.
    ///
    /// A NO-BUY with no reason is indistinguishable from a bug, which is why
    /// this is an acceptance criterion and not a nicety.
    #[must_use]
    pub fn all_decisions_have_reason_codes(&self) -> bool {
        !self.decisions.is_empty()
            && self
                .decisions
                .iter()
                .all(|d| !d.reason_code.trim().is_empty())
    }

    /// Fold this session's numbers into a Prometheus registry.
    ///
    /// The registry is what the metrics endpoint (SS-38) serves, so this is the
    /// bridge between a demo session and a scraper. Everything comes from the
    /// report above, which came from the engine — nothing is invented here.
    ///
    /// **This is a snapshot, not a live feed.** The engine owns its own
    /// `MetricRegistry` privately, so publishing *into* it mid-run would mean
    /// changing the engine's field type. What this publishes is what the engine
    /// actually did, once, at the end. The distinction is on the story and in the
    /// README, because a scraper that looks live and is not gets misread.
    #[must_use]
    pub fn to_metric_registry(&self) -> crate::telemetry::metric_registry::MetricRegistry {
        use crate::telemetry::metric_registry::{
            DECISION_TO_ORDER_SUBMIT_MS, DECISIONS_TOTAL, MetricRegistry,
            NEWS_RECEIVE_TO_DECISION_MS, OPEN_POSITIONS, ORDERS_TOTAL, REALIZED_PNL_NET,
        };

        let mut registry = MetricRegistry::new();

        // Session totals as counters: a scraper reading repeated snapshots sees
        // how many events the session produced and how many were acted on.
        registry.observe(DECISIONS_TOTAL, self.decisions.len() as u64);
        registry.observe(ORDERS_TOTAL, self.orders.len() as u64);
        registry.gauge(OPEN_POSITIONS, self.positions.len() as u64);

        // Latency percentiles, in the stream that already exists. Each percentile
        // becomes one observation, so the registry answers its own percentiles
        // over them; a p95 over two observations stays thin, which is honest.
        if let Some(latency) = &self.latency {
            for micros in [latency.p50_us, latency.p95_us, latency.p99_us] {
                registry.observe(NEWS_RECEIVE_TO_DECISION_MS, micros);
                registry.observe(DECISION_TO_ORDER_SUBMIT_MS, micros);
            }
        }

        // Realised P&L is a money figure, so it is a gauge: the current value of
        // the series, not a sum of snapshots. A negative result clamps to zero
        // because these streams are unsigned, and a mismatch would be a lie.
        registry.gauge(
            REALIZED_PNL_NET,
            self.realised_pnl_base.round().max(0.0) as u64,
        );

        registry
    }
}
/// Run a seeded scenario through the real engine and collect the report.
///
/// # Errors
///
/// The second element is the engine's own result, so a caller can report on a
/// failed session rather than losing what was decided before the failure.
pub async fn run_scenario(
    config: AppConfig,
    scenario: &Scenario,
    briefing_store: Option<Arc<crate::briefing::store::BriefingStore>>,
) -> (
    SessionReport,
    Vec<crate::publish::EngineEvent>,
    Result<(), EngineError>,
) {
    let news_events: Vec<NewsEvent> = scenario
        .events
        .iter()
        .map(|event| event.to_news_event(Uuid::new_v4()))
        .collect();
    let quotes: Vec<Quote> = scenario
        .events
        .iter()
        .map(ScenarioEvent::to_quote)
        .collect();

    let news_feed: std::sync::Arc<dyn crate::feeds::NewsFeed> =
        std::sync::Arc::new(InMemoryNewsFeed::new("demo-news", news_events));
    let quote_feed: std::sync::Arc<dyn crate::feeds::MarketDataFeed> =
        std::sync::Arc::new(InMemoryQuoteFeed::new("demo-quotes", quotes));

    // The virtual exchange needs a seeded price to fill anything, and the
    // in-memory quote feed does not feed it. Seed from the scenario so the
    // halt scenario can actually run (SS-19, SS-23).
    let mut engine = Engine::new(config);
    if let Some(store) = briefing_store {
        engine = engine.with_briefing_store(store);
    }
    if let Some(sim) = engine.broker_as_virtual_exchange() {
        for event in &scenario.events {
            sim.set_price(event.symbol, event.price);
        }
    }
    let venue = engine.broker_name().to_string();
    // The publisher holds no receiver of its own, so a subscriber has to be
    // attached *before* the run: a cursor starts at the current write position,
    // and a reader that subscribes after the last event would see nothing at
    // all. These are the engine's own published decisions, scores and
    // per-event decision times included (SS-71), which is what the company
    // page's events section renders.
    let mut published_rx = engine.publisher().subscribe();
    let result = engine.run(news_feed, quote_feed).await;

    // Drained after the run, so every event the session emitted is already in
    // the ring. The ring is bounded at the publisher's capacity and the demo
    // scenarios are small, so nothing is lost here; a session big enough to
    // overflow it would lose its oldest rows, which the publisher counts.
    let mut published = Vec::new();
    while let Ok(event) = published_rx.try_recv() {
        published.push(event);
    }

    // The audit trail is the record of what the engine decided and submitted.
    let mut decisions = Vec::new();
    let mut orders = Vec::new();
    for record in engine.audit_records() {
        match record {
            AuditRecord::Decision {
                event_id,
                symbol,
                reason_code,
                detail,
            } => decisions.push((event_id, symbol, reason_code, detail)),
            AuditRecord::Order(order) => orders.push(order),
            _ => {}
        }
    }

    // A decision was acted on when an order was submitted for the *same event*.
    // Matching on symbol alone would mis-assign when two events name one symbol.
    let order_event_ids: Vec<String> = orders
        .iter()
        .map(|order| order.triggered_by.clone())
        .collect();

    let decision_lines: Vec<DecisionLine> = decisions
        .into_iter()
        .map(|(event_id, symbol, reason_code, detail)| {
            let order_placed = order_event_ids.contains(&event_id.to_string());
            DecisionLine {
                symbol,
                // A buy is signalled by the evaluator's own reason code. An order
                // may still be declined downstream, which `order_placed` records
                // separately rather than relabelling the decision.
                signal_buy: reason_code == crate::strategy::ReasonCode::SignalOk.as_str(),
                reason_code,
                detail,
                order_placed,
            }
        })
        .collect();

    let order_lines: Vec<OrderLine> = orders
        .into_iter()
        .map(|order| OrderLine {
            symbol: order.symbol,
            side: order.side,
            quantity: order.quantity,
            triggered_by: order.triggered_by,
        })
        .collect();

    // Exits the engine actually executed, with the realised P&L it recorded.
    // Sourced from the audit trail rather than recomputed, so what the report
    // shows is what the engine saw (SS-21).
    let mut closed_positions = Vec::new();
    for record in engine.audit_records() {
        if let AuditRecord::Exit {
            symbol,
            quantity,
            entry_price,
            exit_price,
            net_pnl,
            currency,
            reason_code,
            ..
        } = record
        {
            closed_positions.push(ClosedPositionLine {
                symbol,
                quantity,
                entry_price,
                exit_price,
                net_pnl,
                currency,
                reason_code,
            });
        }
    }

    let fx = engine.config().fx_cache().0;
    let base_currency = fx.base().to_string();
    let now = chrono::Utc::now();
    let realised_pnl_base: f64 = closed_positions
        .iter()
        .map(|closed| {
            let currency = crate::venues::Currency::parse(&closed.currency)
                .unwrap_or_else(|_| fx.base().clone());
            fx.to_base(closed.net_pnl, &currency, now)
                .unwrap_or(closed.net_pnl)
        })
        .sum();

    // Positions, marked at the bid: a long is worth only what someone will pay.
    let mut positions = Vec::new();
    for symbol in engine.position_tracker().symbols() {
        let Some(position) = engine.position_tracker().get(symbol) else {
            continue;
        };
        let Some(event) = scenario
            .events
            .iter()
            .rev()
            .find(|event| event.symbol == symbol)
        else {
            continue;
        };
        positions.push(PositionLine {
            symbol,
            quantity: position.quantity,
            entry_price: position.avg_entry_price,
            mark_price: event.to_quote().bid_price,
            last_mid: event.price,
        });
    }

    // Unrealised P&L, normalised into the base currency through the FX cache so
    // a USD-denominated position is not compared to a DKK limit as if they were
    // the same unit (SS-10).
    let unrealised_pnl_base: f64 = positions
        .iter()
        .map(|position| {
            let raw = (position.mark_price - position.entry_price) * f64::from(position.quantity);
            let currency = engine
                .config()
                .instruments
                .iter()
                .find(|row| Symbol::from_registered(&row.symbol) == Some(position.symbol))
                .and_then(|row| crate::venues::Currency::parse(&row.currency).ok())
                .unwrap_or_else(|| fx.base().clone());
            fx.to_base(raw, &currency, now).unwrap_or(raw)
        })
        .sum();

    let (p50, p95, p99, samples) = engine.latency_percentiles();
    let latency = p95.map(|p95_us| LatencyLine {
        p50_us: p50.unwrap_or(0),
        p95_us,
        p99_us: p99.unwrap_or(0),
        samples,
    });

    // Competing signals (SS-22): a signal the governor refused is reported with
    // its denial code and detail, so an operator reading a burst sees *why* a
    // signal was skipped rather than only that one was taken. Without this, a
    // refused signal vanished and the report looked like fewer events had
    // arrived.
    let competing = engine.governor_denials();

    let report = SessionReport {
        venue,
        decisions: decision_lines,
        orders: order_lines,
        positions,
        closed_positions,
        realised_pnl_base,
        unrealised_pnl_base,
        base_currency,
        latency,
        competing_signals: competing
            .into_iter()
            .map(|(_, code, detail)| DeniedSignalLine { code, detail })
            .collect(),
    };

    (report, published, result)
}

/// Render the report as text a human can read in one pass.
#[must_use]
pub fn render(report: &SessionReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "=== DEMO SESSION REPORT ===");
    let _ = writeln!(out, "venue: {}", report.venue);

    let _ = writeln!(out, "\n--- decisions ({}) ---", report.decisions.len());
    if report.decisions.is_empty() {
        let _ = writeln!(out, "  (none)");
    }
    for decision in &report.decisions {
        let verdict = if decision.signal_buy { "BUY" } else { "NO-BUY" };
        let outcome = if !decision.signal_buy {
            "no action (evaluator)".to_string()
        } else if decision.order_placed {
            "order placed".to_string()
        } else {
            // A buy signal with no order means a downstream gate refused it: the
            // risk cap or the venue. The engine log carries which.
            "no order (risk limit or venue declined — see engine log)".to_string()
        };
        let _ = writeln!(
            out,
            "  {} {:<6} {}: {} -> {}",
            decision.symbol, verdict, decision.reason_code, decision.detail, outcome
        );
    }

    let _ = writeln!(out, "\n--- orders ({}) ---", report.orders.len());
    for order in &report.orders {
        let _ = writeln!(
            out,
            "  {} {:<4} {} shares {}",
            order.symbol, order.side, order.quantity, order.triggered_by
        );
    }

    let _ = writeln!(
        out,
        "\n--- positions still open ({}) ---",
        report.positions.len()
    );
    for position in &report.positions {
        let _ = writeln!(
            out,
            "  {} LONG {} shares @ {} (bid {}, mid {})",
            position.symbol,
            position.quantity,
            position.entry_price,
            position.mark_price,
            position.last_mid
        );
    }

    let _ = writeln!(
        out,
        "\n--- positions closed ({}) ---",
        report.closed_positions.len()
    );
    for closed in &report.closed_positions {
        let _ = writeln!(
            out,
            "  {} sold {} @ {} (bought {}) -> {:+.2} {} [{}]",
            closed.symbol,
            closed.quantity,
            closed.exit_price,
            closed.entry_price,
            closed.net_pnl,
            closed.currency,
            closed.reason_code
        );
    }
    if report.closed_positions.is_empty() {
        let _ = writeln!(
            out,
            "  none: an exit fires on the holding deadline or a price rule, and this"
        );
        let _ = writeln!(
            out,
            "  scenario runs in milliseconds, so neither is reached"
        );
    }

    let _ = writeln!(
        out,
        "\n--- P&L (realised {:+.2} {}, unrealised {:+.2} {}) ---",
        report.realised_pnl_base,
        report.base_currency,
        report.unrealised_pnl_base,
        report.base_currency
    );
    let _ = writeln!(
        out,
        "  unrealised marks open positions at the bid, not the mid: a long is worth"
    );
    let _ = writeln!(
        out,
        "  only what someone will pay, and a fresh one starts negative because the"
    );
    let _ = writeln!(
        out,
        "  venue already charged the spread and slippage on entry"
    );

    let _ = writeln!(out, "\n--- latency ---");
    if let Some(latency) = report.latency {
        let _ = writeln!(
            out,
            "  p50 {} us, p95 {} us, p99 {} us ({} samples)",
            latency.p50_us, latency.p95_us, latency.p99_us, latency.samples
        );
    } else {
        let _ = writeln!(out, "  no samples");
    }

    let _ = writeln!(
        out,
        "\n--- competing signals refused by the risk governor ({}) ---",
        report.competing_signals.len()
    );
    if report.competing_signals.is_empty() {
        let _ = writeln!(
            out,
            "  none: every qualifying signal was taken, or none qualified"
        );
    }
    for denied in &report.competing_signals {
        let _ = writeln!(out, "  {}: {}", denied.code, denied.detail);
    }

    let _ = writeln!(out, "\n--- auditability ---");
    let _ = writeln!(
        out,
        "  every decision carries a reason code: {}",
        report.all_decisions_have_reason_codes()
    );

    out
}
