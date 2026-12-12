# Rust News-Driven Stock Trading POC — Build Specification

**Purpose:** Build a small, measurable Rust application that detects news-related stock symbols, evaluates a predefined BUY / NO-BUY rule set using preloaded local data, submits broker orders, and manages exits with a maximum five-minute holding target.

**Primary latency objective:** From the time the application receives a qualifying news event to broker order submission: **p95 ≤ 1.0 s, p99 ≤ 3.0 s**. The absolute 3-second requirement is an application-side target, not a guarantee of exchange fill. Broker, feed, network, exchange, liquidity, halts, and market conditions are outside the application's control.

**POC safety default:** Paper trading only. Live trading must require a deliberate configuration change, an explicit arming procedure, broker account validation, and risk controls.

---

## 1. Scope and non-goals

### In scope
- Rust event-driven service, continuously running.
- Live news/event stream and live quote/trade stream.
- Symbol normalization and fast news-to-ticker association.
- Locally cached symbol metadata, historical features, corporate actions, and precomputed rule inputs.
- Deterministic, explainable BUY / NO-BUY evaluation (no remote LLM in the critical path).
- Broker adapter for order submission, cancel/replace, order updates, and exit orders.
- Position state machine with time-based and risk-based exits.
- Persistent event, decision, order, fill, and latency records.
- Replay/backtest harness and paper trading.

### Explicitly out of scope for first POC
- Market making, cross-venue arbitrage, colocated exchange access, or HFT claims.
- Predicting returns with an opaque model.
- Supporting many brokers or markets at once.
- Guaranteed profitable trades or guaranteed execution in 3 seconds.
- Using data without the relevant market-data license.

## 2. Important feasibility constraints

1. **The ticker alone is not enough.** A ticker must be evaluated against the current bid/ask, spread, liquidity, volatility, trading status, event freshness, and exposure limits. A stale local snapshot can make a fast decision wrong.
2. **News delivery latency dominates many designs.** Measure event source timestamp, provider receive timestamp, and local receive timestamp separately. If news reaches the feed late, Rust cannot recover the lost time.
3. **Order submission is not execution.** Record broker acknowledgement and fill separately. Do not treat HTTP success or order acknowledgement as a fill.
4. **Market data licensing matters.** Publicly visible information is not automatically free to store, process, or use commercially. Confirm exchange/provider permissions, derived-data restrictions, and retention rights.
5. **Five minutes is a strategy constraint, not a profit guarantee.** A forced exit can realize a loss; a market order can slip significantly in thin or halted securities.
6. **A local database is for reference and audit, not a substitute for live quote validation.** Use an in-memory cache for the hot path and live streamed prices for the final pre-trade check.

## 3. Recommended POC architecture

```mermaid
flowchart LR
  N[Licensed news/event WebSocket] --> R[Receive + timestamp]
  Q[Live quote/trade WebSocket] --> QC[Quote cache]
  R --> P[Parse + normalize symbols]
  P --> F[Local feature cache lookup]
  QC --> E[Rule evaluator]
  F --> E
  E -->|NO BUY| L[Decision/audit log]
  E -->|BUY + risk gates| X[Execution state machine]
  X --> B[Broker API adapter]
  B --> U[Order/fill stream]
  U --> X
  X --> T[Exit manager: stop/time/target]
  T --> B
  L --> DB[(SQLite/PostgreSQL audit store)]
  X --> DB
```

### Critical-path principle
Keep the path from event receive → symbol resolve → cached feature lookup → deterministic evaluation → risk checks → broker order submission in memory and free of:
- REST calls for fundamentals/news enrichment;
- LLM inference;
- synchronous disk writes;
- blocking locks;
- full database scans;
- DNS/TLS connection setup per order.

Establish and authenticate WebSocket connections in advance. Keep broker HTTP connections warm. Use a preloaded cache keyed by normalized ticker. Use bounded queues and explicit overload behavior.

## 4. Suggested POC stack

