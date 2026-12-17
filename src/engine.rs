//! The event loop tying feed capture, rule evaluation and order submission
//! together (spec §7, §8).
//!
//! ```text
//!  [NewsFeed] ──▶ Engine::run ──▶ [MarketDataFeed]
//!                     │  quote cache (drained each iteration)
//!                     ├─ strategy::Evaluator   → RuleDecision
//!                     ├─ risk::RiskLimits      → hard caps
//!                     ├─ risk::PreTradePolicy  → market quality
//!                     ├─ execution::OrderManager
//!                     ├─ positions::PositionTracker / ExitManager
//!                     ├─ risk::CircuitBreaker  → stops submission on repeat failure
//!                     └─ telemetry::LatencyTracker → p95/p99
//! ```
//!
//! ## Deviation from spec §11
//!
//! The spec's tree has no root-level `engine.rs`. It is kept here (rather than
//! split across the layer modules) because it is the single place that decides
//! the *order* those layers run in — and that order is the architecture the POC
//! is actually testing. This is documented as deviation D3 in the README.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::Utc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::cache::InstrumentCache;
use crate::clock::Mono;
use crate::config::AppConfig;
use crate::execution::{Broker, OrderManager, PaperBroker, VirtualExchange};
use crate::feeds::market_data::MarketDataFeed;
use crate::feeds::news::NewsFeed;
use crate::model::{NewsEvent, Order, OrderSide, OrderType, Position, Quote, RuleDecision, Symbol};
use crate::ops::MaintenanceWindow;
use crate::persistence::{AuditRecord, AuditWriter, InMemoryAuditWriter};
use crate::positions::{ExitManager, ExitReason, PositionTracker};
use crate::risk::{CircuitBreaker, PreTradePolicy, RiskLimits};
use crate::strategy::{Evaluator, ReasonCode};
use crate::telemetry::metric_registry::{
    DECISION_TO_ORDER_SUBMIT_MS, MetricRegistry, NEWS_EVENT_AGE_MS, NEWS_RECEIVE_TO_DECISION_MS,
    STAGE_CACHE_LOOKUP_MS, STAGE_RULES_MS,
};
use crate::telemetry::metrics::{LatencySnapshot, LatencyTracker};
use crate::telemetry::spans::StageTimer;
use crate::universe::Allowlist;

/// Engine-level errors.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("feed connection failed: {0}")]
    FeedConnect(String),

    #[error("configuration error: {0}")]
    Config(String),

    #[error("runtime error: {0}")]
    Runtime(String),
}

/// The trading engine.
pub struct Engine {
    config: AppConfig,
    evaluator: Evaluator,
    limits: RiskLimits,
    pre_trade: PreTradePolicy,
    /// Maintenance window (SS-61): stops new positions around the IB Gateway
    /// restart. `never()` until config enables one.
    maintenance: MaintenanceWindow,
    exits: ExitManager,
    breaker: CircuitBreaker,
    positions: PositionTracker,
    instruments: InstrumentCache,
    /// Allowlist gate (SS-8): the cheapest check in the event path.
    universe: Allowlist,
    /// Last quote per symbol. A single-owner map: only the event loop reads and
    /// writes it, so there is no lock on the hot path.
    quote_cache: HashMap<Symbol, Quote>,
    latency: LatencyTracker,
    /// Named metric streams (spec §9). Updated per event, exported on demand.
    metrics: MetricRegistry,
    audit: Arc<InMemoryAuditWriter>,
    /// Count of audit writes that failed. Tracked, not fatal: a broken audit
    /// trail must never take the trading loop down with it.
    audit_failures: u64,
    /// The venue this engine submits to. A trait object selected by config, so
    /// the trading code is identical between paper, the virtual exchange
    /// (SS-19) and later a real adapter (SS-19 AC1).
    broker: std::sync::Arc<dyn Broker>,
    /// Symbols whose exit could not be submitted, mapped to the attempt count.
    ///
    /// A position that cannot be sold is held open and flagged, never retried in
    /// a loop (SS-21). A value of `u32::MAX` means "gave up and alerted".
    stalled_exits: HashMap<Symbol, u32>,
}

impl Engine {
    #[must_use]
    pub fn new(config: AppConfig) -> Self {
        // Everything derived from the config is computed before `config` moves
        // into the struct, so there is exactly one owner of it.
        let instruments = InstrumentCache::new();
        let loaded = instruments.load(&config.instruments);
        let universe = match Allowlist::build(&config.instruments) {
            Ok(allowlist) => allowlist,
            Err(err) => {
                // Fail closed: an untrustworthy universe trades nothing rather
                // than guessing which row was meant (spec §10). `AppConfig`
                // validation already rejects this before an engine is built
                // from a loaded config; this guards engines built directly.
                tracing::error!(error = %err, "universe rejected: no instrument is tradable");
                Allowlist::empty()
            }
        };
        // Selected before `config` moves into the struct, so there is exactly
        // one owner of it.
        let broker = Self::select_broker(&config);

        let evaluator = Evaluator::new();
        let limits = RiskLimits::from_config(&config.risk);
        let pre_trade = PreTradePolicy::from_config(&config.pre_trade);
        // A malformed bound is already refused by `validate`, so a parse failure
        // here means the config skipped validation. Fail closed: an unusable
        // window becomes one that blocks new positions at every minute, because
        // "we do not know when it is safe to trade" must not mean "trade anyway".
        let maintenance = match MaintenanceWindow::from_config(&config.maintenance) {
            Ok(window) => window,
            Err(err) => {
                tracing::error!(error = %err, "maintenance window unusable; blocking new positions");
                MaintenanceWindow::always()
            }
        };
        let exits = ExitManager::holding_time_only(config.risk.max_holding_secs);
        let breaker = CircuitBreaker::new(
            config.circuit_breaker.failure_threshold,
            std::time::Duration::from_secs(config.circuit_breaker.cooldown_secs),
        );

        tracing::info!(
            mode = %config.trading_mode,
            instruments = loaded,
            universe = %universe.coverage(),
            max_holding_secs = config.risk.max_holding_secs,
            p95_target_ms = config.latency_targets.p95_ms,
            "engine created"
        );

        Self {
            config,
            evaluator,
            limits,
            pre_trade,
            maintenance,
            exits,
            breaker,
            positions: PositionTracker::new(),
            instruments,
            universe,
            quote_cache: HashMap::new(),
            latency: LatencyTracker::default(),
            metrics: MetricRegistry::new(),
            audit: Arc::new(InMemoryAuditWriter::new()),
            audit_failures: 0,
            broker,
            stalled_exits: HashMap::new(),
        }
    }

