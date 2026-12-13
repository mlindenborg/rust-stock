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
use crate::persistence::{AuditRecord, AuditWriter, InMemoryAuditWriter};
use crate::positions::{ExitManager, PositionTracker};
use crate::risk::{CircuitBreaker, PreTradePolicy, RiskLimits};
use crate::strategy::Evaluator;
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
            self.consider_exits(&event, existing_position.as_ref());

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
    fn consider_exits(&mut self, event: &NewsEvent, position: Option<&Position>) {
        let Some(position) = position else { return };
        let now = Utc::now();
        let quote = self.quote_cache.get(&event.symbol);
        let Some(reason) = self.exits.should_exit(position, quote, &now) else {
            return;
        };
        let closed = self.positions.close(event.symbol);
        tracing::info!(symbol = %event.symbol, reason = %reason, "exit triggered");
        if closed.is_none() {
            tracing::debug!(symbol = %event.symbol, "position vanished between check and close");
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
    use crate::feeds::market_data::InMemoryQuoteProvider;

    #[tokio::test]
    async fn quote_cache_task_forwards_until_the_feed_closes() {
        let (upstream_tx, upstream_rx) = mpsc::channel::<Quote>(4);
        let (forward_tx, mut forward_rx) = mpsc::channel::<Quote>(4);

        let task = tokio::spawn(Engine::quote_cache_task(upstream_rx, forward_tx));

        upstream_tx
            .send(InMemoryQuoteProvider::mock_quote(Symbol::AAPL, 200.0))
            .await
            .unwrap();

        let forwarded = forward_rx.recv().await.expect("quote must be forwarded");
        assert_eq!(forwarded.symbol, Symbol::AAPL);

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
        assert_eq!(engine.universe().coverage().total_rows, 7);
        // The built-in fallback carries no `as_of`, so it fails closed by
        // design rather than pretending to be an audited selection.
        assert!(!engine.universe().lookup(Symbol::AAPL.as_str()).is_allowed());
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
            engine.universe().lookup(Symbol::AAPL.as_str()),
            crate::universe::UniverseStatus::Unknown
        );
    }
}