- **Language:** stable Rust (pin toolchain in `rust-toolchain.toml`).
- **Async runtime:** Tokio.
- **WebSockets:** `tokio-tungstenite` (or provider SDK if it is well-maintained).
- **HTTP:** `reqwest` with Rustls and connection pooling.
- **Serialization:** `serde`, `serde_json`; consider MessagePack if the provider supports it and benchmarking justifies it.
- **Time:** `time` or `chrono`; use monotonic `std::time::Instant` for latency durations.
- **Local cache:** in-memory `HashMap`/`DashMap` or a single-owner cache task; immutable precomputed feature records.
- **Audit store:** SQLite via `sqlx` for POC, WAL mode; or PostgreSQL if concurrent service operation is required. Never await database writes on the order critical path.
- **Logging/metrics:** `tracing`, `tracing-subscriber`, Prometheus-compatible metrics or OpenTelemetry.
- **Configuration:** `config` + environment variables; secrets from environment/secret manager, not source control.
- **Testing:** `cargo test`, property tests (`proptest`), replay fixtures, integration tests against broker paper environment.
- **Deployment:** Linux host in a region close to the broker's API endpoint; stable wired/cloud network; NTP/chrony time sync. Measure from the actual deployment location.

Use few dependencies, pin versions, audit dependencies, and benchmark before optimizing.

## 5. Data sources and provider choice

Choose **one news provider, one market-data provider, and one broker** for the POC. Confirm account eligibility and permissions before implementing.

Potential starting points:
- Alpaca provides stock market-data WebSocket streams and news streaming in its documented market-data interface; its US Trading API paper/live endpoints and EU Broker API are distinct products and access requirements differ.
- Interactive Brokers offers APIs including Web API/WebSocket and TWS API. API market data generally requires suitable subscriptions; TWS market-data updates may be snapshot-interval based rather than every tick.
- A dedicated licensed newswire/feed may be necessary if the target is very fast breaking news. Compare timestamp quality, symbol mapping, delivery latency, and coverage—not just price.

References (verify current access, fees, terms, and eligibility):
- Alpaca market-data WebSocket: https://docs.alpaca.markets/us/docs/streaming-market-data
- Alpaca stock data WebSocket feeds: https://docs.alpaca.markets/us/v1.1/docs/real-time-stock-pricing-data
- Alpaca account market-data plan limits: https://docs.alpaca.markets/us/docs/about-market-data-api
- Alpaca order/account streaming: https://docs.alpaca.markets/us/docs/websocket-streaming
- Alpaca Europe API platform: https://docs.alpaca.markets/eu/docs/alpaca-api-platform
- Alpaca Europe Broker API sandbox onboarding: https://docs.alpaca.markets/eu/docs/getting-started-with-broker-api
- IBKR API overview: https://www.interactivebrokers.com/docs/
- IBKR Web API WebSocket: https://www.interactivebrokers.com/docs/web-api/ws/introduction
- IBKR TWS streaming data cadence/subscriptions: https://www.interactivebrokers.com/docs/tws-api/doc/md/streaming-data
- IBKR order placement: https://www.interactivebrokers.com/docs/tws-api/doc/orders/place-order

**Broker decision gate:** For an individual account in Denmark, verify which broker API is actually available for the intended account type, market, instrument, and jurisdiction. Do not assume that a broker's US API, EU API, paper account, or partner-only API is interchangeable.

## 6. Local data that should be prepared ahead of time

Build an offline updater that runs outside market hours and periodically refreshes:
- Instrument master: ticker, exchange, currency, instrument type, active/tradable status, lot size, tick size.
- Company identity and symbol aliases; ticker changes and mergers.
- Corporate actions: splits, dividends, symbol changes, delistings.
- Historical bars and computed features: average volume, ATR/volatility, gap statistics, intraday volume profile, recent returns.
- Fundamental reference features only if they are genuinely part of the strategy (e.g. market cap, float, sector); record source and as-of time.
- News keyword/entity mappings and a curated event taxonomy.
- Risk configuration, allowed instruments, maximum exposure, cooldown lists.
- Cached symbol-to-company mappings from the chosen news provider.

Every record must have `source`, `updated_at`, `effective_at` where applicable, and a freshness policy. Store data licenses/terms alongside provider documentation.

**Do not use cached values for live bid/ask, current trading halt status, or current order/position state.** Obtain those from live feeds/broker state.

## 7. Strategy POC: deterministic BUY / NO-BUY

Start with a transparent rule engine, not ML. Treat this as a test strategy, not an investment recommendation.