    /// Pick the venue the config asks for.
    ///
    /// The one place that knows which brokers exist. `enable_virtual_exchange`
    /// selects the deterministic simulator (SS-19); anything else is paper,
    /// which is also what a malformed simulator config falls back to — a broken
    /// stress-test setup must not silently become a different venue.
    fn select_broker(config: &AppConfig) -> std::sync::Arc<dyn Broker> {
        if !config.uses_virtual_exchange() {
            return std::sync::Arc::new(PaperBroker::new("paper"));
        }

        let sim_config = config.virtual_exchange.clone();
        if let Err(reason) = sim_config.validate() {
            tracing::error!(
                %reason,
                "invalid virtual-exchange config; falling back to paper"
            );
            return std::sync::Arc::new(PaperBroker::new("paper"));
        }

        tracing::info!(
            seed = sim_config.seed,
            reaction_pct = sim_config.reaction_pct,
            "virtual exchange simulator enabled: orders are simulated, not sent"
        );
        std::sync::Arc::new(VirtualExchange::new(sim_config))
    }

    /// The configuration this engine was built with.
    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// Reference data loaded from `config/instruments.toml` at startup.
    #[must_use]
    pub fn instrument_cache(&self) -> &InstrumentCache {
        &self.instruments
    }

    /// Universe allowlist gate (SS-8), including the coverage it reports.
    #[must_use]
    pub fn universe(&self) -> &Allowlist {
        &self.universe
    }

    /// Replace the venue this engine submits to.
    ///
    /// The seam a test needs to drive the exit path against a simulator whose
    /// state it can seed — and the same seam a real adapter would be wired
    /// through.
    #[must_use]
    pub fn with_broker(mut self, broker: std::sync::Arc<dyn crate::execution::Broker>) -> Self {
        self.broker = broker;
        self
    }

    /// Positions this engine holds, keyed by symbol.
    ///
    /// A position's `avg_entry_price` is the price the *venue* reported it
    /// filled at (SS-19), which is why this is what a session report shows as
    /// the fill rather than a recomputed one.
    #[must_use]
    pub fn position_tracker(&self) -> &PositionTracker {
        &self.positions
    }

    /// Every audited record so far: decisions, orders and latency samples.
    #[must_use]
    pub fn audit_records(&self) -> Vec<crate::persistence::AuditRecord> {
        self.audit.records()
    }

    /// Which venue this engine submits to.
    ///
    /// The observable half of SS-19 AC1: the trading code is identical between
    /// paper and the simulator, so the only thing that differs is this name.
    #[must_use]
    pub fn broker_name(&self) -> &str {
        self.broker.name()
    }

    /// Audit sink, so callers and tests can inspect what would have been written.
    #[must_use]
    pub fn audit(&self) -> Arc<InMemoryAuditWriter> {
        Arc::clone(&self.audit)
    }

    /// Live latency percentiles, in microseconds.
    #[must_use]
    pub fn latency_snapshot(&self) -> (Option<u64>, Option<u64>) {
        (self.latency.p50_us(), self.latency.p95_us())
    }

    /// The full spec §9 latency set for a session report: p50/p95/p99 plus the
    /// sample count, so a report can say how much evidence is behind a number.
    #[must_use]
    pub fn latency_percentiles(&self) -> (Option<u64>, Option<u64>, Option<u64>, usize) {
        (
            self.latency.p50_us(),
            self.latency.p95_us(),
            self.latency.p99_us(),
            self.latency.len(),
        )
    }

    /// Number of open positions.
    #[must_use]
    pub fn open_positions(&self) -> usize {
        self.positions.len()
    }

    /// Whether the circuit breaker is currently blocking submissions.
    #[must_use]
    pub fn breaker_open(&self) -> bool {
        self.breaker.is_open()
    }

    /// Audit writes that have failed since startup.
    ///
    /// Non-zero means the audit trail has gaps. It is deliberately not an error
    /// path: trading continues, but an operator must be able to see it.
    #[must_use]
    pub fn audit_failures(&self) -> u64 {
        self.audit_failures
    }

    /// The maintenance window in force (SS-61).
    ///
    /// Readable so an operator (or the readiness view, W3) can answer "why is
    /// no order being placed" without reading logs.
    #[must_use]
    pub const fn maintenance_window(&self) -> MaintenanceWindow {
        self.maintenance
    }

    /// Whether new positions are currently blocked by the maintenance window.
    #[must_use]
    pub fn maintenance_window_active(&self) -> bool {
        self.maintenance.blocks_new_positions(Utc::now())
    }

