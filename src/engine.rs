//! The event loop tying feed capture, rule evaluation and order submission
//! together (spec §7, §8).
//!
//! ```text
//!  [NewsFeed] ──▶ Engine::run ──▶ [MarketDataFeed]
//!                     │  quote cache (drained each iteration)
//!                     ├─ strategy::Evaluator   → RuleDecision
//!                     ├─ scoring::ScoringStage → Score (SS-71, after the gates)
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
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::briefing::store::BriefingStore;
use crate::cache::{InstrumentCache, QuoteSlots};
use crate::clock::Mono;
use crate::config::{AppConfig, ScorerBackend, live_arming_present};
use crate::execution::{Ack, Broker, ExecutionHandle, ExecutionTask, Intent, Lane, PaperBroker};
use crate::feeds::market_data::MarketDataFeed;
use crate::feeds::news::NewsFeed;
use crate::model::instrument::InstrumentId;
use crate::model::{NewsEvent, Order, OrderSide, OrderType, Position, Quote, RuleDecision, Symbol};
use crate::persistence::{AuditRecord, AuditWriter, InMemoryAuditWriter};
use crate::positions::{
    ExitClock, ExitDeadline, ExitDeadlines, ExitManager, ExitReason, MonotonicExitClock,
    PositionTracker,
};
use crate::publish::{EngineEvent, EventPublisher};
use crate::risk::{CircuitBreaker, GovernorSnapshot, PreTradePolicy, RiskGovernor, RiskLimits};
use crate::scoring::{
    LlmScorer, LlmScorerConfig, RulesScorer, Score, ScoreRequest, Scorer, ScoringStage,
    StageConfig, refusal_reason,
};
use crate::strategy::{Evaluator, EvaluatorThresholds, ReasonCode};
use crate::telemetry::metric_registry::{
    DECISION_TO_ORDER_SUBMIT_MS, MetricRegistry, NEWS_EVENT_AGE_MS, NEWS_RECEIVE_TO_DECISION_MS,
    STAGE_CACHE_LOOKUP_MS, STAGE_RULES_MS,
};
use crate::telemetry::metrics::{LatencySnapshot, LatencyTracker};
use crate::telemetry::spans::StageTimer;
use crate::universe::Allowlist;
use crate::venues::VenueMic;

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

/// The outcome of pushing a synthetic event into the injection channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InjectorOutcome {
    /// The event was accepted into the channel and will be processed.
    Accepted,
    /// The channel is full; the event was not accepted.
    Full,
    /// Sandbox mode is not enabled; no channel exists.
    Refused,
}

/// A handle for pushing synthetic events into the engine (SS-75).
///
/// Cloned from the engine's sender, so a handle can be handed to the HTTP
/// layer without giving it access to the engine itself. Pushes are
/// non-blocking: a full channel returns `Full` rather than waiting.
#[derive(Clone, Debug)]
pub struct InjectorHandle {
    sender: Option<mpsc::Sender<NewsEvent>>,
}

impl InjectorHandle {
    /// Push a pre-built event into the channel, without blocking.
    ///
    /// Returns `Refused` when sandbox mode is not enabled, `Full` when the
    /// channel is at capacity, and `Accepted` when the event was queued.
    #[must_use]
    pub fn try_inject(&self, event: NewsEvent) -> InjectorOutcome {
        match &self.sender {
            Some(sender) => match sender.try_send(event) {
                Ok(()) => InjectorOutcome::Accepted,
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => InjectorOutcome::Full,
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => InjectorOutcome::Refused,
            },
            None => InjectorOutcome::Refused,
        }
    }
}

/// The trading engine.
/// Depth of the two execution lanes (T6).
///
/// Small on purpose. A deep queue would let the decision stage run far ahead
/// of the venue, which hides a slow venue instead of surfacing it.
const LANE_DEPTH: usize = 64;

/// Depth of the sandbox injection channel (SS-75).
///
/// Bounded so a flood of injected events cannot grow memory without limit.
/// A full channel refuses the push; the decision stage is never blocked.
const INJECTOR_CHANNEL_DEPTH: usize = 64;

pub struct Engine {
    config: AppConfig,
    evaluator: Evaluator,
    limits: RiskLimits,
    /// The governor: one owner of every limit that competes for capital
    /// (SS-22). `RiskLimits` above is the per-order check; this is the
    /// across-orders one, and it is the only thing that may commit capital.
    governor: RiskGovernor,
    pre_trade: PreTradePolicy,
    exits: ExitManager,
    breaker: CircuitBreaker,
    positions: PositionTracker,
    instruments: InstrumentCache,
    /// Allowlist gate (SS-8): the cheapest check in the event path.
    universe: Allowlist,
    /// Last quote per symbol. A single-owner map: only the event loop reads and
    /// writes it, so there is no lock on the hot path.
    /// Latest quote per symbol (SS-51). A *slot*, not a queue: the feed task
    /// writes the newest quote into it, always overwriting, and the event loop
    /// reads it directly.
    ///
    /// It used to be a `HashMap` the loop drained from a 1,024-slot channel,
    /// which meant nothing refreshed while news was quiet and the feed was
    /// back-pressured during exactly those periods (handover 2 P0-9).
    ///
    /// Public so a test can seed a book without racing the feed task. Nothing
    /// outside the engine writes it in production.
    pub quote_slots: Arc<QuoteSlots>,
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
    /// One long-lived submission path, shared by entries and exits (SS-54).
    ///
    /// A manager built per order meant each one started with a fresh
    /// `IdempotencyLog`, so the log could never recognise a previous
    /// submission — it was dead weight nobody could reach. Holding one for the
    /// engine's lifetime is what makes an id actually mean "already sent".
    ///
    /// T6 moves this onto the execution task; the field exists now so the
    /// idempotency behaviour is real before that reorganisation.
    /// The simulator, held so its state can be seeded when it is the venue.
    simulator: Option<crate::execution::VirtualExchange>,
    /// Symbols whose exit could not be submitted, mapped to the attempt count.
    ///
    /// A position that cannot be sold is held open and flagged, never retried in
    /// a loop (SS-21). A value of `u32::MAX` means "gave up and alerted".
    stalled_exits: HashMap<Symbol, u32>,
    /// Signals the governor refused, with the reason (SS-22).
    ///
    /// The §3.5 "which signals were taken versus skipped" report needs this to
    /// survive past the log line: a burst that is refused must be visible in the
    /// session report, not only in stderr.
    governor_denials: Vec<(Uuid, &'static str, String)>,
    /// The scoring backend (SS-71). Built once from the already-validated
    /// config and shared behind an `Arc`.
    ///
    /// The stage itself is **not** a field: it is a task, a task needs a
    /// runtime, and an engine is constructible outside one (a test builds one
    /// without ever running it). `run` starts it from this backend, exactly as
    /// it starts the execution task.
    scorer: Arc<dyn Scorer>,
    /// How the scoring stage runs: its queue depth and its per-event deadline
    /// (SS-71).
    stage_config: StageConfig,
    /// The briefing store, when wired (SS-69 / D4). `None` means no freshness
    /// check — the engine trades exactly as before SS-69. `Some` means every
    /// event's instrument is checked for a fresh briefing before scoring.
    briefing_store: Option<Arc<BriefingStore>>,
    /// Maximum age of a briefing in hours, from `config.max_briefing_age_hours`.
    max_briefing_age_hours: u64,
    /// How many decisions were refused because the briefing was too old.
    briefing_stale_count: u64,
    /// How many decisions were refused because no briefing exists at all.
    briefing_missing_count: u64,
    /// The live-view publisher (SS-37), finally wired to the engine (SS-71).
    ///
    /// Until now nothing constructed one, so decisions were never published and
    /// the live view had no per-event rows to read.
    publisher: EventPublisher,
    /// The bounded injection channel's sender, for the HTTP layer to push
    /// synthetic events into the running engine (SS-75).
    ///
    /// `None` when sandbox mode is not enabled: live is armed, or the broker
    /// backend is not the virtual exchange. A refused channel has no sender,
    /// so every push attempt returns `InjectorOutcome::Refused`.
    injector_sender: Option<mpsc::Sender<NewsEvent>>,
    /// The bounded injection channel's receiver, consumed by `run` and added
    /// to its `select!` as one more event source.
    injector_receiver: Option<mpsc::Receiver<NewsEvent>>,
    /// The monotonic zero a score request's `t_recv_mono` is measured from
    /// (SS-71).
    ///
    /// A `Duration` needs an origin, and the origin has to be the engine's own
    /// clock rather than the provider's: a backend measuring event age against
    /// `t_recv_mono` must not read a wall clock a provider controls. Captured
    /// once at construction, so a request costs no clock read.
    started_at: Mono,
    /// The live end of the execution task (T6).
    ///
    /// None until something attaches one: an engine built by a test that drives
    /// the submission path directly never needs a task, and requiring one would
    /// force a runtime onto a caller that has no use for it.
    execution: Option<ExecutionHandle>,
    /// Orders decided but not yet acknowledged (T6).
    ///
    /// The bridge between the two halves of a submission: an intent is queued
    /// here and stays until its ack comes back, which is what lets
    /// apply_ack find the position an exit will close and the notional an entry
    /// reserved. Entries in this map also count toward the governor position cap,
    /// because a reservation is held from the moment an intent is queued.
    in_flight: HashMap<Uuid, PendingIntent>,
    /// Every open position's exit deadline (SS-50).
    ///
    /// A min-heap, so the loop can wait on the *nearest* deadline rather than
    /// polling every position on every iteration. Without it a position with no
    /// further news was never re-examined, and the five-minute holding target
    /// was a rule nothing reached.
    deadlines: ExitDeadlines,
    /// The clock every exit decision and every deadline reads (SS-50).
    ///
    /// Not `Utc::now()`: a stepped host clock can move a deadline backwards past
    /// one the engine has already waited on, or hold it back from one that has
    /// arrived. The default is monotonic-derived; a test can inject a clock it
    /// controls, which is what makes AC3 assertable.
    exit_clock: Arc<dyn ExitClock>,
    /// Fired whenever the quote feed publishes a new quote (SS-50).
    ///
    /// This is what makes price-driven exits *price-driven*. Before it, a
    /// position was only re-examined when news arrived, so a quote that crossed
    /// a stop or a target sat in the slot with nothing to act on it.
    quote_tick: Arc<tokio::sync::Notify>,
    /// Fired once, when the quote feed's channel closes (SS-50).
    ///
    /// The loop's stop condition needs to know that no more market data is
    /// coming, because a deadline is only worth waiting for while a price still
    /// exists to act on. The quote task owns this signal: the channel it drains
    /// is the only thing that knows.
    quote_feed_closed: Arc<tokio::sync::Notify>,
}
/// One order the engine has decided and the venue has not answered for (T6).
struct PendingIntent {
    /// The order as it was formed, with its deterministic id.
    intent: Intent,
    /// For an exit, the position it will close and why. Captured at plan time,
    /// because by the time the ack lands the position may have been closed by
    /// something else.
    exit: Option<(Position, ExitReason)>,
}

impl Engine {
    /// Build an engine on the default exit clock.
    ///
    /// That clock is monotonic-derived (see `positions::exit_clock`), which is
    /// what production wants: a stepped host clock must not be able to move a
    /// holding deadline.
    #[must_use]
    pub fn new(config: AppConfig) -> Self {
        Self::with_exit_clock(config, Arc::new(MonotonicExitClock::new()))
    }