### Event qualification
- News event is within configured freshness window (e.g. ≤ 2 seconds from provider timestamp; tune only after feed measurements).
- Symbol resolves unambiguously to an active, allowed instrument.
- Event category is on an explicit allowlist (e.g. earnings beat, raised guidance, regulatory approval); reject ambiguous or low-confidence mappings.
- Deduplicate by provider event ID and by `(symbol, event class, time bucket)`.

### Market gates (illustrative; calibrate in replay)
- Market is open and instrument is not halted.
- Quote is fresh (e.g. no more than 250–500 ms old).
- Spread in basis points is below configured cap.
- Minimum price and liquidity thresholds pass.
- Current volume/relative-volume signal passes.
- Price is not already excessively extended from a reference price.
- No existing position or pending entry for the symbol.
- Account buying power and total portfolio exposure are within limits.
- Event is not on a cooldown/rejected-event list.

### Score / decision
A first POC can use Boolean gates and a small weighted score:
- event category confidence;
- news freshness;
- relative volume;
- price momentum;
- spread/liquidity penalty;
- volatility penalty.

Return a structured `Decision` containing:
`decision_id`, `symbol`, `BUY|NO_BUY`, `reason_codes[]`, `score`, `event_timestamp`, `quote_timestamp`, `features_as_of`, `config_version`.

No hidden or unexplained decisions. Persist the complete reason codes.

## 8. Execution and order-management design

### State machine
```text
FLAT
  -> ENTRY_PENDING
  -> OPEN
  -> EXIT_PENDING
  -> CLOSED

ENTRY_PENDING -> FLAT       (rejected/cancelled/timeout)
OPEN -> EXIT_PENDING        (stop, target, time limit, risk kill)
EXIT_PENDING -> OPEN        (exit rejected; reconcile and retry safely)
EXIT_PENDING -> CLOSED      (confirmed fill)
Any state -> HALTED         (critical safety or broker reconciliation failure)
```

### Entry
- Apply risk checks one final time immediately before submission.
- Prefer a limit or marketable-limit policy for the POC to cap slippage; choose order type only after broker semantics and strategy tests.
- Attach unique client order ID/idempotency key.
- Submit without waiting for database logging.
- Track broker acknowledgement, partial fills, full fills, rejects, cancels, and timeouts via streaming updates.
- If order state is uncertain, query/reconcile before retrying. Never blindly resend and risk duplicate buys.

### Exit policy
- Configure a hard maximum holding timer of 5 minutes from the chosen reference (recommend first fill timestamp).
- Also implement a protective loss threshold and optional take-profit threshold.
- Exit immediately on critical news reversal, trading halt/marketability risk policy, or kill switch as configured.
- Use broker-native bracket/OCO orders if supported and verified; otherwise manage exits locally and account for connectivity failure.
- If exit order is not acknowledged, escalate, reconcile, and apply a documented retry policy.
- Record realized P&L net of commissions, fees, and estimated/actual slippage.

The five-minute timer must not be the only exit control. The system needs an explicit policy for a halted stock or unavailable broker where an exit cannot execute.

## 9. Latency budget and instrumentation

Measure each stage with monotonic clock durations and preserve wall-clock timestamps for event correlation.

| Stage | Target budget (illustrative) |
|---|---:|
| Event provider delivery → local receive | Measure; provider-dependent |
| Parse + symbol resolution | 1–10 ms |
| Cache lookup + feature assembly | 1–5 ms |
| Rules + risk gates | 1–10 ms |
| Order request serialization | 1–5 ms |
| Network + broker acknowledgement | Measure; often dominant |
| **Local receive → order submission** | **p95 ≤ 100 ms goal** |
| **Provider event timestamp → submission** | **p99 ≤ 3 s acceptance target** |

The 100 ms local goal is an engineering target, not a promise. Establish baselines on the actual feed, host, and broker.

Required metrics:
- `news_event_age_ms`
- `news_receive_to_decision_ms`
- `decision_to_order_submit_ms`
- `order_submit_to_ack_ms`
- `order_ack_to_first_fill_ms`
- `event_to_first_fill_ms`
- `exit_trigger_to_submit_ms`
- `position_duration_ms`
- `slippage_bps`
- `realized_pnl_net`
- feed reconnect count, stale quote count, queue depth, rejected orders, duplicate events, partial fills.

Use p50, p95, p99, max, and counts. Alert if latency exceeds threshold or feeds become stale.

## 10. Risk and operational safety requirements

