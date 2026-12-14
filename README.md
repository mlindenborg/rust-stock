# Rust Stock — News-Driven Trading POC

A small, measurable Rust application that captures news and quote streams,
evaluates a **deterministic** rule set on each qualifying event, and submits
**paper** orders with a five-minute maximum holding target.

Everything here follows the build specification in `rust_news_trading_poc_spec.md`.
The user stories live in Jira under epic
[SS-1](https://pintle.atlassian.net/browse/SS-1).

## Governing documents

Read the relevant section before implementing. Where documents disagree, the addendum wins and
says so explicitly in its section 0.

| Document | Role |
|---|---|
| `rust_news_trading_poc_spec.md` | Base specification — architecture, layout, gates, phases |
| `rust_news_trading_optimization_training_scaling.md` | Addendum — speed optimization, local model training, multi-stock scaling |
| `virtual_stock_market_for_poc.md` | Source for the simulator requirements |

A companion OpenCode skill (`rust-news-trading`) encodes the same invariants as a checklist,
including the **mandatory code review that follows finishing every user story**. It exists so the
project's rules survive a context reset.

## Speed is the KPI — measured correctly

Speed is the goal, and also the easiest thing here to measure wrongly. Three clocks, always
reported separately:

1. `t_provider` — when the provider emitted the event (wall clock, provider clock).
2. `t_receive` — when we got it (application-side).
3. Local elapsed — monotonic, `std::time::Instant`. Never wall clock.

A local p95 quoted without the provider-delay p95 beside it is not a result. Provider delivery
delay will likely exceed all local processing combined, so a fast local p95 can still be a losing
strategy. Benchmark on a cloud VM close to the broker's API endpoints with `chrony` time sync, not
from a workstation across an ocean.

### Hot-path invariants

These are review blockers, not style nits:

- **No generative LLM in the hot path.** Teacher runs offline; the student is a small int8
  classifier plus an inspectable decision model.
- **Hard gates run first and the model cannot override them.** The model may veto or confirm a
  trade that already passed the gates.
- **Nothing on the order path awaits a DB write, log flush or metric export.** Bounded channels to
  a dedicated writer.
- **No allocation-heavy work, no DNS, no TLS handshake between event receive and order submit.**
  Connect and authenticate before the open.
- **Point-in-time correctness is mandatory.** No lookahead bias anywhere in the features.
- **Paper is the default.** Live requires `POC_ARM_LIVE=1` in the same shell.
- **Version everything** — teacher prompt, teacher model, student weights, decision model, feature
  schema, config. Every decision records the versions used.

## Working agreement

1. Read the referenced spec and addendum sections before implementing.
2. Implement the smallest thing that satisfies the criteria.
3. `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo test` —
   all three green before review.
4. **Code review over the diff, then fix what it finds.** Correctness, best practice, and an
   explicit over-engineering pass.
5. Only then move the Jira story to Done, with a comment recording what was done and what was
   deliberately deferred.

No story reaches Done with the build commands unverified. If the environment cannot run them,
say so in the comment and leave the story In Progress.

## Safety defaults

| Rule | Value |
|---|---|
| Trading mode | **Paper only.** `live` needs `POC_ARM_LIVE=1` in the same shell. |
| ML in the critical path | None, during the whole POC. |
| Latency measurement | Application-side only (spec §9). Network and venue time are excluded. |
| Secrets | Environment only. `.env` is gitignored; `.env.example` lists the variables. |
| Broker credentials | Never required for a paper run. |

## Build and test

The toolchain is pinned by `rust-toolchain.toml` (stable, with `rustfmt` and
`clippy`). `rustup` honours it automatically, so commands are identical on every
machine and in CI:

```bash
# Prerequisites (Windows / MSVC): "Build Tools for Visual Studio" with the C++
# workload must be installed. Without a linker, dependency build scripts fail
# with "could not find Visual Studio 2017 or later" — that is a toolchain gap,
# not a code error.
rustup show                     # confirms the pinned toolchain is installed

cargo build                     # compile the library and the binary
cargo run --release              # run once configuration is in place
cargo fmt --all -- --check       # formatting gate (CI runs this)
cargo clippy --all-targets --all-features -- -D warnings   # lint gate
cargo test                       # unit tests + tests/ integration tests
cargo test --release             # same under release optimisation
```

## Demo the virtual exchange

A reviewer should be able to run the POC and see it work in under five minutes
without reading any code. Three scenarios are committed as fixtures; each runs
offline, needs no credentials, and submits no order to a real broker.

```bash
# +5% news reaction — two qualifying events, two orders, two open positions.
cargo run --release -- --sim --fixture data/fixtures/demo_up_five.jsonl

# -5% news reaction — same shape, different instruments and sentiment.
cargo run --release -- --sim --fixture data/fixtures/demo_down_five.jsonl

# A halt while a position is held — the simulator accepts the order but it
# rests unfilled, so the position never closes.
POC__ENABLE_VIRTUAL_EXCHANGE=true \
  cargo run --release -- --sim --fixture data/fixtures/demo_halt.jsonl
```

The halt scenario is the honest one: a simulator with a halt does not fill the
order, the position stays open, and the report says so rather than showing a
fill that did not happen.

Every run prints the same session report: each event's decision with its stable
reason code, the orders placed, the positions opened and marked to the bid, and
unrealised P&L normalised into DKK.

### What a healthy run shows

The decision, order and position lines are deterministic and are what a
regression would trip:

| Scenario | Decisions | Orders | Positions open |
|---|---|---|---|
| `demo_up_five.jsonl` | 2 BUY, 1 NO-BUY (`SENTIMENT_TOO_WEAK`) | 2 | 2 |
| `demo_down_five.jsonl` | 2 BUY, 1 NO-BUY (`SENTIMENT_TOO_WEAK`) | 2 | 2 |
| `demo_halt.jsonl` | 1 BUY | 1 | 1 |

The latency line is **not** expected to be reproducible — it measures this
machine, and a fresh long always starts negative because the venue already
charged the spread and slippage on entry. Treat the decision, order and
position counts as the assertion, and the latency numbers as indicative.

`POC__ENABLE_VIRTUAL_EXCHANGE=true` swaps the simulator in for paper; the
separator is `__`, and the trailing space in a shell `set` is a parsing error.
The simulator's seeded price is the scenario's own, and `min_price` /
`min_avg_daily_volume` stay unset (0.0) until the risk story reads them.

**These are synthetic scenarios.** They demonstrate the execution and reporting
path; they say nothing about profitability, and no live-readiness claim follows
from them (addendum §2).

Clean checkout from a fresh clone:

```bash
cargo build && cargo clippy --all-targets --all-features -- -D warnings && cargo test
```

### Running

```bash
cp .env.example .env             # then fill in credentials if you have any
cargo run                        # paper mode, using config/strategy.toml
```

Useful flags:

```bash
cargo run -- --help
cargo run -- --mode paper --symbols AAPL,MSFT
cargo run -- --config config/strategy.toml,config/risk.toml
RUST_LOG=debug cargo run         # hot-path traces (very verbose)
POC_LOG_FORMAT=json cargo run    # one JSON object per event
```

Configuration comes from `config/strategy.toml`, `config/risk.toml` and
`config/instruments.toml`, then environment variables prefixed with `POC_`
(using `__` as the section separator, e.g. `POC_RISK__MAX_SHARES=50`).

## Repository layout (spec §11)

```text
rust-stock/
├── Cargo.toml, Cargo.lock, rust-toolchain.toml
├── .env.example, .gitignore
├── README.md
├── config/            strategy.toml, risk.toml, instruments.toml
├── migrations/        001_init.sql          (audit store schema)
├── data/
│   ├── fixtures/      strategy_replay.jsonl (synthetic, committed)
│   └── cache/         generated; gitignored
└── src/
    ├── main.rs        binary entry point
    ├── lib.rs         crate root and module map
    ├── config.rs      file + environment configuration
    ├── clock.rs       monotonic timestamps for durations
    ├── model/         symbol, event, quote, decision, order, position
    ├── feeds/         news, market_data, reconnect
    ├── cache/         instrument_cache, feature_cache
    ├── strategy/      symbol_resolver, event_filter, evaluator, reason_codes
    ├── risk/          pre_trade, limits, circuit_breaker
    ├── execution/     broker, broker_adapter, order_manager, idempotency
    ├── positions/     state_machine, exit_manager
    ├── persistence/   writer, schema
    ├── telemetry/     metrics, tracing
    └── engine.rs      the event loop that orders the layers
└── tests/             strategy_replay, order_state_machine, risk_limits, broker_paper
```

### Deliberate deviations from spec §11

| # | Deviation | Why |
|---|---|---|
| D1 | `src/model/symbol.rs` is an extra model file | `Symbol` is shared by every other model type; a file keeps the others pure. |
| D2 | `src/engine.rs` sits at the crate root | §11 has no root engine module. It is the one place that fixes the *order* the layers run in, and that order is what the POC is testing. |
| D3 | `src/feeds/news.rs` and `src/feeds/market_data.rs` implement `NewsFeed` / `MarketDataFeed` | §11 names the files but not the traits. `quote_feed.rs` became `market_data.rs` because it carries both quotes and prints. |
| D4 | `Engine` is generic over nothing — it owns a `PaperBroker` | Later epics introduce the provider adapter; the seam (`execution::Broker`) already exists. |
| D5 | `config/instruments.toml`'s `exchange` column is the venue column | SS-8 shipped it as the venue MIC before SS-10 landed. SS-10's identity is `(venue, ISIN)`, so the column now holds a MIC (`XCSE`) and a separate `venue` column would duplicate it. |
| D6 | Venue session clocks use a fixed UTC offset, not an IANA time zone | This POC runs EU venues with one offset each, so DST transitions are not modelled. Every venue's session times are **placeholders** in `config/venues.toml` pending verification against the venue's published trading-hours spec, which ADR 001 did not record. Correct them before live use. |
| D7 | `ScoringStage` scores one event at a time | SS-25 lands the queue, the per-event deadline and the fail-closed path — the seam — but one worker means a slow inference still delays the event behind it in the queue. Per-ticker isolation is SS-22's (20+ simultaneous events) job. The stage is not wired into `src/engine.rs`; that is T6's. |
| D8 | `RulesScorer` reports `p_edge` 0/1, `expected_net_bps` 0 and `event_type: Other` | It reports the deterministic gates' verdict, not a probability or a forecast, and it does not classify event types — telling a guidance cut from a guidance raise is what the learned backends are for. Inventing any of the three here would turn a threshold into a return estimate. |

## Dependencies

SS-6 asks for the core set from spec §4: `tokio`, `tokio-tungstenite`,
`reqwest` (**Rustls only**), `serde`/`serde_json`, `tracing`,
`tracing-subscriber`, `sqlx`, `config`, `time`. Exact resolved versions are
pinned in `Cargo.lock`.

Extra crates that exist because the code already used them, and are not part of
the SS-6 core set:

| Crate | Needed by |
|---|---|
| `async-trait` | `async fn` in the `NewsFeed` / `MarketDataFeed` traits |
| `chrono` | existing domain timestamps |
| `clap` | CLI parsing in `config.rs` |
| `toml` | `config/` documents |
| `thiserror` | typed error enums |
| `anyhow` | `main()` error handling |
| `uuid` | event and order ids |

**Two known follow-ups:**

- **`time` vs `chrono`.** Both are declared. `time` is required by SS-6;
  `chrono` is what the existing domain types use. Consolidating onto one is a
  follow-up, not scaffolding.
- **`sqlx` is declared but not yet wired.** It is in the SS-6 core set, but
  connecting the SQLite pool to `persistence::AuditWriter` belongs to the
  persistence story. Check `cargo tree -i sqlx` before removing it.

Optional dependencies named in SS-6 — `DashMap`, `proptest`, metrics exporters —
are deliberately **not** here; each is added by the story that needs it.

## Latency instrumentation (spec §9)

`telemetry::metrics::LatencyTracker` records the four application-side segments
of each event (feed → rules, rules → submit, submit → ack, ack → fill) and
reports nearest-rank P50/P95/P99. Incomplete events are excluded rather than
counted as zero, and the tracker is a bounded ring buffer so a long session
cannot grow it.

Durations always use `clock::Mono` (backed by `std::time::Instant`). Wall-clock
timestamps are for records, never for measurement.

## Safety gates on the order path

An order must clear, in order: `strategy::Evaluator` → `risk::RiskLimits`
(size and notional) → `risk::PreTradePolicy` (spread, quote staleness) →
`execution::OrderManager` → `execution::idempotency` (a retry cannot double-fill)
→ `risk::CircuitBreaker` (three consecutive venue failures open a 60-second stop).

## Tests

Unit tests live next to the code they cover. Integration tests are in `tests/`:

| File | What it guards |
|---|---|
| `strategy_replay.rs` | Replays `data/fixtures/strategy_replay.jsonl` and asserts a mix of BUY / NO-BUY, determinism, and that an open position blocks every event. |
| `order_state_machine.rs` | Legal order transitions, and that a retried submission cannot double-fill. |
| `risk_limits.rs` | Every hard cap, pre-trade rejection, and the circuit breaker trip/recover cycle. |
| `broker_paper.rs` | The full paper path: quote → order → position, with deterministic fills. |

## Status against SS-6

SS-6 asks for the repo skeleton, the pinned toolchain, the §11 layout, the core
dependency set, a README and a `.gitignore`. This tree delivers all of those.
What it deliberately does **not** deliver, because later epics own them:

- Feed implementations (news parsing, WebSocket capture) — `feeds/*` holds the
  traits and stubs only.
- Broker adapters for a real provider — `execution/broker_adapter.rs` holds the
  seam only.
- The audit-store pool wiring — `persistence/writer.rs` holds the interface and
  an in-memory implementation only.