    /// Run the main event loop until the news channel closes.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::FeedConnect`] when either feed refuses the
    /// connection. Everything after that is logged and the loop keeps running.
    pub async fn run(
        &mut self,
        news_feed: Arc<dyn NewsFeed>,
        quote_feed: Arc<dyn MarketDataFeed>,
    ) -> Result<(), EngineError> {
        tracing::info!(
            mode = %self.config.trading_mode,
            news_feed = news_feed.name(),
            quote_feed = quote_feed.name(),
            instruments = self.instruments.len(),
            p95_target_ms = self.config.latency_targets.p95_ms,
            "starting event loop"
        );

        let mut news_rx = news_feed.connect().await.map_err(|err| {
            tracing::error!(error = %err, "failed to connect the news feed");
            EngineError::FeedConnect(err.to_string())
        })?;

        let (quote_rx, _trade_rx) = quote_feed.connect().await.map_err(|err| {
            tracing::error!(error = %err, "failed to connect the market-data feed");
            EngineError::FeedConnect(err.to_string())
        })?;

        let (cache_tx, mut cache_rx) = mpsc::channel::<Quote>(1_024);
        let cache_task: JoinHandle<()> = tokio::spawn(Self::quote_cache_task(quote_rx, cache_tx));

        while let Some(event) = news_rx.recv().await {
            // Stage timing starts here, before anything else touches the event,
            // because "local receive" is the zero point for every spec §9 metric.
            let received_at = Mono::now();
            let mut stages = StageTimer::new(received_at);

            // Fresh quotes are a prerequisite for evaluating this event, and the
            // spec budgets the cache lookup as its own stage.
            self.drain_quote_cache(&mut cache_rx);
            stages.mark(Mono::now(), STAGE_CACHE_LOOKUP_MS);

            // Audit failures must never break the trading loop: the order path is
            // worth more than the record, so the error is counted rather than
            // propagated.
            if let Err(err) = self.audit.record(AuditRecord::Event(event.clone())) {
                self.audit_failures += 1;
                tracing::error!(error = %err, "audit write failed for news event");
            }

            let existing_position = self.positions.get(event.symbol).cloned();
            self.consider_exits(&event, existing_position.as_ref())
                .await;

            // Re-read: an exit may have just closed the position.
            let existing_position = self.positions.get(event.symbol).cloned();

            // Cheapest gate first (addendum §1.3): the universe allowlist. An
            // excluded or unknown symbol is rejected before any quote lookup or
            // rule work, and recorded as a NO-BUY decision with a stable reason
            // code rather than silently dropped. It runs after `consider_exits`
            // above so a position opened before the symbol was excluded can
            // still be managed out.
            let rejected = self
                .universe
                .lookup(event.symbol.as_str())
                .rejection_reason();

            let quote = if rejected.is_some() {
                // A rejected symbol never reaches the evaluator, so its quote
                // is not needed — do not clone it or warn about its absence.
                None
            } else {
                let quote = self.quote_cache.get(&event.symbol).cloned();
                if quote.is_none() {
                    tracing::warn!(symbol = %event.symbol, "no cached quote available");
                }
                quote
            };

            let rules_started = Mono::now();
            let decision = match rejected {
                Some(reason) => RuleDecision::NoBuy {
                    reason,
                    config_version: self.config.config_version.clone(),
                },
                None => self
                    .evaluator
                    .evaluate(&event, quote.as_ref(), existing_position.as_ref()),
            };
            self.record_decision(&event, &decision);
            // Parse+resolve, cache lookup and rules are not separately measurable
            // inside `evaluate` yet; the three existing marks bound them, and
            // splitting them further is the evaluator story's job.
            stages.mark(rules_started, NEWS_EVENT_AGE_MS);
            stages.mark(Mono::now(), STAGE_RULES_MS);

            let submit_started = Mono::now();
            let was_buy = matches!(decision, RuleDecision::Buy { .. });
            match &decision {
                RuleDecision::Buy { max_shares, .. } => {
                    self.submit_buy(&event, quote.as_ref(), *max_shares).await;
                }
                RuleDecision::NoBuy { .. } => {
                    tracing::debug!(
                        symbol = %event.symbol,
                        reason = %decision.reason(),
                        "no-buy decision"
                    );
                }
            }

            let decision_ms = rules_started.micros_since(received_at) / 1_000;
            let submit_ms = Mono::now().micros_since(submit_started) / 1_000;
            self.metrics
                .observe(NEWS_RECEIVE_TO_DECISION_MS, decision_ms);
            self.metrics.observe(DECISION_TO_ORDER_SUBMIT_MS, submit_ms);
            stages.observe_all(&mut self.metrics);

            // For paper trading, a buy fills synchronously so submit→ack and ack→fill are 0 µs.
            // For no-buy, those segments never occur.
            let (submit_to_ack_us, ack_to_fill_us) = if was_buy {
                (Some(0), Some(0))
            } else {
                (None, None)
            };

            self.latency.record(LatencySnapshot {
                event_id: event.id,
                feed_to_rules_us: Some(rules_started.micros_since(received_at)),
                rules_to_submit_us: Some(Mono::now().micros_since(rules_started)),
                submit_to_ack_us,
                ack_to_fill_us,
            });
        }

        cache_task.abort();
        let (p50_us, p95_us) = self.latency_snapshot();
        tracing::info!(
            events = self.latency.len(),
            open_positions = self.positions.len(),
            ?p50_us,
            ?p95_us,
            "event loop finished"
        );
        Ok(())
    }

    // ------------------------------------------------------------------
    // Internal steps
    // ------------------------------------------------------------------

    /// Drain quotes the feed produced while we were busy with an event.
    fn drain_quote_cache(&mut self, from: &mut mpsc::Receiver<Quote>) {
        while let Ok(quote) = from.try_recv() {
            self.quote_cache.insert(quote.symbol, quote);
        }
    }

    /// Forward quotes from the feed into the engine's single-owner cache.
    ///
    /// A separate task, never sharing `self`: the hot path stays lock-free.
    async fn quote_cache_task(mut rx: mpsc::Receiver<Quote>, tx: mpsc::Sender<Quote>) {
        while let Some(quote) = rx.recv().await {
            tracing::debug!(symbol = %quote.symbol, "quote received from feed");
            if tx.send(quote).await.is_err() {
                break; // engine went away
            }
        }
    }

    /// Apply the exit policy to any position held on the event's symbol.
    /// Deterministic order id for closing a position.
    ///
    /// Derived from the position's own identity rather than a fresh UUID, so a
    /// retried or duplicated exit submission produces the *same* id. That is
    /// what makes it impossible to double-close (SS-21 AC2): the venue's
    /// idempotency log refuses the second submission, and `PositionTracker::close`
    /// returning `None` is the backstop.
    ///
    /// FNV-1a over fixed-width bytes rather than `DefaultHasher`, so the id does
    /// not drift with the standard library's hasher.
    fn exit_order_id(
        symbol: Symbol,
        entry_time: chrono::DateTime<chrono::Utc>,
        quantity: u32,
    ) -> Uuid {
        let mut bytes = [0u8; 16];
        let mut write = |offset: usize, value: &[u8]| {
            for (i, b) in value.iter().enumerate() {
                if offset + i < bytes.len() {
                    bytes[offset + i] = *b;
                }
            }
        };
        let ticker = symbol.as_str().as_bytes();
        write(0, ticker);
        let millis = entry_time.timestamp_millis().to_le_bytes();
        write(6, &millis[..6]);
        let qty = quantity.to_le_bytes();
        write(12, &qty);

        // FNV-1a over the bytes, folded into the first 8 lanes so a long ticker
        // still influences the whole id.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in &bytes {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Uuid::from_u128(u128::from(hash))
    }