Mandatory:
- Paper mode is default and clearly visible in logs/UI.
- Max shares/notional per trade and max total exposure.
- Max daily loss; max number of trades/day; max concurrent positions.
- Per-symbol cooldown and duplicate-entry prevention.
- Allowed ticker/exchange list; exclude low-liquidity, OTC, and restricted instruments in POC.
- Stale data gate and feed-health circuit breaker.
- Broker/account reconciliation on startup and after reconnect.
- Kill switch: stop new entries and cancel pending entries; exit positions only under configured safe policy.
- Secure API keys; least privilege; no credentials in logs or Git.
- Persist configuration version for every decision/order.
- All actions audited; system clock monitored.
- On unexpected state, fail closed (NO BUY) rather than improvising.
- Explicit manual arming before live mode; live trading disabled in CI and tests.

Regulatory, tax, broker terms, market-data licensing, and jurisdictional constraints should be checked with qualified professionals before live use. Automated trading can lose money rapidly.

## 11. Proposed repository layout

```text
news-trader-poc/
├── Cargo.toml
├── rust-toolchain.toml
├── .env.example
├── README.md
├── config/
│   ├── strategy.toml
│   ├── risk.toml
│   └── instruments.toml
├── migrations/
│   └── 001_init.sql
├── data/
│   ├── fixtures/
│   └── cache/                 # generated; never commit licensed datasets
├── src/
│   ├── main.rs
│   ├── config.rs
│   ├── clock.rs
│   ├── model/
│   │   ├── event.rs
│   │   ├── quote.rs
│   │   ├── decision.rs
│   │   ├── order.rs
│   │   └── position.rs
│   ├── feeds/
│   │   ├── news.rs
│   │   ├── market_data.rs
│   │   └── reconnect.rs
│   ├── cache/
│   │   ├── instrument_cache.rs
│   │   └── feature_cache.rs
│   ├── strategy/
│   │   ├── symbol_resolver.rs
│   │   ├── event_filter.rs
│   │   ├── evaluator.rs
│   │   └── reason_codes.rs
│   ├── risk/
│   │   ├── pre_trade.rs
│   │   ├── limits.rs
│   │   └── circuit_breaker.rs
│   ├── execution/
│   │   ├── broker.rs
│   │   ├── broker_adapter.rs
│   │   ├── order_manager.rs
│   │   └── idempotency.rs
│   ├── positions/
│   │   ├── state_machine.rs
│   │   └── exit_manager.rs
│   ├── persistence/
│   │   ├── writer.rs
│   │   └── schema.rs
│   └── telemetry/
│       ├── metrics.rs
│       └── tracing.rs
└── tests/
    ├── strategy_replay.rs
    ├── order_state_machine.rs
    ├── risk_limits.rs
    └── broker_paper.rs
```

## 12. Core Rust domain types (starter outline)

```rust
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionKind {
    Buy,
    NoBuy,
}

#[derive(Debug, Clone)]
pub struct NewsEvent {
    pub provider_event_id: String,
    pub symbol: String,
    pub headline: String,
    pub provider_timestamp_ms: i64,
    pub received_timestamp_ms: i64,
    pub received_monotonic: Instant,
    pub event_category: Option<String>,
    pub symbol_confidence: f32,
}

#[derive(Debug, Clone)]
pub struct QuoteSnapshot {
    pub symbol: String,
    pub bid: f64,
    pub ask: f64,
    pub bid_size: u64,
    pub ask_size: u64,
    pub exchange_timestamp_ms: i64,
    pub received_timestamp_ms: i64,
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub kind: DecisionKind,
    pub score: f32,
    pub reason_codes: Vec<String>,
    pub config_version: String,
}

pub trait Broker: Send + Sync {
    async fn submit_order(&self, request: OrderRequest)
        -> Result<OrderAck, BrokerError>;
    async fn cancel_order(&self, broker_order_id: &str)
        -> Result<(), BrokerError>;
    async fn get_order(&self, broker_order_id: &str)
        -> Result<OrderStatus, BrokerError>;
    async fn get_positions(&self)
        -> Result<Vec<PositionSnapshot>, BrokerError>;
}
```

Treat this as a design sketch, not drop-in compiling code. Choose and implement a specific broker adapter after API access is confirmed. Do not invent endpoint URLs or request fields; generate the adapter against the broker's current official API specification.

