# Rust Stock — News-Driven Trading POC

A small, measurable Rust application that captures news and quote streams,
evaluates a **deterministic** rule set on each qualifying event, and submits
**paper** orders with a five-minute maximum holding target.

Everything here follows the build specification in `rust_news_trading_poc_spec.md`.
The user stories live in Jira under epic
[SS-1](https://pintle.atlassian.net/browse/SS-1).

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