    /// Evaluate the exit rules for a position and, if one fires, submit the
    /// closing order rather than just dropping the position.
    ///
    /// A position that cannot be sold — the symbol is halted — is *not* retried
    /// in a loop. The attempt is counted, and once the count reaches the cap the
    /// position is flagged as stalled with a reason code and an alert, instead of
    /// hammering the venue (SS-21).
    async fn consider_exits(&mut self, event: &NewsEvent, position: Option<&Position>) {
        let Some(position) = position else { return };
        let now = Utc::now();
        let quote = self.quote_cache.get(&event.symbol);
        let Some(reason) = self.exits.should_exit(position, quote, &now) else {
            return;
        };

        // Already gave up on this symbol? Do not re-attempt on every subsequent
        // event. A symbol still counting toward the cap *does* retry.
        if self.is_exit_stalled(event.symbol) {
            return;
        }

        // Every exit sells at the best price we can see, which is the bid. Falling
        // back to the entry price would guarantee a loss, so a missing quote
        // defers the exit rather than pricing it badly.
        let Some(exit_price) = quote.map(|q| q.bid_price) else {
            tracing::warn!(
                symbol = %event.symbol,
                reason = %reason,
                "no quote to price the exit; deferring"
            );
            return;
        };

        let order = Order {
            id: Self::exit_order_id(event.symbol, position.entry_time, position.quantity),
            symbol: event.symbol,
            side: OrderSide::Sell,
            r#type: OrderType::Limit {
                limit_price: self.limits.limit_price_for(OrderSide::Sell, exit_price),
            },
            quantity: position.quantity,
            triggered_by: format!("exit:{}", position.triggered_by),
            created_at: Utc::now(),
        };