## 13. POC implementation phases

### Phase 0 — Define measurable requirements
- Choose US equities or another single market.
- Choose broker and confirm paper API access from Denmark/account type.
- Choose news feed and market-data subscription.
- Define max trade notional, max daily loss, allowed instruments, entry/exit rules.
- Define latency clock boundaries: provider event time vs local receive time vs broker ack.

### Phase 1 — Feed capture + local cache (no orders)
- Connect news and quote WebSockets at startup.
- Parse events and normalize symbols.
- Maintain latest quote cache and preloaded instrument/feature cache.
- Log every event with timestamps.
- Benchmark event parsing and symbol resolution.

### Phase 2 — Replayable evaluator
- Create recorded event/quote fixtures.
- Implement event qualification, gates, score, reason codes.
- Replay data deterministically.
- Validate no-buy behavior for stale, ambiguous, wide-spread, halted, or disallowed symbols.

### Phase 3 — Paper broker integration
- Implement broker adapter and streaming order updates.
- Add client order IDs and idempotent retry/reconciliation.
- Submit paper orders only.
- Simulate partial fills, rejects, timeouts, and disconnects in tests.

### Phase 4 — Position and exit management
- Track fills, not just order acknowledgements.
- Implement hard 5-minute timer from first fill.
- Implement loss limit, optional target, and safe retry/reconcile behavior.
- Confirm the app handles partial fills and canceled/rejected exits.

### Phase 5 — Benchmark and harden
- Run a soak test across a full market session.
- Measure p50/p95/p99/max latency.
- Inject feed outages, stale quotes, broker timeouts, duplicate news, and restart/recovery.
- Test kill switch and account reconciliation.
- Compare paper results to replay and account for fees/slippage.

### Phase 6 — Live readiness review (not automatic)
- Review the strategy and paper results independently.
- Verify API permissions, broker terms, market-data license, local legal/tax requirements.
- Start with a manually capped tiny allocation, only after explicit approval.
- Keep a human kill switch and daily loss ceiling.

## 14. Acceptance criteria for POC

POC is successful technically if:
- Receives and timestamps provider news and live quotes continuously.
- Symbol resolution and evaluation are deterministic and locally executed.
- For a defined replay dataset, local receive → decision p99 is < 25 ms (target; document actual).
- Local receive → broker order submission p99 is < 100 ms on the selected deployment setup (target; document actual).
- Provider event timestamp → order submission p99 ≤ 3 seconds **for events delivered within the chosen freshness window**; report feed delay separately.
- No duplicate orders in duplicate-event, retry, reconnect, or restart tests.
- Every BUY/NO-BUY has reason codes and a config version.
- Every position has a documented exit path and time limit.
- Five-minute exit trigger is generated at the configured deadline; execution may still be delayed by market/broker constraints.
- Paper trading is default; live mode cannot be activated by accident.
- Dashboard/report shows latency distribution, fills, slippage, fees, net P&L, and risk-limit events.

## 15. Configuration example

```toml
[app]
mode = "paper"
config_version = "poc-0.1.0"
market = "US_EQUITIES"

[latency]
max_event_age_ms = 2000
max_quote_age_ms = 500
event_to_submit_target_ms = 3000

[strategy]
allowed_event_categories = ["earnings_beat", "raised_guidance"]
min_symbol_confidence = 0.95
max_spread_bps = 30
min_price = 2.00
min_average_daily_volume = 500000
cooldown_seconds = 300

[execution]
max_holding_seconds = 300
entry_order_policy = "marketable_limit"
exit_order_policy = "marketable_limit"
client_order_id_prefix = "news-poc"

[risk]
max_trade_notional = 500
max_total_exposure = 1000
max_concurrent_positions = 2
max_daily_loss = 100
max_trades_per_day = 10
live_trading_armed = false
```

These are illustrative settings only. They are not validated profitable thresholds or financial advice. Validate instrument currency, notional units, and broker order semantics.

## 16. Benchmark methodology

For every event, capture:
- `t_provider`: timestamp supplied by news provider;
- `t_receive`: local wall clock at event arrival;
- `m_receive`: local monotonic clock at event arrival;
- `m_decision`: monotonic clock after decision;
- `m_submit_start`: immediately before broker request;
- `m_ack`: broker acknowledgement receive;
- `m_fill`: first/full fill update;
- `m_exit_trigger`, `m_exit_submit`, `m_exit_fill`.