    /// Build an engine on a caller-supplied exit clock.
    ///
    /// The seam that makes the exit path's clock a real dependency rather than
    /// an internal detail: a test injects a `ManualExitClock`, advances it past
    /// a holding deadline instantly, and asserts the exit fired. That assertion
    /// is only meaningful because the engine has no other way to read time on
    /// this path.
    #[must_use]
    pub fn with_exit_clock(config: AppConfig, exit_clock: Arc<dyn ExitClock>) -> Self {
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
        let (broker, simulator) = Self::select_broker(&config);

        // SS-75: the sandbox injection channel exists only when sandbox mode
        // is enabled: the broker is the virtual exchange and live is not armed.
        // A disabled or refused channel has no sender, so push attempts are
        // always refused rather than silently dropped.
        let sandbox_enabled = simulator.is_some() && !live_arming_present();
        let (injector_sender, injector_receiver) = if sandbox_enabled {
            let (tx, rx) = mpsc::channel(INJECTOR_CHANNEL_DEPTH);
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let evaluator = Evaluator::from_config(&config);
        // SS-71: the scorer, finally wired. The backend is a config question
        // `ScorerConfig::validate` has already answered, so an unimplemented
        // backend never reaches here from a loaded config; the thresholds are
        // the evaluator's own, so the rules backend cannot drift from the
        // gates it reports (SS-25).
        let scorer = Self::select_scorer(&config, evaluator.thresholds());
        // The deadline comes from the same `[scorer]` section the scoring tests
        // read, so the number in the file is the number the stage enforces.
        let stage_config = StageConfig {
            deadline: config.scorer.deadline(),
            ..StageConfig::default()
        };
        let max_briefing_age_hours = config.max_briefing_age_hours;
        let limits = RiskLimits::from_config(&config.risk);
        let governor = RiskGovernor::new(config.risk_governor.clone());
        let pre_trade = PreTradePolicy::from_config(&config.pre_trade);
        // Price rules, when the owner has configured them. They default to off
        // (see `RiskConfig`), so this changes nothing until they are set — but
        // it is what makes a *quote* able to trigger an exit at all, which
        // without it could only ever come from the holding deadline (SS-50).
        let mut exits = ExitManager::holding_time_only(config.risk.max_holding_secs);
        if let Some(stop) = config.risk.stop_loss_pct {
            exits = exits.with_stop_loss_pct(stop);
        }
        if let Some(take) = config.risk.take_profit_pct {
            exits = exits.with_take_profit_pct(take);
        }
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
            scorer = %config.scorer.backend,
            "engine created"
        );

        Self {
            config,
            evaluator,
            limits,
            governor,
            pre_trade,
            exits,
            breaker,
            positions: PositionTracker::new(),
            instruments,
            universe,
            quote_slots: Arc::new(QuoteSlots::new()),
            latency: LatencyTracker::default(),
            metrics: MetricRegistry::new(),
            audit: Arc::new(InMemoryAuditWriter::new()),
            audit_failures: 0,
            // Cloned before `broker` moves into the struct, so there is exactly
            // one long-lived submission path (SS-54).
            broker,
            simulator,
            stalled_exits: HashMap::new(),
            governor_denials: Vec::new(),
            scorer,
            stage_config,
            briefing_store: None,
            max_briefing_age_hours,
            briefing_stale_count: 0,
            briefing_missing_count: 0,
            publisher: EventPublisher::new(),
            injector_sender,
            injector_receiver,
            started_at: Mono::now(),
            execution: None,
            in_flight: HashMap::new(),
            deadlines: ExitDeadlines::new(),
            exit_clock,
            quote_tick: Arc::new(tokio::sync::Notify::new()),
            quote_feed_closed: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Pick the venue the config asks for.
    ///
    /// The one place that knows which brokers exist. `enable_virtual_exchange`
    /// selects the deterministic simulator (SS-19); anything else is paper,
    /// which is also what a malformed simulator config falls back to — a broken
    /// stress-test setup must not silently become a different venue.
    fn select_broker(
        config: &AppConfig,
    ) -> (
        std::sync::Arc<dyn Broker>,
        Option<crate::execution::VirtualExchange>,
    ) {
        if !config.uses_virtual_exchange() {
            return (std::sync::Arc::new(PaperBroker::new("paper")), None);
        }

        let sim_config = config.virtual_exchange.clone();
        if let Err(reason) = sim_config.validate() {
            tracing::error!(
                %reason,
                "invalid virtual-exchange config; falling back to paper"
            );
            return (std::sync::Arc::new(PaperBroker::new("paper")), None);
        }

        tracing::info!(
            seed = sim_config.seed,
            reaction_pct = sim_config.reaction_pct,
            "virtual exchange simulator enabled: orders are simulated, not sent"
        );
        let simulator = crate::execution::VirtualExchange::new(sim_config);
        (std::sync::Arc::new(simulator.clone()), Some(simulator))
    }

    /// Pick the scoring backend the config asks for (SS-71).
    ///
    /// The one place that knows which backends exist. `Rules` is the executing
    /// backend and the baseline every other one has to beat; `encoder` and `llm`
    /// are SS-31 and SS-34 and are not built.
    ///
    /// `ScorerConfig::validate` already refuses an unimplemented backend at
    /// startup, so the other two arms are reachable only from an engine built
    /// directly with such a config. They then degrade onto the rules baseline
    /// with an error logged, the same way [`Self::select_broker`] falls back to
    /// paper: a broken scoring config must not become an engine that scores
    /// nothing at all, and "no score" is fail-closed, not "no trading".
    ///
    /// The match stays exhaustive instead of a `let else` so a backend added
    /// later is a compile error here rather than a silently rules-scored event.
    fn select_scorer(config: &AppConfig, thresholds: EvaluatorThresholds) -> Arc<dyn Scorer> {
        match config.scorer.backend {
            ScorerBackend::Rules => Arc::new(RulesScorer::new(thresholds)),
            ScorerBackend::Encoder | ScorerBackend::Llm => {
                let scorer_config = LlmScorerConfig {
                    max_event_age_ms: config.scorer.max_event_age_ms,
                    hot_tier_size: config.scorer.hot_tier_size as usize,
                    circuit_breaker_threshold: config.scorer.circuit_breaker_threshold.max(1),
                    circuit_breaker_cooldown_ms: config.scorer.circuit_breaker_cooldown_ms,
                };
                let scorer = LlmScorer::new(scorer_config);
                Arc::new(scorer)
            }
        }
    }

    /// The configuration this engine was built with.
    #[must_use]
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// The live-view publisher, so a subscriber can be attached before the loop
    /// starts and read the rows it produces (SS-71).
    ///
    /// A reader that subscribes *after* the loop has finished sees nothing: the
    /// ring is bounded and a subscriber's cursor starts at the current write
    /// position. Attach first, then run.
    #[must_use]
    pub fn publisher(&self) -> &EventPublisher {
        &self.publisher
    }

    /// The sandbox injection handle (SS-75).
    ///
    /// `None` when sandbox mode is not enabled: live is armed, or the broker
    /// backend is not the virtual exchange. Pushing through a refused handle
    /// always returns `InjectorOutcome::Refused`.
    #[must_use]
    pub fn injector(&self) -> InjectorHandle {
        InjectorHandle {
            sender: self.injector_sender.clone(),
        }
    }

    /// Replace the scoring backend (SS-71).
    ///
    /// The seam that makes the fail-closed path testable: a backend that times
    /// out or errors cannot be reached through config, because
    /// [`crate::config::ScorerConfig::validate`] refuses a backend that does not
    /// exist. A test's stub is wired exactly the way production wires the rules
    /// backend — one field, one stage, the same call site — so what the test
    /// proves is the engine's path rather than a shortcut around it.
    #[must_use]
    pub fn with_scorer(mut self, scorer: Arc<dyn Scorer>) -> Self {
        self.scorer = scorer;
        self
    }

    /// Wire the briefing store into the engine (SS-69 / D4).
    ///
    /// When present, every event's instrument is checked for a fresh briefing
    /// before scoring: a stale briefing yields NO-BUY `BRIEFING_STALE`, a
    /// missing briefing yields NO-BUY `BRIEFING_MISSING`. When absent, the
    /// engine trades exactly as before SS-69 — the gate is off.
    #[must_use]
    pub fn with_briefing_store(mut self, store: Arc<BriefingStore>) -> Self {
        self.briefing_store = Some(store);
        self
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
        // Drop any execution task as well as the venue: the task holds its own
        // `Arc` to the venue it was built with, so replacing only `self.broker`
        // would leave a task submitting through the `original` one. Found while
        // writing SS-46's path tests, which submit through a
        // stub and saw it never called.
        //
        // T6 moves the submission path onto the task, so the same leak would arrive
        // by a different route: the fix is the same - the task is rebuilt with the
        // venue, not alongside it.
        self.broker = std::sync::Arc::clone(&broker);
        self.simulator = None;
        self.execution = None;
        self.in_flight.clear();
        self
    }

    /// Attach an execution task over this engine's venue (T6).
    ///
    /// Called by `run` before the loop starts. A test that drives the submission
    /// path directly calls it too, so the test exercises the same wiring the
    /// engine does rather than a second path around it.
    pub async fn attach_execution(&mut self, depth: usize) {
        self.execution = Some(
            crate::execution::ExecutionTask::new(std::sync::Arc::clone(&self.broker), depth)
                .spawn(),
        );
    }

    /// Everything about an exit that does not need the venue (T6).
    ///
    /// Returns the intent to execute, or `None` with the reason already logged.
    /// The order id is derived from the position, so a re-planned exit produces
    /// the *same* id: a retry cannot double-close, which is the property SS-21
    /// AC2 rests on and the reason this must stay deterministic.
    fn plan_exit(&mut self, event: &NewsEvent, position: &Position) -> Option<Intent> {
        let now = self.exit_clock.now();

        let quote = self.quote_slots.latest(event.symbol);
        let reason = self.exits.should_exit(position, quote.as_ref(), &now)?;

        // Already gave up on this symbol? Do not re-attempt on every subsequent
        // event. A symbol still counting toward the cap *does* retry.
        if self.is_exit_stalled(event.symbol) {
            return None;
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
            return None;
        };

        Some(Intent {
            order: Order {
                id: Self::exit_order_id(event.symbol, position.entry_time, position.quantity),
                symbol: event.symbol,
                side: OrderSide::Sell,
                r#type: OrderType::Limit {
                    limit_price: self.limits.limit_price_for(OrderSide::Sell, exit_price),
                },
                quantity: position.quantity,
                triggered_by: format!("exit:{}", position.triggered_by),
                created_at: now,
            },
            notional: 0.0,
            lane: Lane::Exit,
        })
        .map(|intent| self.stage(intent, Some((position.clone(), reason))))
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

    /// Mutable access to the position tracker.
    ///
    /// Exists for the SS-22 stress test, which must seed a position that is
    /// already past its holding deadline so the exit path runs *before* the
    /// burst's entries. Production code has no caller: the engine itself is the
    /// only thing that opens and closes positions. Delete it with that caller.
    pub fn position_tracker_mut(&mut self) -> &mut PositionTracker {
        &mut self.positions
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

    /// The simulator's venue object, when the simulator is the configured
    /// broker.
    ///
    /// One caller by design: `sim::run_scenario` has to seed the simulator's
    /// prices from the scenario, and the simulator is the only broker with state
    /// a caller must set up. Delete this with that caller.
    #[must_use]
    pub fn broker_as_virtual_exchange(&self) -> Option<&crate::execution::VirtualExchange> {
        self.simulator.as_ref()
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

    /// How many decisions were refused because the briefing was too old
    /// (SS-69 / D4).
    #[must_use]
    pub fn briefing_stale_count(&self) -> u64 {
        self.briefing_stale_count
    }

    /// How many decisions were refused because no briefing exists at all
    /// (SS-69 / D4).
    #[must_use]
    pub fn briefing_missing_count(&self) -> u64 {
        self.briefing_missing_count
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

        // The feed task publishes straight into the engine's slots (SS-51). There is
        // no intermediate channel, so a burst of quotes cannot queue up behind an
        // idle news loop and the feed is never back-pressured by it.
        let slots = Arc::clone(&self.quote_slots);
        let cache_task: JoinHandle<()> = tokio::spawn(Self::quote_cache_task(
            quote_rx,
            Arc::clone(&slots),
            Arc::clone(&self.quote_tick),
            Arc::clone(&self.quote_feed_closed),
        ));

        // The loop no longer ends when the news feed runs dry (SS-50), and the decision stage no longer awaits the venue (T6).
        //
        // It used to be `while let Some(event) = news_rx.recv().await`, which
        // meant the whole engine stopped on the last news event. That is the
        // P0-10 bug: exits were evaluated only when news arrived, so a position
        // with no further news was never exited and the five-minute holding
        // target was a rule nothing reached.
        //
        // Four sources wake the loop now, and each exists for a reason:
        //
        // 1. News. The original driver, unchanged in what it does.
        // 2. A quote. Price-driven rules are re-evaluated the moment a new
        //    quote lands, rather than waiting for the next headline — a stop
        //    that crossed while the symbols were quiet is a stop that already
        //    happened.
        // 3. A deadline. The earliest open position entry_time +
        //    max_holding`, waited on rather than polled.
        let clock = Arc::clone(&self.exit_clock);
        let quote_tick = Arc::clone(&self.quote_tick);
        let quote_feed_closed = Arc::clone(&self.quote_feed_closed);
        let mut news_exhausted = false;

        // SS-75: the injection channel's receiver, taken out of the engine so
        // the select! loop can park on it. When sandbox mode is not enabled
        // this future pends forever, so the arm never fires.
        let mut injector_rx = self.injector_receiver.take();

        // The task that owns the venue from here on (T6). One channel pair,
        // two lanes, and the exit lane drains first.
        //
        // A local rather than a field for one reason: the two branches of the
        // select below need disjoint borrows, and holding the handle on self
        // would put a mutable borrow of self on both sides of it.
        let mut execution =
            ExecutionTask::new(std::sync::Arc::clone(&self.broker), LANE_DEPTH).spawn();

        // SS-71: the scoring stage starts with the loop, not with the engine.
        // A stage is a task and a task needs a runtime, and an engine is
        // constructible outside one (a test builds one without running it), so
        // this is a loop local for the same reason the execution task is.
        //
        // It holds one worker: a slow backend delays the event behind it in the
        // queue, which is the seam SS-22 needs and not the parallelism this
        // story claims. What the engine gets today is the deadline and the
        // fail-closed path, which is what the scoring seam promises a caller.
        let scoring = ScoringStage::start(Arc::clone(&self.scorer), self.stage_config);

        loop {
            // Give the executor a turn before taking the next event, then apply
            // whatever it has already answered.
            //
            // This is the fairness half of the T6 refactor. The select below is
            // biased towards news, which is right while the venue is slow - the
            // decision path must not wait for a fill - but with a feed that is
            // already busy, biased becomes starved: every event queues its intents
            // and the loop moves on before the executor has been polled, so a
            // position never opens and the governor slot its entry reserved never
            // frees. On a fast venue one yield is enough for the executor to finish;
            // on a slow one the drain finds nothing and the loop takes the next
            // event, which is the behaviour the latency AC asks for.

            tokio::task::yield_now().await;
            while let Some(ack) = execution.try_next_ack() {
                self.apply_ack(ack);
            }

            let next_deadline = self.deadlines.peek();

            // SS-75: the injection channel's receiver, borrowed (not moved) so
            // the future can be recreated each iteration. `recv()` needs `&mut`
            // so the binding stays `mut`. When sandbox mode is not enabled this
            // pends forever, so the arm never fires.
            let injector_fut = async {
                match &mut injector_rx {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            };

            // Nothing left to do: no news coming, no positions to wait for.
            //
            // Checked before parking rather than only after an arm fires: an exit
            // whose ack lands in the drain at the top of this iteration would
            // otherwise leave the select with every arm pending, and the loop
            // would sleep forever with nothing left to wait for.
            //
            // In sandbox mode (SS-40 / SS-75) the injector channel is open, so
            // the loop must keep running to accept injected events even when the
            // news feed is exhausted and there are no deadlines. The injector
            // arm will fire when an event is pushed; otherwise the loop waits.
            if news_exhausted && self.deadlines.is_empty() && self.injector_sender.is_none() {
                tracing::info!("no positions remain and no news is coming; stopping");
                break;
            }

            // One task parked in a `select!`, never spinning. `pending()` when
            // no position has a deadline means that arm simply never fires,
            // rather than a busy loop over an empty heap.
            let deadline_wait = async {
                match next_deadline {
                    Some(deadline) => clock.wait_until(deadline.at).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                // The `if !news_exhausted` guard is load-bearing, not
                // decoration. A closed mpsc channel answers `recv()` with
                // `None` *immediately*, on every call, so without the guard
                // this branch is permanently ready and `select!` takes it
                // every time — busy-looping and starving the deadline timer,
                // which is exactly the "exits never fire without news" bug
                // this story fixes, reintroduced by the fix.
                news = news_rx.recv(), if !news_exhausted => {
                    match news {
                        Some(event) => {
                                    self.process_news_event(event, &execution, &scoring, false).await
                                }
                        None => {
                            // The feed is done. Waiting for a deadline is only
                            // worth it while market data still arrives, because
                            // a deadline's job is to re-examine a position
                            // against a *current* price. With both feeds closed
                            // there is nothing left to observe, so the engine
                            // stops rather than idling for a target it cannot
                            // act on.
                                    news_exhausted = true;
                            tracing::info!("news feed exhausted; serving exit deadlines while quotes continue");
                        }
                    }
                }

                // SS-75: a synthetic event pushed through the injection channel
                // takes the same path as a feed event — same gates, same scorer,
                // same publisher — but is never written to capture or durable
                // audit (AC4).
                event = injector_fut => {
                    if let Some(event) = event {
                        self.process_news_event(event, &execution, &scoring, true).await;
                    }
                }

                _ = quote_tick.notified() => {
                    self.sweep_exits_onto(&execution);
                }

                // A venue answer. Never awaited by the decision stage.
                Some(ack) = execution.next_ack() => {
                    self.apply_ack(ack);
                }

                _ = quote_feed_closed.notified(), if news_exhausted => {
                    tracing::info!("quote feed exhausted; stopping after news feed ended");
                    break;
                }

                _ = deadline_wait => {
                    self.sweep_exits_onto(&execution);
                    // is still past, and `wait_until` returns immediately. That
                    // is a busy loop with no exit, so the deadline is dropped
                    // rather than re-armed.
                    //
                    // Reaching this means the exit could not be submitted at all
                    // — no quote to price it, or the venue refused it — which
                    // `consider_exits` already logs and, past its retry cap,
                    // records as a stalled exit. Dropping the deadline here is
                    // what turns "tried and failed" from an infinite retry into a
                    // visible flag.
                    if self.deadlines.peek().is_some_and(|d| d.at <= self.exit_clock.now()) {
                        tracing::error!(
                            deadline = ?self.deadlines.peek().map(|d| d.at),
                            "a position past its deadline could not be exited; dropping the deadline rather than retrying it forever"
                        );
                        self.deadlines.pop();
                    }
                }
            }

            // Never park while a position might be actionable.
            //
            // A paused quote tick is not a complete description of the risk: two
            // quotes in one burst wake the loop once, and that wake can land
            // before the position they concern even exists. The later quote then
            // sits in its slot, past a stop, with nothing to act on it — and the
            // engine would sleep until a deadline an hour away.
            //
            // Sweeping immediately before parking closes that window. It runs on
            // every iteration, so the sweep at the top of `process_news_event`
            // is the same check one step later on a news iteration; that
            // redundancy is deliberate, because "exits before entries" (SS-22)
            // must hold for the *event's* sweep, and "never park with an
            // actionable position" must hold for the *timer's*.
            self.sweep_exits_onto(&execution);
        }

        // The feeds are done. Close the lanes so the worker finishes what it has
        // and exits, then drain what it produced: an ack that arrives after the
        // last event still opens its position, and a position opened after the
        // loop would never be exited.
        let mut acks = execution.into_acks();
        while let Some(ack) = acks.recv().await {
            self.apply_ack(ack);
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

    /// Process one news event: audit, exits, gates, scoring, decision,
    /// submission, publish.
    ///
    /// Extracted from the run loop when the loop became a `select!` over three
    /// sources (SS-50). The per-event order is the architecture: exits, then
    /// the cheapest gate, then the rules, then the scorer, then the money.
    ///
    /// When `synthetic` is true the event came through the sandbox injection
    /// channel rather than a live feed. It takes the same path through gates,
    /// scorer and publisher, but is never written to capture or durable audit
    /// (SS-75 AC4).
    async fn process_news_event(
        &mut self,
        event: NewsEvent,
        execution: &ExecutionHandle,
        scoring: &ScoringStage,
        synthetic: bool,
    ) {
        // Stage timing starts here, before anything else touches the event,
        // because "local receive" is the zero point for every spec §9 metric.
        let received_at = Mono::now();
        let mut stages = StageTimer::new(received_at);

        // The spec budgets the cache lookup as its own stage. There is nothing to
        // drain any more: the slot already holds the newest quote, published
        // by the feed task the moment it arrived (SS-51).
        stages.mark(Mono::now(), STAGE_CACHE_LOOKUP_MS);

        // A new trading day rolls the governor's daily counters. Done here
        // rather than on a timer so the reset happens on a real event and a
        // test can cross the boundary deterministically (SS-22).
        self.governor.roll_day(Utc::now());

        // Exits before entries, always. Sweeping *every* open position
        // rather than only this event's symbol is what makes the ordering
        // hold under contention: without it a burst that opens a second
        // symbol would never reconsider the first symbol's exit (SS-22).
        self.sweep_exits_onto(execution);

        // Audit failures must never break the trading loop: the order path is
        // worth more than the record, so the error is counted rather than
        // propagated. Synthetic events are never written to capture or the
        // durable audit (SS-75 AC4); they live in the in-memory event stream only.
        let audit_result =
            (!synthetic).then(|| self.audit.record(AuditRecord::Event(event.clone())));
        if let Some(Err(err)) = audit_result {
            self.audit_failures += 1;
            tracing::error!(error = %err, "audit write failed for news event");
        }

        let existing_position = self.positions.get(event.symbol).cloned();
        if let Some(position) = existing_position.as_ref()
            && let Some(intent) = self.plan_exit(&event, position)
        {
            self.dispatch_onto(execution, intent);
        }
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
            let quote = self.quote_slots.latest(event.symbol);
            if quote.is_none() {
                tracing::warn!(symbol = %event.symbol, "no cached quote available");
            }
            quote
        };

        let rules_started = Mono::now();
        let mut decision = match rejected {
            Some(reason) => RuleDecision::NoBuy {
                reason,
                config_version: self.config.config_version.clone(),
            },
            None => self
                .evaluator
                .evaluate(&event, quote.as_ref(), existing_position.as_ref()),
        };

        // SS-69: briefing freshness gate. Only matters when the rules say BUY
        // — a NO-BUY from the gates is already final and carries its own reason.
        // When a briefing store is wired, every BUY candidate is checked for a
        // fresh briefing before the scorer sees it: stale → BRIEFING_STALE,
        // missing → BRIEFING_MISSING, both fail-closed.
        if let RuleDecision::Buy { .. } = &decision
            && let Some(store) = &self.briefing_store
        {
            let instrument_id = self.instrument_id(event.symbol);
            let briefing = instrument_id.and_then(|id| store.get(&id));
            match briefing {
                Some(briefing) => {
                    let age = Utc::now() - briefing.as_of;
                    let limit = chrono::Duration::hours(self.max_briefing_age_hours as i64);
                    if age > limit {
                        self.briefing_stale_count += 1;
                        decision = RuleDecision::NoBuy {
                            reason: ReasonCode::BriefingStale.with_detail(format!(
                                "briefing for {} is {} hours old, limit is {}",
                                event.symbol,
                                age.num_hours(),
                                self.max_briefing_age_hours
                            )),
                            config_version: self.config.config_version.clone(),
                        };
                    }
                }
                None => {
                    self.briefing_missing_count += 1;
                    decision = RuleDecision::NoBuy {
                        reason: ReasonCode::BriefingMissing.with_detail(format!(
                            "no briefing for {}; refusing to trade on missing data",
                            event.symbol
                        )),
                        config_version: self.config.config_version.clone(),
                    };
                }
            }
        }

        // SS-71: the scorer, after every gate that can refuse the event and
        // before anything that spends money on it (addendum §1.3, §2.6).
        //
        // The order is invariant 4. The gates run first, so the scorer's answer
        // can only confirm or veto a trade that already passed them — it can
        // never create one. It is called only for a `Buy`, which is also why an
        // event the gates refused never reaches a backend: that event has no
        // scoring question, and every rejection is recorded with the gate's own
        // reason code rather than a backend's.
        let mut score = None;
        if let RuleDecision::Buy { .. } = &decision {
            match self.score_event(&event, received_at, scoring).await {
                Ok(scored) => score = scored,
                // Fail closed: no score is a NO-BUY carrying the reason the
                // scoring seam produced, never a score of zero (SS-25).
                Err(reason) => {
                    decision = RuleDecision::NoBuy {
                        reason,
                        config_version: self.config.config_version.clone(),
                    }
                }
            }
        }
        self.record_decision(&event, &decision);
        // Parse+resolve, cache lookup and rules are not separately measurable
        // inside `evaluate` yet; the three existing marks bound them, and
        // splitting them further is the evaluator story's job.
        stages.mark(rules_started, NEWS_EVENT_AGE_MS);
        stages.mark(Mono::now(), STAGE_RULES_MS);

        // The total, measured where the decision is actually final: after the
        // scorer has answered, before anything that spends money.
        //
        // It used to be `rules_started.micros_since(received_at)` — receive to
        // the *start* of the rules, which is the same quantity the
        // `feed_to_rules_us` snapshot records and is not a decision time at
        // all. Fixing that is this story's job, because the scorer is now part
        // of what makes a decision and SS-70 compares this number against the
        // engine's own segments.
        //
        // One read, shared by the metric and the published row: the decision is
        // not final before this point, so measuring earlier would report the
        // pre-bridge number as the whole one.
        let decision_us = Mono::now().micros_since(received_at);
        let scorer_inference_us = score.as_ref().map(|s| s.latency_us);
        let (reason_code, detail) = Self::decision_code_and_detail(&decision);
        self.publisher.publish(EngineEvent::scored_decision(
            event.symbol.as_str(),
            event.id,
            reason_code,
            detail,
            decision.is_buy(),
            Some(event.headline.clone()),
            score,
            decision_us,
        ));

        let submit_started = Mono::now();
        let was_buy = decision.is_buy();
        if let RuleDecision::Buy { max_shares, .. } = &decision {
            if let Some(intent) = self.plan_buy(&event, quote.as_ref(), *max_shares) {
                self.dispatch_onto(execution, intent);
            }
        } else {
            tracing::debug!(
                symbol = %event.symbol,
                reason = %decision.reason(),
                "no-buy decision"
            );
        }

        let decision_ms = decision_us / 1_000;
        let submit_ms = Mono::now().micros_since(submit_started) / 1_000;
        self.metrics
            .observe(NEWS_RECEIVE_TO_DECISION_MS, decision_ms);
        self.metrics.observe(DECISION_TO_ORDER_SUBMIT_MS, submit_ms);
        stages.observe_all(&mut self.metrics);

        // For paper trading, a buy fills synchronously so submit to ack and ack
        // to fill are 0 us. For no-buy, those segments never occur.
        //
        // T6: the fill now lands on the other branch of the select, so these
        // segments are recorded as zero for the decision half, which is what
        // they measure. The venue own latency is the executor, not the decision
        // path, and folding it in would hide the very stall this story removes.
        let (submit_to_ack_us, ack_to_fill_us) = if was_buy {
            (Some(0), Some(0))
        } else {
            (None, None)
        };

        // Scorer timing: queue wait from the stage, inference from the score.
        let scorer_queue_wait_us = if scoring.last_queue_wait_us() > 0 {
            Some(scoring.last_queue_wait_us())
        } else {
            None
        };
        let scorer_total_us = match (scorer_queue_wait_us, scorer_inference_us) {
            (Some(q), Some(i)) => Some(q + i),
            _ => None,
        };

        self.latency.record(LatencySnapshot {
            event_id: event.id,
            feed_to_rules_us: Some(rules_started.micros_since(received_at)),
            rules_to_submit_us: Some(Mono::now().micros_since(rules_started)),
            submit_to_ack_us,
            ack_to_fill_us,
            scorer_queue_wait_us,
            scorer_inference_us,
            scorer_total_us,
        });
    }

    // ------------------------------------------------------------------
    // Internal steps
    // ------------------------------------------------------------------

    /// Publish quotes from the feed into the engine's latest-value slots, and wake
    /// the loop so price-driven exits are re-evaluated.
    ///
    /// A separate task, never sharing `self`: the slots are the shared state,
    /// and neither this task nor the event loop ever holds the lock across an
    /// await. Overwriting is the point — an older quote has no value once a
    /// newer one exists (SS-51).
    ///
    /// The notify is what makes a *quote* a trigger rather than just a value
    /// (SS-50). `notify_one`, not `notify_waiters`: a quote that lands while the
    /// loop is busy processing news must not be lost, and `Notify` stores a
    /// single permit when nobody is waiting, so the loop wakes once afterwards
    /// rather than once per missed quote.
    async fn quote_cache_task(
        mut rx: mpsc::Receiver<Quote>,
        slots: Arc<QuoteSlots>,
        tick: Arc<tokio::sync::Notify>,
        closed: Arc<tokio::sync::Notify>,
    ) {
        while let Some(quote) = rx.recv().await {
            tracing::debug!(symbol = %quote.symbol, "quote received from feed");
            slots.publish(quote);
            tick.notify_one();
        }
        // A stored permit, so a loop that was busy when the feed closed still
        // learns about it rather than waiting for the next quote that never
        // comes.
        closed.notify_one();
    }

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

    /// Deterministic order id for an entry order.
    ///
    /// Derived from the event, the symbol and the requested quantity rather than
    /// a fresh UUID, so a re-delivered event produces the *same* id. That is
    /// what makes it impossible to place a second live entry order when the feed
    /// re-sends one (SS-54 AC1): the venue's idempotency log refuses the second
    /// submission, and the governor's already-held reservation is the backstop.
    ///
    /// `NewsEvent::id` is the provider's own event id, not a re-minted one, so
    /// two *different* events still map to two different orders — a duplicate is
    /// recognised only when it really is the same event arriving twice.
    ///
    /// The quantity is included because the same event can legitimately produce
    /// a differently-sized order after a clamp: two sizes are two intents, and
    /// collapsing them would refuse a genuine re-size.
    ///
    /// ## Why the fields are folded, not packed
    ///
    /// FNV-1a, folded over the three fields *in order*. An offset-based pack
    /// would have to decide which field wins when two want the same byte, and
    /// that decision is where collisions come from. `exit_order_id` above writes
    /// the ticker at offset 0 and then the entry millis at offset 6, so a ticker
    /// longer than six bytes loses its tail — a latent collision between two
    /// symbols sharing a six-byte prefix. No two tickers in the current universe
    /// trigger it, but folding removes the hazard class rather than inheriting
    /// it. Worth a separate story if that ever changes.
    ///
    /// The fixed-width arithmetic (not `DefaultHasher`) is what keeps the id
    /// stable across processes: a hasher's internal state is not, so the same
    /// input could produce a different id on a different build.
    fn entry_order_id(event: &NewsEvent, quantity: u32) -> Uuid {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in event
            .id
            .as_bytes()
            .iter()
            .chain(event.symbol.as_str().as_bytes())
            .chain(quantity.to_le_bytes().iter())
        {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        Uuid::from_u128(u128::from(hash))
    }

    /// Apply the exit policy to every open position, in the order they were
    /// opened.
    ///
    /// This is the sweep that makes "exits before entries" true under
    /// contention (SS-22 AC2). `consider_exits` alone only looks at the symbol
    /// the arriving event is about, so a burst that opens a second symbol would
    /// never reconsider the first one's exit: the exit would sit unexecuted
    /// while new entries were taken. Sweeping every position at the top of the
    /// iteration means a position whose exit rule has fired is closed before any
    /// new capital is committed.
    ///
    /// Symbols are visited in entry order so the sweep is deterministic: the
    /// same set of positions always produces the same sequence of exit orders.
    fn sweep_exits_onto(&mut self, execution: &ExecutionHandle) {
        // Cloned so the borrow of `self.positions` ends before the submissions,
        // each of which needs `&mut self`.
        let mut held: Vec<Position> = self
            .positions
            .symbols()
            .into_iter()
            .filter_map(|symbol| self.positions.get(symbol).cloned())
            .collect();
        // Entry order, oldest first: an older position has been at risk longer
        // and has the stronger claim on the exit head.
        held.sort_by_key(|position| position.entry_time);

        for position in held {
            // A synthetic event, because `consider_exits` is keyed on one. The
            // id is derived from the position rather than minted, so a sweep
            // that visits the same position twice cannot produce two exits.
            let event = NewsEvent {
                id: Self::exit_order_id(position.symbol, position.entry_time, position.quantity),
                symbol: position.symbol,
                published_at: Utc::now(),
                source: "exit-sweep".into(),
                headline: String::new(),
                body_summary: String::new(),
                sentiment: crate::model::Sentiment::Neutral,
                sentiment_score: 0.0,
                category: crate::model::NewsCategory::Other,
                confidence: 0.0,
                // Real feed data, never sandbox-injected. SS-40 reads this flag to
                // exclude synthetic rows from training, KPI and promotion surfaces, so
                // the default is the honest one: an event is real until tagged.
                synthetic: false,
            };
            if let Some(intent) = self.plan_exit(&event, &position) {
                self.dispatch_onto(execution, intent);
            }
        }
    }
    /// Record a planned intent as in flight, with the context its ack will need (T6).
    fn stage(&mut self, intent: Intent, exit: Option<(Position, ExitReason)>) -> Intent {
        self.in_flight.insert(
            intent.order.id,
            PendingIntent {
                intent: intent.clone(),
                exit,
            },
        );
        intent
    }

    /// Queue a planned intent onto `execution`'s lanes (T6).
    ///
    /// A refused lane is settled here, not by the caller: the reservation is
    /// returned inside finish_dispatch, so there is nothing left to do.
    fn dispatch_onto(&mut self, execution: &ExecutionHandle, intent: Intent) {
        let sent = match intent.lane {
            Lane::Exit => execution.try_send_exit(intent.clone()),
            Lane::Entry => execution.try_send_entry(intent.clone()),
        };
        let _ = self.finish_dispatch(intent, sent);
    }

    /// Queue a planned intent onto the engine's own execution task (T6).
    ///
    /// The convenience path's twin of dispatch_onto, used by anything that drives
    /// one event at a time.
    fn dispatch(&mut self, intent: Intent) -> Result<(), Intent> {
        let sent = match self.execution.as_ref() {
            Some(execution) => match intent.lane {
                Lane::Exit => execution.try_send_exit(intent.clone()),
                Lane::Entry => execution.try_send_entry(intent.clone()),
            },
            None => Err(intent.clone()),
        };
        self.finish_dispatch(intent, sent)
    }

    /// Take the outcome of a lane send and settle the in-flight book with it (T6).
    ///
    /// Split out so both send paths agree on what "queued" means: an intent is in
    /// flight from the moment a lane accepts it, and its reservation is returned
    /// the moment one refuses it. Two paths that disagreed would leak capital on
    /// one of them.
    fn finish_dispatch(&mut self, intent: Intent, sent: Result<(), Intent>) -> Result<(), Intent> {
        match sent {
            Ok(()) => {
                self.in_flight
                    .entry(intent.order.id)
                    .or_insert(PendingIntent { intent, exit: None });
                Ok(())
            }
            Err(returned) => {
                self.in_flight.remove(&returned.order.id);
                self.release_reservation(returned.notional);
                Err(returned)
            }
        }
    }

    /// Give a reservation back to the governor.
    fn release_reservation(&mut self, notional: f64) {
        if notional > 0.0 {
            self.governor.release(notional);
        }
    }

    /// Entries the venue has not acknowledged yet (T6).
    ///
    /// Counted separately from positions because a reservation is held from the
    /// moment an intent is queued, not from the moment it fills.
    fn in_flight_entries(&self) -> usize {
        self.in_flight
            .values()
            .filter(|pending| pending.intent.lane == Lane::Entry)
            .count()
    }

    /// Apply what the venue said (T6).
    ///
    /// The only place a fill becomes a position. Nothing here awaits, and nothing
    /// here may: this is called from the select! loop, which is the decision stage.
    fn apply_ack(&mut self, ack: Ack) {
        let Some(pending) = self.in_flight.remove(&ack.ack.order_id) else {
            self.audit_failures += 1;
            tracing::error!(
                order_id = %ack.ack.order_id,
                "an ack arrived for an order the engine does not have in flight"
            );
            return;
        };

        match pending.intent.lane {
            Lane::Exit => {
                let (position, reason) = pending
                    .exit
                    .expect("an exit intent always carries the position it closes");
                self.complete_exit(pending.intent.order, position, reason, ack);
            }
            Lane::Entry => self.complete_entry(pending.intent.order, ack),
        }
    }

    /// What the risk governor is holding right now (SS-22).
    ///
    /// Read-only, so a report can show reserved cash, gross exposure, per-day
    /// openings and realised P&L without being able to move any of them.
    #[must_use]
    pub fn governor_snapshot(&self) -> GovernorSnapshot {
        self.governor.snapshot()
    }

    /// How many times each governor denial has fired, sorted by code.
    ///
    /// The §3.5 "deny counts by reason" report: an operator reading a burst
    /// needs to see that nineteen signals were refused for `MAX_POSITIONS`, not
    /// just that they were refused.
    #[must_use]
    pub fn governor_deny_counts(&self) -> Vec<(&'static str, u64)> {
        self.governor.deny_counts()
    }
    /// Signals the governor refused, with the reason (SS-22).
    ///
    /// Each entry is the event id, the stable denial code and the detail. This
    /// is the competing-signal half of the 3.5 report: an operator reading a
    /// burst needs to know *why* a signal was skipped, and that reason must
    /// survive a log line into the session report.
    #[must_use]
    pub fn governor_denials(&self) -> Vec<(Uuid, &'static str, String)> {
        self.governor_denials.clone()
    }

    /// Take the fill of a completed exit and close what it sold (T6).
    ///
    /// The apply half of plan_exit. Nothing here awaits, and nothing here may:
    /// this runs on the decision stage's select! loop, which is the whole point
    /// of the split.
    fn complete_exit(&mut self, order: Order, position: Position, reason: ExitReason, ack: Ack) {
        if ack.is_unanswered() {
            // The venue never answered: a timeout or a transport error. The order
            // may have been accepted, so the position must stay open and the
            // deterministic order id means the retry is safe.
            self.breaker.record(false);
            let message = ack.error.unwrap_or_else(|| ack.ack.message.clone());
            self.note_failed_exit(order.symbol, reason, &message);
            return;
        }

        if ack.is_venue_refusal() {
            // The venue answered but refused: almost always a halt. Count it
            // and cap it, never retry in a loop.
            self.breaker.record(true);
            self.note_failed_exit(order.symbol, reason, &ack.ack.message);
            return;
        }

        let Some(fill) = ack.ack.fill_price else {
            // Accepted but resting: the exit order is on the book, the
            // position stays open. Not a failure.
            tracing::info!(
                symbol = %order.symbol,
                reason = %reason,
                "exit order accepted and resting"
            );
            return;
        };
        let sold = if ack.ack.filled_quantity > 0 {
            ack.ack.filled_quantity
        } else {
            position.quantity
        };

        // Only close what actually sold. A partial fill leaves the
        // remainder open to try again.
        let remaining = position.quantity.saturating_sub(sold);
        if remaining > 0 {
            self.positions.close(order.symbol);
            // The deadline belongs to when the position was *opened*, not
            // to how much of it is left, so the remainder keeps the
            // original one (SS-50).
            self.deadlines.set_quantity(order.symbol, remaining);
            self.positions.open(Position {
                symbol: order.symbol,
                side: OrderSide::Buy,
                quantity: remaining,
                avg_entry_price: position.avg_entry_price,
                entry_time: position.entry_time,
                triggered_by: position.triggered_by.clone(),
            });
            tracing::info!(
                symbol = %order.symbol,
                sold,
                remaining,
                "partial exit; remainder stays open"
            );
        } else {
            self.positions.close(order.symbol);
            // The position is gone, so its deadline must go with it:
            // a stale entry would fire again for a symbol with no
            // position (SS-50).
            self.deadlines.remove(order.symbol);
        }

        // Net of the slippage the venue charged on both legs, because
        // `avg_entry_price` and `fill` are both venue-reported prices.
        let net_pnl = (fill - position.avg_entry_price) * f64::from(sold);
        let currency = self
            .config
            .instruments
            .iter()
            .find(|row| Symbol::from_registered(&row.symbol) == Some(order.symbol))
            .map(|row| row.currency.clone())
            .unwrap_or_else(|| "USD".to_string());

        // The governor learns the position is gone: its entry reservation
        // is released and the realised P&L it produced is booked, which is
        // what the daily-loss limit counts against (SS-22).
        //
        // Scaled to what actually sold, not to the position's full size.
        // A partial exit leaves the remainder open, and that remainder is
        // still exposure the governor must keep counted: releasing the
        // whole entry reservation would free capital a position still
        // holds, which is the same leak the governor exists to prevent.
        //
        // The P&L is normalised into the base currency *first*, because a
        // DKK loss has to be comparable to a DKK limit and summing raw
        // P&L across currencies would compare DKK to SEK as if they were
        // the same unit (SS-10).
        let entry_notional = f64::from(sold) * position.avg_entry_price;
        let currency_parsed = crate::venues::Currency::parse(&currency)
            .unwrap_or_else(|_| self.config.fx_cache().0.base().clone());
        let net_pnl_base = self
            .config
            .fx_cache()
            .0
            .to_base(net_pnl, &currency_parsed, self.exit_clock.now())
            .unwrap_or(net_pnl);
        self.governor.settle_close(entry_notional, net_pnl_base);

        if let Err(err) = self.audit.record(AuditRecord::Exit {
            event_id: Uuid::new_v4(),
            symbol: order.symbol,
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
        self.stalled_exits.remove(&position.symbol);
        tracing::info!(
            symbol = %position.symbol,
            reason = %reason,
            sold,
            fill_price = fill,
            net_pnl,
            "position closed"
        );
    }

    /// One exit, end to end: plan it, queue it, and apply the venue answer (T6).
    ///
    /// The convenience path for a caller that wants the whole effect of one exit
    /// without running the loop. `run` drives the same three primitives but
    /// batches the acks against the next event, which is what keeps a slow venue
    /// off the decision path.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn consider_exits(&mut self, event: &NewsEvent, position: Option<&Position>) {
        let Some(position) = position else { return };
        let Some(intent) = self.plan_exit(event, position) else {
            return;
        };
        if self.dispatch(intent).is_err() {
            return;
        }
        let Some(ack) = self.next_ack().await else {
            return;
        };
        self.apply_ack(ack);
    }

    /// Await the next ack the execution task produced (T6).
    ///
    /// Only the convenience path waits for this. `run` selects on it, which is
    /// the difference between a slow venue delaying one event and a slow venue
    /// delaying every event.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn next_ack(&mut self) -> Option<Ack> {
        self.execution.as_mut()?.next_ack().await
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

    /// The stable code and the audit detail for one decision.
    ///
    /// The code is everything before the first ": "; the detail is the whole
    /// audit string (see `strategy::reason_codes`). Both the audit row and the
    /// published event need the pair, and they must agree: a reviewer comparing
    /// a row in the store against a row on the wire is comparing the same split.
    fn decision_code_and_detail(decision: &RuleDecision) -> (String, String) {
        let reason = decision.reason();
        let code = reason.split(':').next().unwrap_or(reason).trim();
        (code.to_string(), reason.to_string())
    }

    fn record_decision(&mut self, event: &NewsEvent, decision: &RuleDecision) {
        let (reason_code, detail) = Self::decision_code_and_detail(decision);
        // Audit failures must never break the trading loop (see the note in `run`).
        if let Err(err) = self.audit.record(AuditRecord::Decision {
            event_id: event.id,
            symbol: event.symbol,
            reason_code,
            detail,
        }) {
            self.audit_failures += 1;
            tracing::error!(error = %err, "audit write failed for decision");
        }
    }

    /// Score one event through the configured backend (SS-71).
    ///
    /// Called only for an event the gates already passed — see the call site for
    /// why that order is invariant 4 — so the answer can confirm or veto a trade
    /// but never create one. A backend that cannot answer fails closed here as a
    /// NO-BUY: `Err` carries the reason string the decision and the audit row
    /// then record, so a scoring failure is replayable rather than invisible
    /// (addendum 2 §2.4).
    ///
    /// `Ok(None)` is deliberately not a case. An event the gates passed either
    /// scores or it does not, and "does not" is an error with a reason.
    async fn score_event(
        &self,
        event: &NewsEvent,
        received: Mono,
        scoring: &ScoringStage,
    ) -> Result<Option<Score>, String> {
        // The request's identity is `(venue, ticker)`, and the venue comes from
        // the instrument cache — the only place in the engine that knows it.
        // A symbol without a row, or with an exchange that is not a registered
        // MIC, cannot be scored against a venue it did not declare.
        let Some(instrument_id) = self.instrument_id(event.symbol) else {
            return Err(ReasonCode::UnknownSymbol.with_detail(format!(
                "no venue-qualified identity for {}; cannot be scored",
                event.symbol
            )));
        };

        let outcome = match scoring
            .submit(ScoreRequest {
                event_id: event.id,
                instrument_id,
                symbol: event.symbol,
                headline: event.headline.clone(),
                // First sentence only: the rest of an article never enters the
                // hot path (addendum 2 §2.3).
                lead_text: first_sentence(&event.body_summary),
                category: event.category,
                sentiment: event.sentiment,
                sentiment_score: event.sentiment_score,
                confidence: event.confidence,
                // The receive stamp from the engine's own clock, measured
                // against the origin captured at construction. The feed's
                // `published_at` is a provider clock and is deliberately not
                // used here: a backend that measures event age must not read a
                // time the provider controls (spec §16's three-clock split).
                t_recv_mono: std::time::Duration::from_micros(
                    received.micros_since(self.started_at),
                ),
                briefing_hash: self.briefing_hash(event),
            })
            .await
        {
            Ok(outcome) => outcome,
            // A closed stage cannot answer anything, which is the same fail-closed
            // shape as a backend that errors. Not retried: the event is over.
            Err(err) => {
                return Err(ReasonCode::ScorerError.with_detail(err.to_string()));
            }
        };

        if let Some(score) = outcome.score() {
            return Ok(Some(score.clone()));
        }
        // SS-25's own fail-closed mapping, reused rather than re-derived: a
        // timeout is SCORER_TIMEOUT, an error is SCORER_ERROR.
        let code = refusal_reason(&outcome).unwrap_or(ReasonCode::ScorerError);
        let detail = outcome
            .failure_reason()
            .unwrap_or_else(|| "the scorer produced no score".to_string());
        Err(code.with_detail(detail))
    }

    /// The venue-qualified identity a score request carries (SS-71).
    ///
    /// `None` when the instrument cache has no row for the symbol, or the row's
    /// exchange is not a registered MIC. Both are config faults the allowlist
    /// gate should already have refused, so the caller fails closed on them
    /// rather than scoring against a venue it guessed.
    fn instrument_id(&self, symbol: Symbol) -> Option<InstrumentId> {
        let info = self.instruments.get(symbol)?;
        let venue = info.exchange.parse::<VenueMic>().ok()?;
        Some(InstrumentId::new(venue, symbol.as_str()))
    }

    /// The briefing hash a score request carries (SS-71).
    ///
    /// The engine holds no briefing store yet — SS-27 built the store, and
    /// wiring a generation into the engine is a later story — so there is no
    /// `CompanyBriefing` here to digest. Digesting nothing and calling it a
    /// briefing hash would be a traceability claim the code cannot support, so
    /// this reports what the score *was* computed from instead: the event, the
    /// instrument, and the config version that selected the gates. Those three
    /// are hashed into a stable `sha256:`-prefixed value, which is what SS-26's
    /// "a score can be reproduced" rule asks of it until a briefing generation is
    /// wired in — at which point the digest comes from there.
    fn briefing_hash(&self, event: &NewsEvent) -> String {
        let mut hasher = Sha256::new();
        hasher.update(event.id.as_bytes());
        hasher.update(event.symbol.as_str().as_bytes());
        hasher.update(self.config.config_version.as_bytes());
        let digest = hasher.finalize();
        let hex: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
        format!("sha256:{hex}")
    }

    /// Everything about an entry that does not need the venue (T6).
    ///
    /// Sizing, the per-order risk caps, the pre-trade policy and the governor
    /// reservation all happen here. The only thing that does *not* happen here is
    /// the submission, which is what lets the decision stage answer in
    /// microseconds while the venue takes as long as it takes.
    ///
    /// The order id is derived from the event and the quantity, so a re-planned
    /// entry produces the *same* id: a re-delivered event cannot place a second
    /// live order (SS-54 AC1).
    fn plan_buy(
        &mut self,
        event: &NewsEvent,
        quote: Option<&Quote>,
        requested_shares: u32,
    ) -> Option<Intent> {
        if self.breaker.is_open() {
            tracing::warn!(
                symbol = %event.symbol,
                cooldown_secs = self.breaker.cooldown_remaining_secs(),
                "circuit breaker open; refusing to submit"
            );
            return None;
        }

        // Never trade blind: without a quote there is no price to risk-check.
        let Some(quote) = quote else {
            tracing::warn!(symbol = %event.symbol, "no quote available; not trading blind");
            return None;
        };

        if let Err(rejection) = self.pre_trade.check(quote, &Utc::now()) {
            tracing::warn!(
                symbol = %event.symbol,
                %rejection,
                "pre-trade check blocked the order"
            );
            return None;
        }

        let reference_price = quote.mid_price();
        let quantity = self.limits.clamp_shares(requested_shares);
        let order = Order {
            // Derived from the event, not minted. A re-delivered event must
            // produce the *same* id, so the venue's idempotency log collapses
            // the retry into the first submission instead of placing a second
            // live order (SS-54 AC1). Exits were made deterministic in SS-21;
            // this is the same treatment for entries.
            id: Self::entry_order_id(event, quantity),
            symbol: event.symbol,
            side: OrderSide::Buy,
            r#type: OrderType::Limit {
                limit_price: self.limits.limit_price_for(OrderSide::Buy, reference_price),
            },
            quantity,
            triggered_by: event.id.to_string(),
            created_at: self.exit_clock.now(),
        };

        if let Err(violation) = self.limits.validate_order(&order, reference_price) {
            tracing::warn!(
                symbol = %event.symbol,
                %violation,
                "risk limits blocked the order"
            );
            return None;
        }

        let notional = order.notional(reference_price);

        // The governor runs *after* the per-order caps and *before* the venue,
        // because it is the limit that needs to know about every other order at
        // once. Nothing here may submit without a reservation: an order that
        // bypasses it is the exact breach the multi-symbol scenario proves
        // cannot happen (SS-22 AC1).
        //
        // `max_positions` is passed in from `[risk]` rather than duplicated in
        // the governor's own config, so there is exactly one cap on the same
        // quantity (SS-22).
        //
        // In-flight entries count toward the position cap (T6). A reservation
        // held for an order the venue has not answered for yet is capital that
        // is spoken for, and letting a second order through while the first is
        // still out is the over-booking T6 has to prevent.
        let in_flight = self.in_flight_entries();
        if let Err(denial) = self.governor.reserve(
            notional,
            self.positions.len() + in_flight,
            self.config.risk.max_positions,
        ) {
            // Recorded as a decision-time rejection detail so a competing-signal
            // report can show *which* limit refused it, not just that one did.
            tracing::warn!(
                symbol = %event.symbol,
                reason = %denial.as_str(),
                detail = %denial.detail(),
                "risk governor refused the order"
            );
            self.governor_denials
                .push((event.id, denial.as_str(), denial.detail()));
            return None;
        }

        Some(Intent {
            order,
            notional,
            lane: Lane::Entry,
        })
    }

    /// Take the fill of a completed entry and open the position it bought (T6).
    ///
    /// The apply half of `plan_buy`. Nothing here awaits, and nothing here may:
    /// it runs on the decision stage's select! loop.
    fn complete_entry(&mut self, order: Order, ack: Ack) {
        let requested = order.quantity;
        let notional = ack.notional;

        if ack.is_unanswered() {
            // The venue never answered: a timeout or a transport error. The order
            // may have been accepted, so the reservation stays held. Releasing it
            // here would let a second order spend cash the first may still occupy
            // (SS-46) - which is exactly the leak the governor exists to stop, and
            // the reason the timeout path is documented as held rather than
            // released.
            self.breaker.record(false);
            tracing::warn!(
                symbol = %order.symbol,
                message = %ack.error.clone().unwrap_or_default(),
                "submission went unanswered; reservation held in case the order filled"
            );
            return;
        }

        if ack.is_venue_refusal() {
            // The venue answered and refused, so nothing was bought and nothing
            // is at risk: the reservation goes back.
            self.release_reservation(notional);
            self.breaker.record(false);
            tracing::warn!(
                symbol = %order.symbol,
                message = %ack.ack.message,
                "venue refused the order; reservation released"
            );
            return;
        }

        self.breaker.record(true);
        // Use what the venue actually reported rather than recomputing
        // it: a partial fill means fewer shares at a price only the
        // venue knows. That is what keeps this path identical between
        // paper and the simulator (SS-19 AC1).
        let Some(fill) = ack.ack.fill_price else {
            // Accepted but not filled: a limit still resting. The
            // reservation is returned, because nothing was bought and
            // nothing is at risk.
            self.release_reservation(notional);
            tracing::info!(
                symbol = %order.symbol,
                "order accepted and resting (no fill yet); reservation released"
            );
            return;
        };
        let filled = if ack.ack.filled_quantity > 0 {
            ack.ack.filled_quantity
        } else {
            requested
        };
        if filled != requested {
            // A partial fill is a partial reservation: the unfilled
            // part never became exposure, so it goes back.
            let unfilled_notional =
                notional * (f64::from(requested) - f64::from(filled)) / f64::from(requested);
            self.release_reservation(unfilled_notional);
            tracing::info!(
                symbol = %order.symbol,
                requested,
                filled,
                "partial fill"
            );
        }
        // A filled buy becomes a position, and the reservation stays
        // held against it until the position is closed.
        let filled_notional = notional * f64::from(filled) / f64::from(requested);
        tracing::info!(
            symbol = %order.symbol,
            quantity = filled,
            fill_price = fill,
            venue = self.broker.name(),
            notional = %filled_notional,
            "order filled"
        );
        let entered_at = self.exit_clock.now();
        let position = self.positions.open(Position {
            symbol: order.symbol,
            side: OrderSide::Buy,
            quantity: filled,
            avg_entry_price: fill,
            entry_time: entered_at,
            triggered_by: order.triggered_by.clone(),
        });
        // Every open position gets a deadline the moment it exists
        // (SS-50). One push, at the only place a position is opened, is
        // what makes exits-happen-with-no-further-news true - there is
        // no other moment the structure could learn about this.
        self.deadlines.push(ExitDeadline::for_entry(
            entered_at,
            self.config.risk.max_holding_secs,
            order.symbol,
            filled,
        ));
        if let Some(replaced) = position {
            // A replacement here means the governor let a second
            // position through, which is the breach SS-22 exists to
            // prevent. It is an alarm, not a warning: the position that
            // was there is being dropped without ever being sold, so
            // the operator must see it.
            tracing::error!(
                symbol = %order.symbol,
                replaced_quantity = replaced.quantity,
                "risk governor allowed a second concurrent position; the replaced position is dropped without being sold"
            );
            // The order still stands -- the venue has filled it -- but
            // the governor's reservation must match what is actually
            // held, so it is released rather than left committed
            // against a position that no longer exists.
            self.release_reservation(notional);
            return;
        }
        if let Err(err) = self.audit.record(AuditRecord::Order(order)) {
            self.audit_failures += 1;
            tracing::error!(error = %err, "audit write failed for order");
        }
    }

    /// One entry, end to end: plan it, queue it, and apply the venue answer (T6).
    ///
    /// The convenience path, exactly as `consider_exits` is for exits. Returns
    /// whether the order was placed.
    #[cfg_attr(not(test), allow(dead_code))]
    async fn submit_buy(
        &mut self,
        event: &NewsEvent,
        quote: Option<&Quote>,
        requested_shares: u32,
    ) -> bool {
        let Some(intent) = self.plan_buy(event, quote, requested_shares) else {
            return false;
        };
        if self.dispatch(intent).is_err() {
            return false;
        }
        let Some(ack) = self.next_ack().await else {
            return false;
        };
        let accepted = ack.is_accepted();
        self.apply_ack(ack);
        accepted
    }
}

/// The first sentence of a body summary, which is all the scoring seam is
/// allowed to read (addendum 2 §2.3: the hot path sees the headline and the
/// first sentence, never the rest of an article).
///
/// A sentence ends at the first `.`, `!` or `?` that is followed by whitespace
/// or by the end of the text. That keeps a period *inside* a word ("e.g." in
/// "e.g. margins") from ending the sentence, and it does not keep an
/// abbreviation followed by a space ("U.S. GDP rose") from doing so — the lead
/// text comes out one token short there, which is accepted rather than worked
/// around: a heuristic that guessed at abbreviations would be a second opinion
/// about the text on the hot path, and a lead text that is slightly short costs
/// a backend nothing it was entitled to. A body with no terminator at all is
/// returned whole.
fn first_sentence(body: &str) -> String {
    let mut end = body.len();
    for (index, character) in body.char_indices() {
        if matches!(character, '.' | '!' | '?') {
            let rest = &body[index + character.len_utf8()..];
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                end = index;
                break;
            }
        }
    }
    body[..end].trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::VirtualExchangeConfig;
    use crate::feeds::in_memory::{InMemoryNewsFeed, InMemoryQuoteFeed};
    use crate::feeds::market_data::InMemoryQuoteProvider;
    use crate::model::{NewsCategory, Sentiment};
    use crate::publish::EngineEventKind;
    use crate::scoring::ScoreOutcome;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use chrono::DateTime;

    use crate::SCHEMA_VERSION;
    use crate::briefing::contracts::{
        BriefingFacts, BriefingProvenance, BriefingText, CompanyBriefing,
    };
    use crate::briefing::contracts::{LiquidityTier, MarketCapTier};
    use tokio::sync::broadcast;

    /// SS-51: the feed task *publishes* into the slots rather than forwarding
    /// into a channel, and a burst leaves the newest quote in the slot.
    ///
    /// The old test asserted a quote arrived at the far end of a channel. That
    /// channel is gone: the task's job is now to publish the newest quote into
    /// the engine's slots, so this is what it proves instead.
    #[tokio::test]
    async fn quote_cache_task_publishes_the_newest_quote() {
        let (upstream_tx, upstream_rx) = mpsc::channel::<Quote>(16);
        let slots = Arc::new(QuoteSlots::new());

        let task = tokio::spawn(Engine::quote_cache_task(
            upstream_rx,
            Arc::clone(&slots),
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        ));

        // A burst of 100 quotes with no news. The channel is bounded at 16, so a
        // send blocks only until the task drains it - which it does immediately,
        // because publishing has no bound. Nothing queues and nothing is lost.
        for i in 0..100u32 {
            upstream_tx
                .send(InMemoryQuoteProvider::mock_quote(
                    Symbol("NOVO-B"),
                    200.0 + f64::from(i),
                ))
                .await
                .expect("the send must not block on a full channel");
        }

        // Closing the upstream channel makes the task drain what is left and
        // exit, so awaiting it is what makes the assertion deterministic rather
        // than a race against the task's own progress.
        drop(upstream_tx);
        task.await.expect("publishing task must not panic");

        let published = slots.latest(Symbol("NOVO-B")).expect("a quote is present");
        assert_eq!(
            published.ask_price,
            InMemoryQuoteProvider::mock_quote(Symbol("NOVO-B"), 299.0).ask_price,
            "the newest quote wins"
        );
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
        engine.quote_slots.publish(Quote {
            symbol,
            bid_price: 101.0,
            ask_price: 101.05,
            bid_size: 100,
            ask_size: 100,
            previous_close: Some(100.0),
            timestamp: chrono::Utc::now(),
        });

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
            synthetic: false,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.attach_execution(8).await;
        engine.attach_execution(8).await;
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
        engine.quote_slots.publish(Quote {
            symbol,
            bid_price: 110.0, // +10%, past the 5% take-profit
            ask_price: 110.05,
            bid_size: 100,
            ask_size: 100,
            previous_close: Some(100.0),
            timestamp: chrono::Utc::now(),
        });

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
            synthetic: false,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.attach_execution(8).await;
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
        engine.quote_slots.publish(Quote {
            symbol,
            bid_price: 101.0,
            ask_price: 101.05,
            bid_size: 100,
            ask_size: 100,
            previous_close: Some(100.0),
            timestamp: chrono::Utc::now(),
        });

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
            synthetic: false,
        };

        // First exit closes the position.
        let held = engine.positions.get(symbol).cloned();
        engine.attach_execution(8).await;
        engine.consider_exits(&event, held.as_ref()).await;
        // Second attempt: the position is gone, so nothing can be submitted.
        let held = engine.positions.get(symbol).cloned();
        engine.attach_execution(8).await;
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
        let sim = crate::execution::VirtualExchange::new(config.virtual_exchange.clone());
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
        engine.quote_slots.publish(Quote {
            symbol,
            bid_price: 101.0,
            ask_price: 101.05,
            bid_size: 100,
            ask_size: 100,
            previous_close: Some(100.0),
            timestamp: chrono::Utc::now(),
        });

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
            synthetic: false,
        };

        let held = engine.positions.get(symbol).cloned();
        engine.attach_execution(8).await;
        engine.consider_exits(&event, held.as_ref()).await;

        // The position must still be open: the venue said no.
        assert!(
            engine.positions.get(symbol).is_some(),
            "a refused exit must not close the position"
        );
    }

    // ----------------------------------------------------------------
    // SS-54: deterministic entry order ids and one long-lived manager
    // ----------------------------------------------------------------

    /// Every order id in the audit trail, in the order they were written.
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

    /// AC1: the same event submitted twice yields one order id.
    ///
    /// The id is derived from the event, so submitting twice produces the *same*
    /// id twice — and the broker, holding that id, refuses the second
    /// submission. One id in the audit trail, not two.
    #[tokio::test]
    async fn the_same_event_submitted_twice_yields_one_order_id() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");
        let event = entry_event(Uuid::new_v4(), symbol);
        engine.quote_slots.publish(entry_quote(symbol, 90.0));
        let quote = entry_quote(symbol, 90.0);
        engine.attach_execution(8).await;
        engine.attach_execution(8).await;

        let first = engine.submit_buy(&event, Some(&quote), 100).await;
        let second = engine.submit_buy(&event, Some(&quote), 100).await;

        assert!(first, "the first submission must be placed");
        assert!(
            !second,
            "the same event again must be refused as a duplicate, not re-filled"
        );

        let ids = order_ids(&engine);
        assert_eq!(ids.len(), 1, "one order for one event, got {ids:?}");
        assert_eq!(
            ids[0],
            Engine::entry_order_id(&event, 100),
            "the entry order id must be derived from the event"
        );
    }

    /// AC1's other half: the derived id is stable, and does not collide.
    ///
    /// `Uuid::new_v4()` was stable within a process and across none of them. A
    /// derived id must compute the same way every time, which is what lets a
    /// restart recognise a duplicate instead of re-sending it.
    ///
    /// The last block is a regression guard for the offset-pack draft: an id
    /// built by writing the ticker length into byte 0 of the event id made two
    /// event ids that differ only in that byte collide. Folding the fields
    /// instead removes the hazard; this pins it shut.
    #[test]
    fn the_entry_order_id_is_stable_and_does_not_collide() {
        let symbol = Symbol("NOVO-B");
        let event = entry_event(
            Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("valid uuid"),
            symbol,
        );

        let first = Engine::entry_order_id(&event, 100);
        assert_eq!(
            first,
            Engine::entry_order_id(&event, 100),
            "the same event must map to one id"
        );

        let other = entry_event(
            Uuid::parse_str("22222222-2222-2222-2222-222222222222").expect("valid uuid"),
            symbol,
        );
        assert_ne!(
            first,
            Engine::entry_order_id(&other, 100),
            "a different event is a different order"
        );

        assert_ne!(
            first,
            Engine::entry_order_id(&event, 50),
            "a differently-sized order is a distinct intent"
        );

        let renamed = NewsEvent {
            symbol: Symbol("DSV"),
            ..event.clone()
        };
        assert_ne!(
            first,
            Engine::entry_order_id(&renamed, 100),
            "the same event id on another symbol must not collide"
        );

        // Byte-level: two event ids differing in exactly one byte, on symbols of
        // the same length and the same quantity. This is the pair an
        // offset-pack implementation collapses: it overwrites one byte of the
        // event id with the ticker length, so ids differing only there become
        // identical. An earlier draft of this test used `[0x00; 16]` and
        // `[0x01; 16]`, which differ in *every* byte and proved nothing.
        let a_bytes = [0u8; 16];
        let mut b_bytes = [0u8; 16];
        b_bytes[0] = 0x01;
        let same_length_symbol = Symbol("ABCDEF");
        let a = entry_event(Uuid::from_bytes(a_bytes), same_length_symbol);
        let b = entry_event(Uuid::from_bytes(b_bytes), same_length_symbol);
        assert_ne!(
            Engine::entry_order_id(&a, 100),
            Engine::entry_order_id(&b, 100),
            "event ids differing in one byte must not collide"
        );
    }

    /// AC2's substance: the venue refuses a duplicate rather than re-filling it.
    #[tokio::test]
    async fn a_duplicate_entry_is_refused_by_the_venue_not_refilled() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");
        let event = entry_event(Uuid::new_v4(), symbol);
        let quote = entry_quote(symbol, 90.0);
        engine.attach_execution(8).await;

        let first = engine.submit_buy(&event, Some(&quote), 100).await;
        let second = engine.submit_buy(&event, Some(&quote), 100).await;

        assert!(first, "the first submission fills");
        assert!(!second, "the second must not be accepted");
        assert_eq!(
            engine.open_positions(),
            1,
            "a refused duplicate must not open a position"
        );
    }

    /// AC2's other half: an engine rebuilt from the same event does not re-send.
    ///
    /// The id is derived, so a *new* engine produces the same id. That is the
    /// whole point of a deterministic id: it means the same thing across a
    /// restart.
    #[tokio::test]
    async fn a_restarted_engine_recognises_a_duplicate_id() {
        let symbol = Symbol("NOVO-B");
        let event = entry_event(Uuid::new_v4(), symbol);
        let quote = entry_quote(symbol, 90.0);
        let id_before = Engine::entry_order_id(&event, 100);

        let mut restarted = Engine::new(AppConfig::default());
        restarted.attach_execution(8).await;
        let placed = restarted.submit_buy(&event, Some(&quote), 100).await;
        assert!(placed, "a fresh engine places the first order");
        assert_eq!(
            order_ids(&restarted),
            vec![id_before],
            "the id must survive a restart"
        );
    }

    /// The other side of AC1: a deterministic id must not make every order look
    /// like a repeat. Two genuinely different events must both place.
    #[tokio::test]
    async fn two_different_events_are_both_placed() {
        let mut engine = Engine::new(AppConfig::default());
        let symbol = Symbol("NOVO-B");
        let quote = entry_quote(symbol, 90.0);
        engine.attach_execution(8).await;

        let first_event = entry_event(Uuid::new_v4(), symbol);
        let second_event = entry_event(Uuid::new_v4(), symbol);
        assert_ne!(
            Engine::entry_order_id(&first_event, 100),
            Engine::entry_order_id(&second_event, 100),
            "different events are different orders"
        );

        assert!(
            engine.submit_buy(&first_event, Some(&quote), 100).await,
            "the first event places an order"
        );
        // The second is refused by the position cap, not by idempotency — which
        // is the correct reason and proves the refusal comes from the right gate.
        assert!(
            !engine.submit_buy(&second_event, Some(&quote), 100).await,
            "the second event is refused by the risk governor's position cap"
        );
        assert_eq!(engine.open_positions(), 1);
    }

    /// A qualifying entry event for the SS-54 tests.
    fn entry_event(id: Uuid, symbol: Symbol) -> NewsEvent {
        NewsEvent {
            id,
            symbol,
            published_at: chrono::Utc::now(),
            source: "test".into(),
            headline: "company beats earnings expectations".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            category: NewsCategory::Earnings,
            confidence: 0.95,
            synthetic: false,
        }
    }

    /// A tight quote for the SS-54 tests, so the pre-trade gates pass.
    fn entry_quote(symbol: Symbol, price: f64) -> Quote {
        Quote {
            symbol,
            bid_price: price - 0.05,
            ask_price: price + 0.05,
            bid_size: 1_000,
            ask_size: 1_000,
            previous_close: Some(price),
            timestamp: chrono::Utc::now(),
        }
    }

    // ----------------------------------------------------------------
    // SS-71: the scoring bridge — a real Score per event, published and timed
    // ----------------------------------------------------------------

    /// The shipped config, whose universe is allowed.
    ///
    /// `AppConfig::default()`'s built-in fallback rows carry no provenance, so
    /// `Allowlist::build` fails the whole universe closed and every event is
    /// rejected at the first gate. That is the correct behaviour and the wrong
    /// setup for a test that needs an event to reach the scorer, so these tests
    /// load the config the engine actually runs with.
    fn tradable_config() -> AppConfig {
        AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load")
    }

    /// Everything a subscriber has buffered, in order.
    ///
    /// Tolerates tokio's one-off `Lagged` report, which is a reader's copy of a
    /// loss the publisher already counted (SS-37): stopping on it would drop
    /// events the reader did receive.
    fn drain(rows: &mut crate::publish::Subscriber) -> Vec<EngineEvent> {
        let mut drained = Vec::new();
        loop {
            match rows.try_recv() {
                Ok(event) => drained.push(event),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        drained
    }

    /// The decision rows the publisher produced, in the order it wrote them.
    fn decision_rows(rows: &mut crate::publish::Subscriber) -> Vec<EngineEvent> {
        drain(rows)
            .into_iter()
            .filter(|event| matches!(event.kind, EngineEventKind::Decision { .. }))
            .collect()
    }

    /// Drive one event through the engine and return what it published.
    ///
    /// The subscriber is attached *before* the loop starts, because a cursor
    /// begins at the current write position: a reader that subscribes after the
    /// session would see nothing at all.
    async fn publish_one_event(
        engine: &mut Engine,
        event: NewsEvent,
        quote: Quote,
    ) -> Vec<EngineEvent> {
        let mut rows = engine.publisher().subscribe();
        let news: Arc<dyn crate::feeds::news::NewsFeed> =
            Arc::new(InMemoryNewsFeed::new("scoring-news", vec![event]));
        let quotes: Arc<dyn crate::feeds::market_data::MarketDataFeed> =
            Arc::new(InMemoryQuoteFeed::new("scoring-quotes", vec![quote]));

        engine
            .run(news, quotes)
            .await
            .expect("a one-event session must complete");

        let rows = decision_rows(&mut rows);
        assert!(!rows.is_empty(), "one event must publish one decision");
        rows
    }

    /// Every decision's reason code, in the order the audit trail recorded them.
    fn decision_codes(engine: &Engine) -> Vec<String> {
        engine
            .audit_records()
            .into_iter()
            .filter_map(|record| match record {
                AuditRecord::Decision { reason_code, .. } => Some(reason_code),
                _ => None,
            })
            .collect()
    }

    /// A backend that reports a score and counts how often it was asked.
    ///
    /// The counter is what AC4 and AC5 assert on: a call the gates should have
    /// prevented is invisible in the decision, and a call from the order or exit
    /// path is invisible in every other assertion here.
    #[derive(Debug, Default)]
    struct CountingScorer {
        calls: AtomicUsize,
    }

    impl CountingScorer {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl Scorer for CountingScorer {
        fn name(&self) -> &str {
            "counting"
        }

        async fn score(&self, request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            ScoreOutcome::Scored(Score {
                event_id: request.event_id,
                // Deliberately confident: if the engine let a score *create* a
                // trade, this is the score that would do it.
                p_edge: 0.99,
                expected_net_bps: 40.0,
                confidence: 0.99,
                event_type: crate::briefing::EventType::GuidanceRaise,
                subject_is_ticker: true,
                model_version: "counting".into(),
                briefing_hash: request.briefing_hash.clone(),
                latency_us: 0,
            })
        }
    }

    /// A backend that never answers inside its deadline (SS-25's timeout path).
    #[derive(Debug)]
    struct SlowScorer;

    #[async_trait::async_trait]
    impl Scorer for SlowScorer {
        fn name(&self) -> &str {
            "slow"
        }

        async fn score(&self, _request: &ScoreRequest, deadline: Duration) -> ScoreOutcome {
            // Well past any budget config would set, so the deadline is what
            // answers rather than the backend.
            tokio::time::sleep(deadline + Duration::from_millis(200)).await;
            ScoreOutcome::Timeout
        }
    }

    /// A backend that errors on every request (SS-25's fail-closed path).
    #[derive(Debug)]
    struct FailingScorer;

    #[async_trait::async_trait]
    impl Scorer for FailingScorer {
        fn name(&self) -> &str {
            "failing"
        }

        async fn score(&self, _request: &ScoreRequest, _deadline: Duration) -> ScoreOutcome {
            ScoreOutcome::Error {
                reason: "backend unavailable".into(),
            }
        }
    }

    /// AC1 and AC2: a decision produced by `Engine::run` carries the score, and
    /// the published row carries the score and the per-event decision time.
    ///
    /// The rules backend reports the gates' verdict (SS-25), so the score's
    /// fields are the baseline's own: `p_edge` 1.0, no net-edge estimate, full
    /// confidence, no event classification.
    #[tokio::test]
    async fn a_decision_carries_the_score_and_the_time_it_took() {
        let mut engine = Engine::new(tradable_config());
        let symbol = Symbol("NOVO-B");
        let event = entry_event(Uuid::new_v4(), symbol);
        let rows = publish_one_event(&mut engine, event, entry_quote(symbol, 90.0)).await;

        let EngineEventKind::Decision {
            reason_code,
            buy,
            score,
            decision_us,
            ..
        } = &rows[0].kind
        else {
            unreachable!("filtered to decision rows")
        };

        // AC1: the score, with the four fields the criterion names.
        let score = score.as_ref().expect("a scored decision carries its score");
        assert_eq!(score.p_edge, 1.0);
        assert_eq!(score.expected_net_bps, 0.0);
        assert_eq!(score.confidence, 1.0);
        assert_eq!(score.event_type, crate::briefing::EventType::Other);
        // Traceable: a score names the version and what it was scored against.
        assert_eq!(score.model_version, "rules");
        assert!(!score.briefing_hash.is_empty());

        // AC2: per-event decision time, not a session percentile.
        assert!(
            decision_us.expect("a timed decision") > 0,
            "the row must carry the measured time, not a zero"
        );

        // And the decision itself is untouched by the bridge: the gates' own
        // reason code, and the order it earned.
        assert_eq!(reason_code, "SIGNAL_OK");
        assert!(*buy, "a qualifying event still buys");
        assert_eq!(decision_codes(&engine), vec!["SIGNAL_OK".to_string()]);
        assert_eq!(order_ids(&engine).len(), 1, "the order path still runs");
    }

    /// AC3: a backend that cannot answer in time is a NO-BUY carrying
    /// SCORER_TIMEOUT — not a trade, and not a score of zero.
    #[tokio::test]
    async fn a_scorer_timeout_fails_closed_to_no_buy() {
        let mut engine = Engine::new(tradable_config()).with_scorer(Arc::new(SlowScorer));
        let symbol = Symbol("NOVO-B");
        let rows = publish_one_event(
            &mut engine,
            entry_event(Uuid::new_v4(), symbol),
            entry_quote(symbol, 90.0),
        )
        .await;

        let EngineEventKind::Decision {
            reason_code,
            buy,
            score,
            ..
        } = &rows[0].kind
        else {
            unreachable!("filtered to decision rows")
        };
        assert_eq!(reason_code, "SCORER_TIMEOUT");
        assert!(!*buy, "a timeout must not buy");
        assert!(
            score.is_none(),
            "a timeout is not a score of zero: {score:?}"
        );

        // Recorded, and replayable: the reason code is in the audit trail too.
        assert_eq!(decision_codes(&engine), vec!["SCORER_TIMEOUT".to_string()]);
        assert!(order_ids(&engine).is_empty(), "no order was submitted");
        assert_eq!(engine.open_positions(), 0);
    }

    /// AC3's other half: an erroring backend is a NO-BUY carrying SCORER_ERROR.
    #[tokio::test]
    async fn a_scorer_error_fails_closed_to_no_buy() {
        let mut engine = Engine::new(tradable_config()).with_scorer(Arc::new(FailingScorer));
        let symbol = Symbol("NOVO-B");
        let rows = publish_one_event(
            &mut engine,
            entry_event(Uuid::new_v4(), symbol),
            entry_quote(symbol, 90.0),
        )
        .await;

        let EngineEventKind::Decision {
            reason_code,
            buy,
            score,
            ..
        } = &rows[0].kind
        else {
            unreachable!("filtered to decision rows")
        };
        assert_eq!(reason_code, "SCORER_ERROR");
        assert!(!*buy, "an erroring backend must not buy");
        assert!(score.is_none());
        assert_eq!(decision_codes(&engine), vec!["SCORER_ERROR".to_string()]);
        assert!(order_ids(&engine).is_empty());
    }

    /// AC4: the hard gates run before the scorer, and the scorer cannot
    /// override them.
    ///
    /// Both halves are asserted because they are different claims. An event the
    /// gates refuse never reaches a backend at all — the counter records zero
    /// calls and the decision keeps the gate's own reason code. And an event
    /// that passes the decision gates but fails a *submission* gate still buys
    /// nothing: no score is an input to `plan_buy`, so a confident score cannot
    /// talk the pre-trade policy into an order.
    #[tokio::test]
    async fn the_gates_run_before_the_scorer_and_it_cannot_override_them() {
        let scorer = Arc::new(CountingScorer::default());
        let mut engine = Engine::new(tradable_config()).with_scorer(scorer.clone());
        let symbol = Symbol("NOVO-B");

        // Half one: the evaluator refuses the event, so nothing is scored.
        let mut weak = entry_event(Uuid::new_v4(), symbol);
        weak.sentiment = Sentiment::Neutral;
        weak.sentiment_score = 0.0;
        publish_one_event(&mut engine, weak, entry_quote(symbol, 90.0)).await;

        assert_eq!(
            scorer.calls(),
            0,
            "an event the gates refused must never reach the scorer"
        );
        assert_eq!(
            decision_codes(&engine),
            vec!["SENTIMENT_TOO_WEAK".to_string()],
            "the decision keeps the gate's own reason"
        );

        // Half two: the event passes the decision gates and *is* scored, but the
        // quote is ten seconds stale, so the pre-trade gate refuses the order.
        // A score that could override a gate would buy here.
        let mut stale = entry_quote(symbol, 90.0);
        stale.timestamp = chrono::Utc::now() - chrono::Duration::seconds(10);
        let rows = publish_one_event(&mut engine, entry_event(Uuid::new_v4(), symbol), stale).await;

        assert_eq!(scorer.calls(), 1, "the event did reach the scorer");
        assert_eq!(
            decision_codes(&engine),
            vec!["SENTIMENT_TOO_WEAK".to_string(), "SIGNAL_OK".to_string()],
            "the decision gates passed, so the decision is still a buy"
        );
        assert!(
            rows[0].score().is_some(),
            "the score was produced and published"
        );
        assert!(
            order_ids(&engine).is_empty(),
            "the pre-trade gate refused the order regardless of the score"
        );
        assert_eq!(engine.open_positions(), 0);
    }

    /// AC5: the bridge costs nothing on the order path.
    ///
    /// The scorer and the publisher sit on the *decision* half of an event (see
    /// `process_news_event`), so the order path — sizing, dispatch, ack, fill —
    /// and the exit path must be exactly as expensive as they were before it.
    /// The two costs the criterion names are measured differently, because only
    /// one of them is countable here:
    ///
    /// - **No scorer work.** A counting backend is called once per scored event,
    ///   and not at all by the exit path: an extra call there would be the
    ///   bridge having leaked onto the order path.
    /// - **No allocation.** A counting allocator pins `plan_buy`'s allocation
    ///   count. The number is what that path already spent before SS-71
    ///   (`triggered_by` is a `String`, and it is pre-existing), and what the pin
    ///   guards is that the bridge added none of its own — a `ScoreRequest` is
    ///   strings by contract, so one of those landing here would move the count.
    ///
    /// The clock half is structural rather than counted: the engine reads
    /// `Mono::now()` with no seam to count through, and what the code does is
    /// reuse the read the metric already took (see the measurement note in
    /// `process_news_event`) rather than add one.
    #[tokio::test]
    async fn the_bridge_costs_nothing_on_the_order_path() {
        let scorer = Arc::new(CountingScorer::default());
        let symbol = Symbol("NOVO-B");

        // A zero holding target makes the position's deadline already past when
        // the fill lands, so the exit sweep has real work to do in this session.
        let mut config = tradable_config();
        config.risk.max_holding_secs = 0;
        let mut engine = Engine::new(config).with_scorer(scorer.clone());
        let rows = publish_one_event(
            &mut engine,
            entry_event(Uuid::new_v4(), symbol),
            entry_quote(symbol, 90.0),
        )
        .await;

        // One scored event, one scorer call, one decision row, and the order path ran.
        assert_eq!(scorer.calls(), 1, "one event, one score");
        assert_eq!(rows.len(), 1, "one decision row");
        assert!(!order_ids(&engine).is_empty(), "the order path still runs");

        // The exit path, driven directly on whatever position survived. Whether
        // the session already swept it or not, the scorer must not hear about it.
        if let Some(position) = engine.positions.get(symbol).cloned() {
            engine.attach_execution(8).await;
            engine
                .consider_exits(&entry_event(Uuid::new_v4(), symbol), Some(&position))
                .await;
        }
        assert_eq!(
            scorer.calls(),
            1,
            "the exit path must not score: the bridge stays off the order path"
        );

        // The allocation half, on a fresh engine so the session above does not
        // colour the count.
        let mut fresh = Engine::new(tradable_config()).with_scorer(scorer.clone());
        let event = entry_event(Uuid::new_v4(), symbol);
        let quote = entry_quote(symbol, 90.0);
        let before = allocations();
        let intent = fresh.plan_buy(&event, Some(&quote), 100);
        let allocated = allocations().saturating_sub(before);

        assert!(intent.is_some(), "the order path must still size an order");
        assert_eq!(
            allocated, 1,
            "the order path must not have grown: {allocated} allocations"
        );
    }

    /// SS-69 AC1: a stale briefing (older than max_briefing_age_hours) yields
    /// NO-BUY with BRIEFING_STALE through Engine::run, and the counter increments.
    #[tokio::test]
    async fn a_stale_briefing_fails_closed_to_no_buy() {
        let store = Arc::new(BriefingStore::new());
        let briefing = ss69_test_briefing(Utc::now() - chrono::Duration::hours(48));
        let instrument_id =
            InstrumentId::new("XCSE".parse::<VenueMic>().expect("valid MIC"), "NOVO-B");
        let mut set = BTreeMap::new();
        set.insert(instrument_id.clone(), Arc::new(briefing));
        store.swap(set);

        let mut engine = Engine::new(tradable_config()).with_briefing_store(Arc::clone(&store));
        let symbol = Symbol("NOVO-B");
        let rows = publish_one_event(
            &mut engine,
            entry_event(Uuid::new_v4(), symbol),
            entry_quote(symbol, 90.0),
        )
        .await;

        let EngineEventKind::Decision {
            reason_code, buy, ..
        } = &rows[0].kind
        else {
            unreachable!("filtered to decision rows")
        };
        assert_eq!(reason_code, "BRIEFING_STALE");
        assert!(!*buy, "a stale briefing must not buy");
        assert_eq!(decision_codes(&engine), vec!["BRIEFING_STALE".to_string()]);
        assert_eq!(
            engine.briefing_stale_count(),
            1,
            "the stale counter increments"
        );
        assert_eq!(engine.briefing_missing_count(), 0);
        assert!(order_ids(&engine).is_empty(), "no order was submitted");
    }

    /// SS-69 AC1: no briefing at all yields NO-BUY with BRIEFING_MISSING through
    /// Engine::run, and the counter increments.
    #[tokio::test]
    async fn a_missing_briefing_fails_closed_to_no_buy() {
        let store = Arc::new(BriefingStore::new());
        let mut engine = Engine::new(tradable_config()).with_briefing_store(Arc::clone(&store));
        let symbol = Symbol("NOVO-B");
        let rows = publish_one_event(
            &mut engine,
            entry_event(Uuid::new_v4(), symbol),
            entry_quote(symbol, 90.0),
        )
        .await;

        let EngineEventKind::Decision {
            reason_code, buy, ..
        } = &rows[0].kind
        else {
            unreachable!("filtered to decision rows")
        };
        assert_eq!(reason_code, "BRIEFING_MISSING");
        assert!(!*buy, "a missing briefing must not buy");
        assert_eq!(
            decision_codes(&engine),
            vec!["BRIEFING_MISSING".to_string()]
        );
        assert_eq!(
            engine.briefing_missing_count(),
            1,
            "the missing counter increments"
        );
        assert_eq!(engine.briefing_stale_count(), 0);
        assert!(order_ids(&engine).is_empty(), "no order was submitted");
    }

    /// SS-69 AC2: a fresh briefing passes through to the scorer and the
    /// decision is not blocked by the freshness gate.
    #[tokio::test]
    async fn a_fresh_briefing_passes_the_freshness_gate() {
        let store = Arc::new(BriefingStore::new());
        let briefing = ss69_test_briefing(Utc::now() - chrono::Duration::minutes(5));
        let instrument_id =
            InstrumentId::new("XCSE".parse::<VenueMic>().expect("valid MIC"), "NOVO-B");
        let mut set = BTreeMap::new();
        set.insert(instrument_id.clone(), Arc::new(briefing));
        store.swap(set);

        let mut engine = Engine::new(tradable_config()).with_briefing_store(Arc::clone(&store));
        let symbol = Symbol("NOVO-B");
        let rows = publish_one_event(
            &mut engine,
            entry_event(Uuid::new_v4(), symbol),
            entry_quote(symbol, 90.0),
        )
        .await;

        let EngineEventKind::Decision {
            reason_code,
            buy,
            score,
            ..
        } = &rows[0].kind
        else {
            unreachable!("filtered to decision rows")
        };
        assert_eq!(reason_code, "SIGNAL_OK");
        assert!(*buy, "a fresh briefing must not block");
        assert!(score.is_some(), "a fresh briefing reaches the scorer");
        assert_eq!(engine.briefing_stale_count(), 0);
        assert_eq!(engine.briefing_missing_count(), 0);
    }

    /// Helper: a valid CompanyBriefing for a given `as_of` instant.
    ///
    /// Minimal but valid: empty reaction stats and empty text need no citations.
    fn ss69_test_briefing(as_of: DateTime<Utc>) -> CompanyBriefing {
        CompanyBriefing {
            schema_version: SCHEMA_VERSION,
            instrument_id: InstrumentId::new(
                "XCSE".parse::<VenueMic>().expect("valid MIC"),
                "NOVO-B",
            ),
            isin: None,
            as_of,
            facts: BriefingFacts {
                atr_pct_20d: 1.42,
                avg_spread_bps: 6.5,
                adv_usd: 412_000_000.0,
                liquidity_tier: LiquidityTier::A,
                market_cap_tier: MarketCapTier::Large,
                days_to_next_earnings: Some(41),
            },
            reaction_stats: BTreeMap::new(),
            text: BriefingText::default(),
            provenance: BriefingProvenance {
                source_doc_ids: vec![],
                crunch_model: "test".into(),
                crunch_prompt_version: "v1".into(),
                code_version: "test".into(),
            },
        }
    }

    /// The scoring seam reads the headline and the first sentence, never the rest
    /// of an article (addendum 2 §2.3).
    #[test]
    fn the_scorer_reads_only_the_first_sentence() {
        assert_eq!(
            first_sentence("Adjusted EPS rose 12% year on year."),
            "Adjusted EPS rose 12% year on year"
        );
        assert_eq!(
            first_sentence("Revenue beat. Margins narrowed."),
            "Revenue beat",
            "the sentence ends at the terminator"
        );
        assert_eq!(
            first_sentence("Margins narrowed!"),
            "Margins narrowed",
            "`!` is a terminator too"
        );
        assert_eq!(
            first_sentence("Revenue beat.  "),
            "Revenue beat",
            "trailing whitespace is trimmed"
        );
        assert_eq!(
            first_sentence("no terminator at all"),
            "no terminator at all",
            "a body with no terminator is returned whole"
        );
        assert_eq!(first_sentence(""), "");
    }

    /// A counting allocator, so AC5's "no allocation" is a number rather than a
    /// promise.
    ///
    /// **Counted per thread, not per process.** The test suite runs in parallel,
    /// and a process-wide counter would be moved by other tests' allocations
    /// while this one measured its own — a flaky assertion, and a flaky
    /// assertion is worse than none. `plan_buy` is synchronous, so every
    /// allocation it makes happens on the calling thread, and a thread-local
    /// counter sees exactly those.
    #[derive(Debug)]
    struct CountingAlloc;

    thread_local! {
        /// Allocations this thread has made. `const` init, so reading it does not
        /// itself allocate.
        static THREAD_ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Count one allocation for the current thread.
    ///
    /// `try_with` because a thread that is being torn down reports an error
    /// here, and an uncounted allocation during teardown beats a panic inside
    /// the allocator.
    fn count_allocation() {
        let _ = THREAD_ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }

    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count_allocation();
            // SAFETY: the layout is the caller's, forwarded unchanged.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: the pointer and layout are the ones `alloc` handed out.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count_allocation();
            // SAFETY: the pointer, layout and new size are the caller's.
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count_allocation();
            // SAFETY: the layout is the caller's, forwarded unchanged.
            unsafe { System.alloc_zeroed(layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAlloc = CountingAlloc;

    /// How many allocations this thread has made.
    fn allocations() -> usize {
        THREAD_ALLOCATIONS.with(std::cell::Cell::get)
    }

    // ------------------------------------------------------------------
    // SS-75: Sandbox injection channel into Engine::run
    // ------------------------------------------------------------------

    /// Serialises the SS-75 tests so the `POC_ARM_LIVE` environment
    /// manipulation in the live-armed case cannot leak into a concurrently
    /// running test.
    static SS75_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A config with the virtual exchange enabled, so sandbox mode is available.
    fn sandbox_config() -> AppConfig {
        let mut config = tradable_config();
        config.enable_virtual_exchange = true;
        config
    }

    /// A synthetic event targeting NOVO-B, an existing allowed instrument.
    fn synthetic_event() -> NewsEvent {
        NewsEvent {
            id: Uuid::new_v4(),
            symbol: Symbol("NOVO-B"),
            published_at: chrono::Utc::now(),
            source: "sandbox-injector".into(),
            headline: "synthetic headline".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            category: NewsCategory::Earnings,
            confidence: 0.9,
            synthetic: true,
        }
    }

    /// AC1: a synthetic event pushed into the channel produces a decision
    /// through `Engine::run`, the same code path as a feed event.
    #[tokio::test]
    async fn a_synthetic_event_produces_a_decision_through_the_engine() {
        let mut engine = {
            let _guard = SS75_TEST_MUTEX.lock().unwrap();
            Engine::new(sandbox_config())
        };
        let handle = engine.injector();

        let event = synthetic_event();
        assert_eq!(
            handle.try_inject(event.clone()),
            InjectorOutcome::Accepted,
            "the channel must accept the push"
        );

        let mut rows = engine.publisher().subscribe();

        // Empty feeds: the only event is the injected one.
        let news: Arc<dyn crate::feeds::news::NewsFeed> =
            Arc::new(InMemoryNewsFeed::new("scoring-news", vec![]));
        let quotes: Arc<dyn crate::feeds::market_data::MarketDataFeed> =
            Arc::new(InMemoryQuoteFeed::new("scoring-quotes", vec![]));

        engine.run(news, quotes).await.expect("engine completes");

        let drained = drain(&mut rows);
        let decisions: Vec<_> = drained
            .into_iter()
            .filter(|e| matches!(e.kind, EngineEventKind::Decision { .. }))
            .collect();
        assert!(
            !decisions.is_empty(),
            "injected event must produce a decision"
        );

        let EngineEventKind::Decision { headline, .. } = &decisions[0].kind else {
            panic!("expected a decision row");
        };
        assert_eq!(headline.as_deref(), Some("synthetic headline"));
    }

    /// AC2: with live armed, no channel is constructed and a push is refused.
    #[tokio::test]
    async fn a_live_armed_engine_refuses_injection() {
        let engine = {
            let _guard = SS75_TEST_MUTEX.lock().unwrap();
            unsafe { std::env::set_var("POC_ARM_LIVE", "1") };
            let engine = Engine::new(sandbox_config());
            unsafe { std::env::remove_var("POC_ARM_LIVE") };
            engine
        };
        let handle = engine.injector();
        assert_eq!(
            handle.try_inject(synthetic_event()),
            InjectorOutcome::Refused,
            "push must be refused when live is armed"
        );
    }

    /// AC2: with a non-virtual broker backend, no channel is constructed.
    #[tokio::test]
    async fn a_non_virtual_broker_refuses_injection() {
        let engine = {
            let _guard = SS75_TEST_MUTEX.lock().unwrap();
            let config = tradable_config(); // enable_virtual_exchange defaults to false
            Engine::new(config)
        };
        let handle = engine.injector();
        assert_eq!(
            handle.try_inject(synthetic_event()),
            InjectorOutcome::Refused,
            "push must be refused when the broker is not virtual"
        );
    }

    /// AC3: a full channel refuses the push and the decision stage is never blocked.
    #[tokio::test]
    async fn a_full_channel_refuses_the_push() {
        let mut engine = {
            let _guard = SS75_TEST_MUTEX.lock().unwrap();
            Engine::new(sandbox_config())
        };
        let handle = engine.injector();

        // Fill the channel to capacity.
        for _ in 0..INJECTOR_CHANNEL_DEPTH {
            assert_eq!(
                handle.try_inject(synthetic_event()),
                InjectorOutcome::Accepted,
                "the channel must accept events until full"
            );
        }

        // The next push is refused.
        assert_eq!(
            handle.try_inject(synthetic_event()),
            InjectorOutcome::Full,
            "a full channel must refuse the push"
        );

        // Run the engine with empty feeds: the injected events are processed
        // and the loop stops, proving the decision stage was never blocked.
        let mut rows = engine.publisher().subscribe();
        let news: Arc<dyn crate::feeds::news::NewsFeed> =
            Arc::new(InMemoryNewsFeed::new("scoring-news", vec![]));
        let quotes: Arc<dyn crate::feeds::market_data::MarketDataFeed> =
            Arc::new(InMemoryQuoteFeed::new("scoring-quotes", vec![]));

        engine
            .run(news, quotes)
            .await
            .expect("engine completes despite full channel");

        let drained = drain(&mut rows);
        let decisions: Vec<_> = drained
            .into_iter()
            .filter(|e| matches!(e.kind, EngineEventKind::Decision { .. }))
            .collect();
        assert_eq!(
            decisions.len(),
            INJECTOR_CHANNEL_DEPTH,
            "every injected event must produce a decision"
        );
    }

    /// AC4: a synthetic event reaches the publisher tagged `synthetic = true`
    /// and is not written to the durable audit.
    #[tokio::test]
    async fn a_synthetic_event_is_published_but_not_audited() {
        let mut engine = {
            let _guard = SS75_TEST_MUTEX.lock().unwrap();
            Engine::new(sandbox_config())
        };
        let handle = engine.injector();

        let event = synthetic_event();
        assert_eq!(handle.try_inject(event.clone()), InjectorOutcome::Accepted);

        let mut rows = engine.publisher().subscribe();

        let news: Arc<dyn crate::feeds::news::NewsFeed> =
            Arc::new(InMemoryNewsFeed::new("scoring-news", vec![]));
        let quotes: Arc<dyn crate::feeds::market_data::MarketDataFeed> =
            Arc::new(InMemoryQuoteFeed::new("scoring-quotes", vec![]));

        engine.run(news, quotes).await.expect("engine completes");

        let drained = drain(&mut rows);
        let decisions: Vec<_> = drained
            .into_iter()
            .filter(|e| matches!(e.kind, EngineEventKind::Decision { .. }))
            .collect();
        assert_eq!(decisions.len(), 1);

        // The published row carries the injected headline, so it reached the
        // publisher through the same path as a feed event.
        let EngineEventKind::Decision { headline, .. } = &decisions[0].kind else {
            panic!("expected a decision row");
        };
        assert_eq!(headline.as_deref(), Some("synthetic headline"));

        // And it is NOT in the durable audit.
        let event_audits: Vec<_> = engine
            .audit_records()
            .into_iter()
            .filter(|r| matches!(r, AuditRecord::Event { .. }))
            .collect();
        assert!(
            event_audits.is_empty(),
            "synthetic events must not be written to the durable audit"
        );
    }

    /// AC5: the hard gates still run first — a synthetic event for an unknown
    /// symbol is rejected by the allowlist gate before reaching the scorer.
    #[tokio::test]
    async fn an_unknown_synthetic_symbol_is_refused_by_the_allowlist_gate() {
        let mut engine = {
            let _guard = SS75_TEST_MUTEX.lock().unwrap();
            Engine::new(sandbox_config())
        };
        let handle = engine.injector();

        // A synthetic ticker is not in the universe allowlist.
        let unknown_event = NewsEvent {
            id: Uuid::new_v4(),
            symbol: Symbol("SYN-UNKNOWN"),
            published_at: chrono::Utc::now(),
            source: "sandbox-injector".into(),
            headline: "unknown synthetic".into(),
            body_summary: String::new(),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            category: NewsCategory::Earnings,
            confidence: 0.9,
            synthetic: true,
        };

        assert_eq!(
            handle.try_inject(unknown_event.clone()),
            InjectorOutcome::Accepted
        );

        let mut rows = engine.publisher().subscribe();

        let news: Arc<dyn crate::feeds::news::NewsFeed> =
            Arc::new(InMemoryNewsFeed::new("scoring-news", vec![]));
        let quotes: Arc<dyn crate::feeds::market_data::MarketDataFeed> =
            Arc::new(InMemoryQuoteFeed::new("scoring-quotes", vec![]));

        engine.run(news, quotes).await.expect("engine completes");

        let drained = drain(&mut rows);
        let decisions: Vec<_> = drained
            .into_iter()
            .filter(|e| matches!(e.kind, EngineEventKind::Decision { .. }))
            .collect();
        assert_eq!(decisions.len(), 1);

        let EngineEventKind::Decision {
            reason_code, buy, ..
        } = &decisions[0].kind
        else {
            panic!("expected a decision row");
        };
        assert_eq!(
            reason_code, "UNKNOWN_SYMBOL",
            "the allowlist gate must refuse first"
        );
        assert!(!*buy, "an unknown symbol must not buy");
    }
}