        let mut manager = OrderManager::new(std::sync::Arc::clone(&self.broker));
        match manager.submit(order.clone()).await {
            Ok(ack) if ack.accepted => {
                let Some(fill) = ack.fill_price else {
                    // Accepted but resting: the exit order is on the book, the
                    // position stays open. Not a failure.
                    tracing::info!(
                        symbol = %event.symbol,
                        reason = %reason,
                        "exit order accepted and resting"
                    );
                    return;
                };
                let sold = if ack.filled_quantity > 0 {
                    ack.filled_quantity
                } else {
                    position.quantity
                };

                // Only close what actually sold. A partial fill leaves the
                // remainder open to try again.
                let remaining = position.quantity.saturating_sub(sold);
                if remaining > 0 {
                    self.positions.close(event.symbol);
                    self.positions.open(Position {
                        symbol: event.symbol,
                        side: OrderSide::Buy,
                        quantity: remaining,
                        avg_entry_price: position.avg_entry_price,
                        entry_time: position.entry_time,
                        triggered_by: position.triggered_by.clone(),
                    });
                    tracing::info!(
                        symbol = %event.symbol,
                        sold,
                        remaining,
                        "partial exit; remainder stays open"
                    );
                } else {
                    self.positions.close(event.symbol);
                }

                // Net of the slippage the venue charged on both legs, because
                // `avg_entry_price` and `fill` are both venue-reported prices.
                let net_pnl = (fill - position.avg_entry_price) * f64::from(sold);
                let currency = self
                    .config
                    .instruments
                    .iter()
                    .find(|row| Symbol::from_registered(&row.symbol) == Some(event.symbol))
                    .map(|row| row.currency.clone())
                    .unwrap_or_else(|| "USD".to_string());

                if let Err(err) = self.audit.record(AuditRecord::Exit {
                    event_id: event.id,
                    symbol: event.symbol,
                    quantity: sold,
                    entry_price: position.avg_entry_price,
                    exit_price: fill,
                    net_pnl,
                    currency,
                    reason_code: reason.as_str().to_string(),
                }) {
                    self.audit_failures += 1;
                    tracing::error!(error = %err, "audit write failed for exit");
                }
                if let Err(err) = self.audit.record(AuditRecord::Order(order)) {
                    self.audit_failures += 1;
                    tracing::error!(error = %err, "audit write failed for exit order");
                }

                self.breaker.record(true);
                // The position is gone, so its exit attempt counter has nothing
                // left to count: reset it, or a symbol that failed twice and then
                // traded again would be stalled by one later hiccup.
                self.stalled_exits.remove(&event.symbol);
                tracing::info!(
                    symbol = %event.symbol,
                    reason = %reason,
                    sold,
                    fill_price = fill,
                    net_pnl,
                    "position closed"
                );
            }
            Ok(ack) => {
                // The venue answered but refused: almost always a halt. Count it
                // and cap it, never retry in a loop.
                self.breaker.record(true);
                self.note_failed_exit(event.symbol, reason, &ack.message);
            }
            Err(err) => {
                // A transport failure or timeout: the exit order may or may not
                // have been accepted, so the position must stay open. The
                // deterministic order id means the retry is safe.
                self.breaker.record(false);
                self.note_failed_exit(event.symbol, reason, &err.to_string());
            }
        }
    }

    /// Whether the exit for `symbol` has been given up on.
    ///
    /// A stalled exit is a real, observable state (SS-21 AC1): the position is
    /// held open and the reason is logged, rather than the engine pretending the
    /// position does not exist. A stall is permanent for the process — a venue
    /// that refused an exit three times is not going to accept a fourth, and
    /// that is the fail-safe the story asks for.
    #[must_use]
    pub fn is_exit_stalled(&self, symbol: Symbol) -> bool {
        // `u32::MAX` is the sentinel for "gave up", so anything else is an
        // attempt still counting toward the cap.
        self.stalled_exits
            .get(&symbol)
            .is_some_and(|attempts| *attempts == u32::MAX)
    }

    /// Record that an exit could not be submitted, and stop trying after the cap.
    ///
    /// A stalled position is a real state with a reason code (SS-21 AC1), not an
    /// absence: the loop logs it, keeps the position, and does not retry until
    /// something changes.
    fn note_failed_exit(&mut self, symbol: Symbol, reason: ExitReason, message: &str) {
        /// Attempts before an exit is declared stalled. Small on purpose: a
        /// venue refusing three times in a row is not going to accept the
        /// fourth, and hammering it is exactly the storm this avoids.
        const MAX_EXIT_ATTEMPTS: u32 = 3;

        // Already given up on this symbol? Do nothing, so the sentinel can never
        // be incremented (which would overflow).
        if self.is_exit_stalled(symbol) {
            return;
        }

        let attempts: &mut u32 = self.stalled_exits.entry(symbol).or_insert(0);
        *attempts += 1;
        let attempts: u32 = *attempts;

        if attempts >= MAX_EXIT_ATTEMPTS {
            self.stalled_exits.insert(symbol, u32::MAX);
            tracing::error!(
                symbol = %symbol,
                reason = %reason,
                attempts,
                message,
                "exit stalled after repeated failure; position held open, alerting"
            );
        } else {
            tracing::warn!(
                symbol = %symbol,
                reason = %reason,
                attempts,
                message,
                "exit order refused; will retry on a later event"
            );
        }
    }

    fn record_decision(&mut self, event: &NewsEvent, decision: &RuleDecision) {
        let reason = decision.reason();
        // The stable code is everything before the first ": "; the detail is the
        // whole audit string (see strategy::reason_codes).
        let reason_code = reason.split(':').next().unwrap_or(reason).trim();
        // Audit failures must never break the trading loop (see the note in `run`).
        if let Err(err) = self.audit.record(AuditRecord::Decision {
            event_id: event.id,
            symbol: event.symbol,
            reason_code: reason_code.to_string(),
            detail: reason.to_string(),
        }) {
            self.audit_failures += 1;
            tracing::error!(error = %err, "audit write failed for decision");
        }
    }

    /// Size, risk-check and submit a buy for the event.
    async fn submit_buy(
        &mut self,
        event: &NewsEvent,
        quote: Option<&Quote>,
        requested_shares: u32,
    ) -> bool {
        if self.breaker.is_open() {
            tracing::warn!(
                symbol = %event.symbol,
                cooldown_secs = self.breaker.cooldown_remaining_secs(),
                "circuit breaker open; refusing to submit"
            );
            return false;
        }

        // Maintenance window (SS-61). Checked before anything expensive, and
        // before the breaker: an open position must not be held across a
        // gateway restart just because the breaker is closed. Exits are not
        // routed through here, so this can never strand a position.
        if self.maintenance.blocks_new_positions(Utc::now()) {
            tracing::info!(
                symbol = %event.symbol,
                window = ?self.maintenance.bounds(),
                reason = ReasonCode::MaintenanceWindow.as_str(),
                "inside the maintenance window; not opening a new position"
            );
            return false;
        }

        // Never trade blind: without a quote there is no price to risk-check.
        let Some(quote) = quote else {
            tracing::warn!(symbol = %event.symbol, "no quote available; not trading blind");
            return false;
        };

        if let Err(rejection) = self.pre_trade.check(quote, &Utc::now()) {
            tracing::warn!(symbol = %event.symbol, %rejection, "pre-trade check blocked the order");
            return false;
        }

        let reference_price = quote.mid_price();
        let quantity = self.limits.clamp_shares(requested_shares);
        let order = Order {
            id: Uuid::new_v4(),
            symbol: event.symbol,
            side: OrderSide::Buy,
            r#type: OrderType::Limit {
                limit_price: self.limits.limit_price_for(OrderSide::Buy, reference_price),
            },
            quantity,
            triggered_by: event.id.to_string(),
            created_at: Utc::now(),
        };

        if let Err(violation) = self.limits.validate_order(&order, reference_price) {
            tracing::warn!(symbol = %event.symbol, %violation, "risk limits blocked the order");
            return false;
        }

        let mut manager = OrderManager::new(std::sync::Arc::clone(&self.broker));
        match manager.submit(order.clone()).await {
            Ok(ack) if ack.accepted => {
                self.breaker.record(true);
                // Use what the venue actually reported rather than recomputing
                // it: a partial fill means fewer shares at a price only the
                // venue knows. That is what keeps this path identical between
                // paper and the simulator (SS-19 AC1).
                let Some(fill) = ack.fill_price else {
                    // Accepted but not filled: a limit still resting. Nothing to
                    // open, and not a failure.
                    tracing::info!(
                        symbol = %event.symbol,
                        "order accepted and resting (no fill yet)"
                    );
                    return false;
                };
                let filled = if ack.filled_quantity > 0 {
                    ack.filled_quantity
                } else {
                    quantity
                };
                if filled != quantity {
                    tracing::info!(
                        symbol = %event.symbol,
                        requested = quantity,
                        filled,
                        "partial fill"
                    );
                }
                tracing::info!(
                    symbol = %event.symbol,
                    quantity = filled,
                    fill_price = fill,
                    venue = self.broker.name(),
                    "order filled"
                );
                let position = self.positions.open(Position {
                    symbol: event.symbol,
                    side: OrderSide::Buy,
                    quantity: filled,
                    avg_entry_price: fill,
                    entry_time: Utc::now(),
                    triggered_by: event.id.to_string(),
                });
                if position.is_some() {
                    tracing::warn!(symbol = %event.symbol, "replaced an existing position");
                }
                if let Err(err) = self.audit.record(AuditRecord::Order(order)) {
                    self.audit_failures += 1;
                    tracing::error!(error = %err, "audit write failed for order");
                }
                true
            }
            Ok(ack) => {
                // Not accepted, but the venue answered: this is a rejection, not
                // an outage, so it does not trip the breaker.
                self.breaker.record(true);
                tracing::warn!(symbol = %event.symbol, message = %ack.message, "venue accepted the call but not the order");
                false
            }
            Err(err) => {
                self.breaker.record(false);
                tracing::error!(symbol = %event.symbol, %err, "order submission failed");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::VirtualExchangeConfig;
    use crate::feeds::market_data::InMemoryQuoteProvider;
    use crate::model::{NewsCategory, Sentiment};
    use crate::ops::MaintenanceWindow;

    /// A maintenance window with fixed bounds, for engine tests.
    fn window(start: &str, end: &str) -> MaintenanceWindow {
        MaintenanceWindow::from_config(&crate::config::MaintenanceConfig {
            enabled: true,
            start_utc: start.into(),
            end_utc: end.into(),
        })
        .expect("valid test bounds")
    }

    /// A config carrying an enabled maintenance window.
    #[cfg(test)]
    fn config_with_window(start: &str, end: &str) -> AppConfig {
        AppConfig {
            maintenance: crate::config::MaintenanceConfig {
                enabled: true,
                start_utc: start.into(),
                end_utc: end.into(),
            },
            ..AppConfig::default()
        }
    }

    /// SS-61: no new position is opened inside the maintenance window. The
    /// engine refuses without touching the broker, so there is nothing to
    /// cancel when the window closes.
    #[tokio::test]
    async fn the_maintenance_window_blocks_a_new_position() {
        // 00:00..23:59 UTC: open at every minute of the day.
        let config = config_with_window("00:00", "23:59");
        let mut engine = Engine::new(config);
        engine.maintenance = window("00:00", "23:59");

        let symbol = Symbol("NOVO-B");
        let quote = InMemoryQuoteProvider::mock_quote(symbol, 100.0);
        // A quote the pre-trade gate would accept, so the maintenance window is
        // the only thing that can refuse.
        let mut good_quote = quote.clone();
        good_quote.bid_price = 99.99;
        good_quote.ask_price = 100.01;
        good_quote.previous_close = Some(100.0);

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "NOVO-B beats earnings".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            category: NewsCategory::Earnings,
            confidence: 0.9,
        };

        let submitted = engine.submit_buy(&event, Some(&good_quote), 100).await;

        assert!(!submitted, "no order may be placed inside the window");
        assert!(
            engine.audit().is_empty()
                || !engine
                    .audit()
                    .records()
                    .iter()
                    .any(|r| matches!(r, AuditRecord::Order { .. })),
            "refusing means nothing was submitted, not that something was submitted and cancelled"
        );
    }

    /// SS-61: the window does not stop exits. Stranding an open position across
    /// a gateway restart is the failure this story exists to avoid, and it is
    /// why exits are routed separately from `submit_buy`.
    #[tokio::test]
    async fn the_maintenance_window_does_not_block_exits() {
        let config = config_with_window("00:00", "23:59");
        let mut engine = Engine::new(config);
        engine.maintenance = window("00:00", "23:59");

        let symbol = Symbol("NOVO-B");
        engine.positions.open(Position {
            symbol,
            side: OrderSide::Buy,
            quantity: 100,
            avg_entry_price: 100.0,
            entry_time: chrono::Utc::now() - chrono::Duration::seconds(400),
            triggered_by: "entry-event".into(),
        });
        engine.quote_cache.insert(
            symbol,
            Quote {
                symbol,
                bid_price: 101.0,
                ask_price: 101.05,
                bid_size: 100,
                ask_size: 100,
                previous_close: Some(100.0),
                timestamp: chrono::Utc::now(),
            },
        );

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "later news".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.5,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.consider_exits(&event, held.as_ref()).await;

        assert!(
            engine.positions.get(symbol).is_none(),
            "the 5-minute deadline must not be extended by a maintenance window"
        );
    }

    /// SS-61: outside the window the same order goes through, which is what
    /// makes the first test above a statement about the window and not about
    /// the order always failing for some other reason.
    #[tokio::test]
    async fn outside_the_window_the_order_is_placed() {
        // A window that has already closed: 23:50..23:59, in the past at the
        // wall-clock minute this test runs (CI runs at arbitrary times, so the
        // window is sized to be closed at any hour except a 9-minute slice).
        let config = config_with_window("23:50", "23:59");
        let mut engine = Engine::new(config);
        engine.maintenance = window("23:50", "23:59");

        // Only assert when the current minute is genuinely outside the window,
        // so the test is not time-bombed by CI's clock (the same class of bug
        // SS-56 fixed).
        if engine.maintenance_window_active() {
            return;
        }

        let symbol = Symbol("NOVO-B");
        let quote = InMemoryQuoteProvider::mock_quote(symbol, 100.0);
        let mut good_quote = quote.clone();
        good_quote.bid_price = 99.99;
        good_quote.ask_price = 100.01;
        good_quote.previous_close = Some(100.0);

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "NOVO-B beats earnings".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            category: NewsCategory::Earnings,
            confidence: 0.9,
        };

        let submitted = engine.submit_buy(&event, Some(&good_quote), 100).await;

        assert!(submitted, "an order outside the window must be placed");
        assert_eq!(engine.open_positions(), 1, "and it must fill");
    }

    /// SS-61: an unusable window fails closed at the engine boundary. A config
    /// that skipped validation must not silently trade through the restart.
    #[test]
    fn an_unusable_window_fails_closed_rather_than_trading_through_it() {
        let mut config = AppConfig::default();
        config.maintenance = crate::config::MaintenanceConfig {
            enabled: true,
            start_utc: "not a time".into(),
            end_utc: "00:20".into(),
        };

        let engine = Engine::new(config);

        assert_eq!(
            engine.maintenance_window(),
            MaintenanceWindow::always(),
            "an unparseable window must block, not pass"
        );
        assert!(engine.maintenance_window_active());
    }

    /// SS-61: the default config ships the window off, so an existing config
    /// file that knows nothing about `[maintenance]` behaves exactly as before.
    #[test]
    fn the_maintenance_window_is_off_by_default() {
        let engine = Engine::new(AppConfig::default());
        assert!(!engine.maintenance_window_active());
        assert!(!engine.maintenance_window().is_enabled());
    }

    #[tokio::test]
    async fn quote_cache_task_forwards_until_the_feed_closes() {
        let (upstream_tx, upstream_rx) = mpsc::channel::<Quote>(4);
        let (forward_tx, mut forward_rx) = mpsc::channel::<Quote>(4);

        let task = tokio::spawn(Engine::quote_cache_task(upstream_rx, forward_tx));

        upstream_tx
            .send(InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 200.0))
            .await
            .unwrap();

        let forwarded = forward_rx.recv().await.expect("quote must be forwarded");
        assert_eq!(forwarded.symbol, Symbol("NOVO-B"));

        // Closing the upstream channel ends the forwarding task cleanly.
        drop(upstream_tx);
        task.await.expect("forwarding task must not panic");
    }

    #[test]
    fn the_engine_wires_its_layer_configs() {
        let engine = Engine::new(AppConfig::default());
        // Default config ships the whole POC universe in the instrument cache.
        assert_eq!(engine.instruments.len(), crate::model::KNOWN_SYMBOLS.len());
        assert_eq!(engine.open_positions(), 0);
        assert!(!engine.breaker_open());
        assert_eq!(engine.latency_snapshot(), (None, None));
        assert!(engine.audit().is_empty());
    }

    /// The allowlist gate is the first thing the event path consults (SS-8).
    #[test]
    fn the_engine_gates_event_handling_on_the_universe() {
        let engine = Engine::new(AppConfig::default());

        // Every row of the built-in universe is in the allowlist and counts.
        assert_eq!(
            engine.universe().coverage().total_rows,
            crate::model::KNOWN_SYMBOLS.len()
        );
        // The built-in fallback carries no `as_of`, so it fails closed by
        // design rather than pretending to be an audited selection.
        assert!(
            !engine
                .universe()
                .lookup(Symbol("NOVO-B").as_str())
                .is_allowed()
        );
    }

    /// An untrustworthy universe trades nothing rather than guessing (SS-8,
    /// spec §10): the engine falls back to an empty allowlist.
    #[test]
    fn an_ambiguous_universe_makes_the_engine_fail_closed() {
        let mut config = AppConfig::default();
        let duplicate = config.instruments[0].clone();
        config.instruments.push(duplicate);

        let engine = Engine::new(config);

        assert!(engine.universe().is_empty());
        assert_eq!(
            engine.universe().lookup(Symbol("NOVO-B").as_str()),
            crate::universe::UniverseStatus::Unknown
        );
    }

    /// AC2: the exit order id is derived from the position, not minted fresh,
    /// so the same exit attempted twice produces the same id.
    #[test]
    fn the_exit_order_id_is_deterministic_for_a_position() {
        let entry = chrono::Utc::now();
        let first = Engine::exit_order_id(Symbol("NOVO-B"), entry, 100);
        let second = Engine::exit_order_id(Symbol("NOVO-B"), entry, 100);

        assert_eq!(first, second, "the same position must map to one id");

        // A genuinely different position is a different exit, so two distinct
        // exits are not collapsed into one id.
        assert_ne!(first, Engine::exit_order_id(Symbol("DSV"), entry, 100));
        assert_ne!(first, Engine::exit_order_id(Symbol("NOVO-B"), entry, 50));
        assert_ne!(
            first,
            Engine::exit_order_id(Symbol("NOVO-B"), entry + chrono::Duration::seconds(1), 100)
        );
    }

    /// AC1: the failure cap stops the retry storm. Three refusals warn, then the
    /// engine flags the exit as stalled instead of trying on every event.
    #[test]
    fn repeated_exit_failures_are_capped_and_flagged() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");
        let reason = ExitReason::MaxHoldingTime;

        assert!(!engine.is_exit_stalled(symbol), "nothing stalled yet");

        engine.note_failed_exit(symbol, reason, "halted");
        assert!(
            !engine.is_exit_stalled(symbol),
            "one attempt is not a stall"
        );

        engine.note_failed_exit(symbol, reason, "halted");
        assert!(
            !engine.is_exit_stalled(symbol),
            "two attempts is not a stall"
        );

        engine.note_failed_exit(symbol, reason, "halted");
        assert!(
            engine.is_exit_stalled(symbol),
            "the third refusal must flag it as stalled"
        );

        // A further attempt must not resurrect the retry, and must not overflow
        // the sentinel either.
        engine.note_failed_exit(symbol, reason, "halted");
        engine.note_failed_exit(symbol, reason, "halted");
        assert!(engine.is_exit_stalled(symbol));
    }

    /// A successful exit resets the counter, so a symbol that failed twice, then
    /// traded, is not stalled by one later hiccup.
    #[test]
    fn a_successful_exit_resets_the_attempt_counter() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");
        let reason = ExitReason::StopLoss;

        engine.note_failed_exit(symbol, reason, "halted");
        engine.note_failed_exit(symbol, reason, "halted");
        assert!(
            !engine.is_exit_stalled(symbol),
            "two attempts is not a stall"
        );

        // The exit succeeds, so the counter has nothing left to count.
        engine.stalled_exits.remove(&symbol);
        assert!(!engine.is_exit_stalled(symbol));

        // One later failure is again just one failure.
        engine.note_failed_exit(symbol, reason, "halted");
        assert!(!engine.is_exit_stalled(symbol));
    }

    /// AC1: the max-holding deadline actually fires, actually submits a closing
    /// order, and actually records the realised P&L.
    ///
    /// The position is seeded with an entry time past the deadline, so this is
    /// the "5-minute timer fires on a simulated clock" test the story asks for:
    /// no sleeping, just a clock far enough in the past.
    #[tokio::test]
    async fn an_expired_position_exits_and_records_realised_pnl() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");

        // A position opened well past the 300s holding target.
        engine.positions.open(Position {
            symbol,
            side: OrderSide::Buy,
            quantity: 100,
            avg_entry_price: 100.0,
            entry_time: chrono::Utc::now() - chrono::Duration::seconds(400),
            triggered_by: "entry-event".into(),
        });
        engine.quote_cache.insert(
            symbol,
            Quote {
                symbol,
                bid_price: 101.0,
                ask_price: 101.05,
                bid_size: 100,
                ask_size: 100,
                previous_close: Some(100.0),
                timestamp: chrono::Utc::now(),
            },
        );

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "later news".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.5,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.consider_exits(&event, held.as_ref()).await;

        assert!(
            engine.positions.get(symbol).is_none(),
            "the position must have closed"
        );

        // The exit is recorded, with the realised P&L net of slippage.
        let exits: Vec<_> = engine
            .audit_records()
            .into_iter()
            .filter(|record| matches!(record, AuditRecord::Exit { .. }))
            .collect();
        assert_eq!(exits.len(), 1, "one exit must be audited");

        let AuditRecord::Exit {
            quantity,
            entry_price,
            exit_price,
            net_pnl,
            reason_code,
            ..
        } = &exits[0]
        else {
            unreachable!("filtered above")
        };
        assert_eq!(*quantity, 100);
        assert_eq!(*entry_price, 100.0);
        assert!(*exit_price > 0.0);
        assert!(*net_pnl > 0.0, "a gain on a rising price");
        assert_eq!(reason_code, "MAX_HOLDING_TIME");
    }

    /// AC1: a price trigger fires on a quote, not only on the clock.
    #[tokio::test]
    async fn a_take_profit_trigger_exits_on_a_quote() {
        let config = AppConfig::default();
        let mut engine = Engine::new(config);
        engine.exits = ExitManager::holding_time_only(300).with_take_profit_pct(5.0);
        let symbol = Symbol("NOVO-B");

        engine.positions.open(Position {
            symbol,
            side: OrderSide::Buy,
            quantity: 100,
            avg_entry_price: 100.0,
            entry_time: chrono::Utc::now(),
            triggered_by: "entry-event".into(),
        });
        engine.quote_cache.insert(
            symbol,
            Quote {
                symbol,
                bid_price: 110.0, // +10%, past the 5% take-profit
                ask_price: 110.05,
                bid_size: 100,
                ask_size: 100,
                previous_close: Some(100.0),
                timestamp: chrono::Utc::now(),
            },
        );

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "later news".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.5,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.consider_exits(&event, held.as_ref()).await;

        assert!(
            engine.positions.get(symbol).is_none(),
            "the position closed"
        );

        let AuditRecord::Exit {
            reason_code,
            net_pnl,
            ..
        } = engine
            .audit_records()
            .into_iter()
            .find(|record| matches!(record, AuditRecord::Exit { .. }))
            .expect("an exit was recorded")
        else {
            unreachable!()
        };
        assert_eq!(reason_code, "TAKE_PROFIT");
        assert!(net_pnl > 0.0, "profit was realised");
    }

    /// AC2: a retried exit cannot double-close, because the exit order id is
    /// derived from the position rather than minted fresh.
    ///
    /// The first call closes the position. The second call has no position left,
    /// so it cannot submit anything — and even if it did, the venue's
    /// idempotency log would refuse the same order id.
    #[tokio::test]
    async fn a_retried_exit_cannot_double_close() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");

        engine.positions.open(Position {
            symbol,
            side: OrderSide::Buy,
            quantity: 100,
            avg_entry_price: 100.0,
            entry_time: chrono::Utc::now() - chrono::Duration::seconds(400),
            triggered_by: "entry-event".into(),
        });
        engine.quote_cache.insert(
            symbol,
            Quote {
                symbol,
                bid_price: 101.0,
                ask_price: 101.05,
                bid_size: 100,
                ask_size: 100,
                previous_close: Some(100.0),
                timestamp: chrono::Utc::now(),
            },
        );

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "later news".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.5,
        };

        // First exit closes the position.
        let held = engine.positions.get(symbol).cloned();
        engine.consider_exits(&event, held.as_ref()).await;
        // Second attempt: the position is gone, so nothing can be submitted.
        let held = engine.positions.get(symbol).cloned();
        engine.consider_exits(&event, held.as_ref()).await;

        let exits = engine
            .audit_records()
            .into_iter()
            .filter(|record| matches!(record, AuditRecord::Exit { .. }))
            .count();
        assert_eq!(exits, 1, "a retry must not close a second time");
    }

    /// AC1's stall branch: an exit the venue refuses leaves the position open,
    /// and the reason code says why.
    #[tokio::test]
    async fn a_refused_exit_leaves_the_position_open_and_flags_it() {
        let config = AppConfig {
            enable_virtual_exchange: true,
            virtual_exchange: VirtualExchangeConfig {
                halt_probability: 1.0,
                halt_window_ms: 60_000,
                ..VirtualExchangeConfig::default()
            },
            ..AppConfig::default()
        };

        // Seed the simulator's price before the engine owns it, so the first
        // order triggers the halt and the exit is refused.
        let sim = VirtualExchange::new(config.virtual_exchange.clone());
        sim.set_price(Symbol("NOVO-B"), 100.0);
        let mut engine = Engine::new(config).with_broker(std::sync::Arc::new(sim));
        let symbol = Symbol("NOVO-B");

        engine.positions.open(Position {
            symbol,
            side: OrderSide::Buy,
            quantity: 100,
            avg_entry_price: 100.0,
            entry_time: chrono::Utc::now() - chrono::Duration::seconds(400),
            triggered_by: "entry-event".into(),
        });
        engine.quote_cache.insert(
            symbol,
            Quote {
                symbol,
                bid_price: 101.0,
                ask_price: 101.05,
                bid_size: 100,
                ask_size: 100,
                previous_close: Some(100.0),
                timestamp: chrono::Utc::now(),
            },
        );

        let event = NewsEvent {
            id: Uuid::new_v4(),
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "later news".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Neutral,
            sentiment_score: 0.0,
            category: NewsCategory::Other,
            confidence: 0.5,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.consider_exits(&event, held.as_ref()).await;

        // The position must still be open: the venue said no.
        assert!(
            engine.positions.get(symbol).is_some(),
            "a refused exit must not close the position"
        );
    }
}