Report:
- Provider-to-local feed delay = `t_receive - t_provider` (clock offset caveat).
- Local decision time = `m_decision - m_receive`.
- Decision-to-submit = `m_submit_start - m_decision`.
- Submit-to-ack = `m_ack - m_submit_start`.
- Event-to-fill = `m_fill - m_receive` (plus provider delay separately).

Use monotonic timing for local duration. Synchronize host time and monitor drift. Never claim a 3-second success based solely on the local processing metric if provider delivery delay is omitted.

## 17. Key risks / questions to settle before coding the broker adapter

- Which market and symbols: US-listed stocks, European stocks, or both?
- Which broker account/API is available to the user in Denmark?
- Which news provider supplies the earliest timestamped events and reliable ticker mapping?
- Does the feed include headlines, structured event types, or only raw text?
- Are live quote subscriptions comprehensive and licensed for this use?
- Which order types and time-in-force values are supported for the selected instruments?
- What is the strategy's actual statistical edge after fees, spread, slippage, and adverse selection?
- What happens if a stock is halted, the API disconnects, or an exit order is rejected?
- Is the application for personal use only, or will it execute/manage funds for other people? The latter can materially change regulatory obligations.

## 18. Build commands (initial project)

```bash
cargo new news-trader-poc
cd news-trader-poc
```

Add dependencies only after selecting the broker and feed. Initial development sequence:
```bash
cargo fmt --all
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```

Do not connect live broker credentials during initial development.

---

## Bottom line

A Rust application can keep its own evaluation and order-submission logic comfortably below three seconds with a warm connection, preloaded data, a simple deterministic strategy, and a measured deployment. The main challenge is not Rust execution speed; it is timely news delivery, quality/current market data, broker/API round-trip, order execution quality, and risk handling.

Start with **feed capture → replayable decision engine → paper broker → position/exit manager → latency benchmark**. Do not begin with live auto-buying.

## 19. Overnight Company Intelligence Engine (precomputation design)

### 19.1 Take: precompute heavily, but separate static knowledge from live state

This is the recommended design for the POC. Run a batch intelligence pipeline after the market closes and before the next session. It should do expensive retrieval, cleaning, feature engineering, scoring, and validation, then publish a compact, versioned local snapshot. At market open, the real-time engine loads that snapshot into RAM.

**Do not attempt to store every document and raw datum in the hot-path cache.** Store raw source material in a data lake/archive for traceability, while keeping only structured features, risk flags, confidence, provenance, and concise summaries in the fast local lookup structure. The hot path should not perform embedding searches, read filings, run an LLM, or scan a company's entire history.

Precompute the company's structural / historical profile and a baseline assessment. Do not precompute the final BUY decision: the final decision must include the newly arrived catalyst, its novelty and polarity, live price/quote, spread, liquidity, current volume, trading status, and current account risk.

### 19.2 Nightly pipeline stages

```mermaid
flowchart TD
  A[Schedule after close] --> B[Fetch permitted source data]
  B --> C[Normalize, deduplicate, timestamp, entity-resolve]
  C --> D[Validate completeness and point-in-time correctness]
  D --> E[Compute fundamentals, valuation, quality, risk]
  E --> F[Compute historical price/volume and volatility features]
  F --> G[Build company and ticker baseline profiles]
  G --> H[Score, confidence, reason codes, freshness flags]
  H --> I[Write new versioned snapshot]
  I --> J[Run validation and compare with prior snapshot]
  J --> K[Atomic publish; retain previous good snapshot]
  K --> L[Pre-open loader maps snapshot into RAM]
```

Recommended execution steps:
1. Schedule the pipeline after each relevant market close, with separate calendars for each market and timezone.
2. Fetch incremental updates first; perform full reconciliation periodically.
3. Normalize data into a common schema; retain provider/source IDs and as-of timestamps.
4. Resolve issuer identity, ticker aliases, exchange, currency, instrument type, and corporate actions.
5. Compute derived features and scores using deterministic, versioned code.
6. Run data-quality checks, missing-field checks, freshness checks, and anomaly checks.
7. Write a new snapshot to a temporary versioned location; do not overwrite the currently active snapshot while building it.
8. Validate snapshot row counts, schema version, checksums, and critical-field coverage.
9. Publish atomically (e.g. update a manifest/current pointer only after validation) and preserve the previous known-good snapshot for rollback.
10. Before market open, load all allowed symbols into RAM, warm indexes, and verify feed and broker connections independently.
11. During the session, accept small incremental updates through a separate updater; do not stall the trading event loop to refresh the entire universe.

### 19.3 What to compute for each company/ticker

Store a compact `CompanyIntelligence` record per instrument. Potential feature groups:

**Identity and eligibility**
- Canonical symbol, issuer ID, exchange, currency, instrument class, ticker aliases.
- Active/tradable status as of the snapshot, tick size, lot size, market calendar.
- Corporate actions, split-adjustment metadata, recent symbol changes.
- POC allowlist status and exclusions (e.g. OTC, thin liquidity, unsupported instrument).

**Fundamental quality and financial condition**
- Revenue, revenue growth, margins, earnings, cash flow, debt, cash, dilution/share count.
- Profitability, balance-sheet quality, earnings consistency, and financial distress flags.
- Latest filing date and fiscal period for each field; distinguish reported values from estimates.
- Missing-data indicators and source confidence. Avoid treating missing values as zero.

**Valuation context**
- Valuation multiples where applicable (e.g. P/E, EV/sales, EV/EBITDA, price/book), with methodology and as-of date.
- Historical valuation percentile or range, peer/sector context if sufficiently comparable.
- Explicit caveats for negative earnings, unusual capital structures, or incomparable peers.

**Historical market behavior**
- Adjusted historical bars, returns across selected horizons, gap behavior.
- Average daily dollar volume and volume, volatility/ATR, drawdown, beta if used.
- Intraday volume profile by time bucket, historical spread/liquidity estimates if licensed and available.
- Reaction history to earnings and other event classes, calculated from point-in-time data.

**Risk and trading suitability**
- Liquidity and volatility risk tier; price/volume eligibility.
- Recent abnormal moves, trading-halt history where data is available, event-risk calendar.
- Concentration / sector tags for portfolio risk limits.
- Data freshness and data-quality status; flags that force NO-BUY if critical inputs are stale or invalid.

**Baseline assessment**
- A small structured baseline score and its component scores (quality, valuation, balance-sheet risk, volatility/liquidity suitability).
- Reason codes, confidence, model/rule version, source provenance.
- A concise human-readable synopsis for monitoring/debugging only; it must not be required by the low-latency evaluator.

The baseline score is not itself a signal that a stock will rise. Fundamental attractiveness and a short-term news reaction are different questions. A company can be fundamentally strong but unsuitable for a five-minute trade, or fundamentally weak while news causes a short-lived price jump.

### 19.4 How the live engine uses the snapshot

When a ticker arrives:
1. Resolve the ticker to the canonical instrument ID.
2. Fetch its `CompanyIntelligence` record from the in-memory cache (expected O(1) hash lookup).
3. Reject immediately if the record is missing, invalid, excluded, or outside the freshness policy.
4. Parse/classify the current news event using a low-latency local classifier or structured provider fields; evaluate event type, polarity, novelty, surprise, and confidence. Keep external LLM calls out of this path.
5. Join the baseline with live quote/trade features and current portfolio/account state.
6. Apply strategy gates and risk limits; produce BUY/NO-BUY with reason codes.
7. Submit only if all gates pass; monitor broker updates and position exits.

The live catalyst must be assessed separately from the nightly profile. If using a model, pre-load it locally and benchmark inference latency. For the first POC, a deterministic classifier/rule set or provider's structured event category is easier to test and explain.

### 19.5 Snapshot data structure and local storage

Illustrative Rust shape:

```rust
#[derive(Clone, Debug)]
pub struct CompanyIntelligence {
    pub instrument_id: u64,
    pub symbol: String,
    pub snapshot_version: String,
    pub as_of_utc_ms: i64,
    pub data_quality_ok: bool,
    pub fundamental_quality_score: f32,
    pub valuation_score: f32,
    pub balance_sheet_risk_score: f32,
    pub volatility_tier: u8,
    pub liquidity_tier: u8,
    pub average_daily_dollar_volume: f64,
    pub atr_percent: f32,
    pub sector_id: u16,
    pub eligibility_flags: u32,
    pub reason_codes: Vec<u16>,
}
```

This is only an example schema; scores need clear definitions, units, and versioning. Avoid unbounded strings or huge vectors in the hot-path record. Map compact reason-code IDs to strings outside the critical path.

Storage recommendation for the POC:
- **Archive/raw layer:** compressed files (e.g. Parquet) partitioned by provider/date for offline research, subject to provider licensing.
- **Feature/snapshot layer:** a compact, versioned binary or Parquet snapshot; SQLite can hold metadata, mappings, and audit records.
- **Hot layer:** preloaded `HashMap<InstrumentId, CompanyIntelligence>` (or a measured alternative) in RAM.
- **Audit layer:** asynchronous bounded writer to SQLite/PostgreSQL; the order path must not wait on disk.

Start with a straightforward snapshot format and benchmark it. Do not introduce memory-mapped databases, custom binary layouts, or lock-free data structures until profiling proves they are needed. For updates, use immutable snapshots or safe per-record swaps; never let a background writer mutate a record while a decision reads inconsistent fields.

### 19.6 Point-in-time correctness and look-ahead bias

This is critical for any backtest or model evaluation:
- Each feature must be available as of the simulated decision timestamp, not merely have a period end date earlier than that timestamp.
- Financial reports are usable only from their actual publication/filing time; estimates and revisions require their own timestamps.
- Avoid using later restatements, adjusted histories not available then, or future corporate-action knowledge in historical simulations.
- Preserve source timestamp, ingestion timestamp, effective time, and version where applicable.
- Backtests must reproduce the same snapshot/version that would have existed at the time.

Without point-in-time data, overnight scores may look predictive in backtests but fail in live trading.

### 19.7 Freshness and incremental refresh

Nightly refresh is not enough for every datum. Define different refresh policies by category:
- Company filings/fundamentals: refresh on new filings and scheduled periodic reconciliation.
- Corporate actions and instrument master: refresh daily and immediately on provider alerts when possible.
- Historical price/volume features: refresh after close, with pre-open verification.
- News/event history: incrementally ingest continuously; summarize/recompute affected issuer profile asynchronously.
- Current quotes, volume, halt state, broker positions, buying power, and orders: live stream/API only; never rely on the overnight snapshot.

Use explicit `as_of` and `max_age` policies. A critical stale or missing record must force NO-BUY rather than silently fall back to an old score.

### 19.8 Universe and compute sizing for the POC

Avoid starting with every listed company. Select a bounded universe of liquid, supported instruments (for example, a few hundred to a few thousand symbols) based on the market and feed license. Measure:
- Total source data volume and fetch rate limits;
- nightly job duration and retry behavior;
- feature-computation time per instrument;
- snapshot size and RAM usage;
- pre-open load and validation time;
- update lag after a filing or corporate action.

The nightly job should finish with a safety buffer before the opening bell. If it does not finish or validation fails, publish no new snapshot and retain the prior valid snapshot, marking affected records stale according to policy.

### 19.9 Overnight pipeline acceptance criteria

- A complete, versioned snapshot is ready before the configured pre-open deadline.
- Snapshot schema, checksums, instrument count, and critical-field coverage pass validation.
- Each ticker record contains source/as-of timestamps, quality flags, and rule/model version.
- RAM loading and cache warming complete within a measured target (set after selecting universe and host).
- No hot-path database query, full-document retrieval, remote LLM request, or batch compute is required to evaluate a ticker.
- A ticker lookup plus baseline feature assembly is benchmarked independently (target single-digit milliseconds; report actual p50/p95/p99).
- Failure to update safely causes a controlled fail-closed behavior, with rollback to the last known-good snapshot where permitted.
- Replay uses point-in-time snapshots and avoids look-ahead bias.

## 20. Updated architectural conclusion

The application should be built as two cooperating systems:

1. **Overnight intelligence / data preparation:** compute expensive issuer and historical features, validate them, and publish a versioned local snapshot.
2. **Intraday low-latency trader:** consume news and live market data, retrieve the precomputed profile in memory, evaluate the new catalyst against current conditions and risk, and submit/manage orders.

This separation can make local company-profile lookup and baseline feature assembly very fast. It does not remove latency in the news provider or broker route, and it does not establish that the strategy has an edge. Validate both the engineering latency and the net strategy performance after spread, fees, slippage, and adverse selection in replay and paper trading before considering live use.
