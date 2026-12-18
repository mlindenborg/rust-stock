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

## Inspect a briefing

The scoring architecture is built on a belief that is easy to state and hard to
verify: **every number a decision rests on is computed by code, never by a
model, and every statistic carries its sample size.** `--briefing` renders the
briefing so you can check that claim rather than take it on trust.

```bash
# Both instruments in the committed history fixture, as of now.
cargo run --release -- --briefing data/fixtures/briefings/history_novo_b.jsonl \
  --as-of 2026-12-14T06:00:00Z

# One instrument.
cargo run --release -- --briefing data/fixtures/briefings/history_novo_b.jsonl \
  --as-of 2026-12-14T06:00:00Z --briefing-instrument XCSE.NOVO-B
```

It runs offline: no engine, no feeds, no broker, no orders. `--as-of` is the
point — the briefing shown is the one that **existed at that instant**, not the
one that exists now. Change the instant and the briefing changes with it:

```bash
# Two days earlier. Six earnings observations instead of twelve, no quoted
# spread yet (the fixture's first quote is stamped 2026-12-13T15:30), and 48
# days to earnings instead of 41.
cargo run --release -- --briefing data/fixtures/briefings/history_novo_b.jsonl \
  --as-of 2026-12-07T00:00:00Z
```

What the render makes visible, and why each part is there:

- **`FACTS (computed by code, not by a model)`** — ATR, spread, ADV and the two
  tiers. The label is in the output, not a comment, because the distinction is
  the thing a reader needs.
- **`n=` on every reaction entry, with `LOW CONFIDENCE` when `n < 30`** — a
  percentile built from two observations is flagged, never hidden.
- **`PROVENANCE`** — which model wrote the text, which prompt version, and which
  code version computed the numbers. `--briefing` renders `NOT-AVAILABLE: L4 owns
  the text-crunch pipeline` for the text fields, because nothing fills them yet.
  An empty text block must not read as "a model wrote nothing".
- A **version seal** per briefing, derived from the content that matters rather
  than read from a stored field, so it cannot go stale.

The committed fixture carries two instruments on purpose: a liquid large cap and
a thin small cap. The small cap's reaction history is below the confidence
threshold, so the low-confidence path is exercised by a real render rather than
only described.

**Text fields are empty until L4 lands.** This is a viewer, not a generator — it
displays what the pipeline stored. The offline crunch pipeline that writes
`business_summary`, `recent_events`, `known_risks` and `guidance_state` is
[SS-28](https://pintle.atlassian.net/browse/SS-28), blocked on owner decision D7.

### What a healthy run shows

The decision, order and position lines are deterministic and are what a
regression would trip:

| Scenario | Decisions | Orders | Positions open |
|---|---|---|---|
| `demo_up_five.jsonl` | 2 BUY, 1 NO-BUY (`SENTIMENT_TOO_WEAK`) | 1 | 1 |
| `demo_down_five.jsonl` | 2 BUY, 1 NO-BUY (`SENTIMENT_TOO_WEAK`) | 1 | 1 |
| `demo_halt.jsonl` | 1 BUY | 1 | 1 |

`demo_up_five` and `demo_down_five` each show **one** order, not two, because
SS-22 added the risk governor: `config/risk.toml` allows a single concurrent
position, so the second qualifying signal is refused with `MAX_POSITIONS`. Before
SS-22 that signal opened a position and silently *replaced* the first one, which
dropped it without ever being sold — the exact multi-symbol breach SS-22 exists
to prove cannot happen. The refusal is logged with its reason rather than
swallowed.

The latency line is **not** expected to be reproducible — it measures this
machine, and a fresh long always starts negative because the venue already
charged the spread and slippage on entry. Treat the decision, order and
position counts as the assertion, and the latency numbers as indicative.

`POC__ENABLE_VIRTUAL_EXCHANGE=true` swaps the simulator in for paper; the
separator is `__`, and the trailing space in a shell `set` is a parsing error.
The simulator's seeded price is the scenario's own, and `min_price` /
`min_avg_daily_volume` stay unset (0.0) until the risk story reads them.

The report also carries a **competing signals** section (SS-22): a signal the
risk governor refused, with the code and the detail. A burst in which one signal
is taken and the rest refused is only useful if the operator can see which was
taken and why the others were not.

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

Configuration comes from `config/strategy.toml`, `config/risk.toml`,
`config/instruments.toml` and `config/sources.toml`, then environment variables
prefixed with `POC_` (using `__` as the section separator, e.g.
`POC_RISK__MAX_SHARES=50`).

## Repository layout (spec §11)

```text
rust-stock/
├── Cargo.toml, Cargo.lock, rust-toolchain.toml
├── .env.example, .gitignore
├── README.md
├── config/            strategy.toml, risk.toml, instruments.toml,
│                     sources.toml (document source registry)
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
    ├── sources/       terms, registry, validation (SS-65 document sources)
    ├── execution/     broker, broker_adapter, order_manager, idempotency
    ├── positions/     state_machine, exit_manager
    ├── persistence/   writer, schema
    ├── telemetry/     metrics, tracing
    ├── view/          the read-only live view page (SS-39)
    └── engine.rs      the event loop that orders the layers
```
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
| D7 | `ScoringStage` scores one event at a time | SS-25 lands the queue, the per-event deadline and the fail-closed path — the seam — but one worker means a slow inference still delays the event behind it in the queue. Per-ticker isolation is SS-22's (20+ simultaneous events) job. SS-71 wired the stage into `Engine::run`: the engine starts one per run, submits a `ScoreRequest` for every event the gates passed, and turns a timeout or an error into a NO-BUY. The queue's decoupling still buys nothing while the engine awaits the answer, which is the part SS-22 needs. |
| D8 | `RulesScorer` reports `p_edge` 0/1, `expected_net_bps` 0 and `event_type: Other` | It reports the deterministic gates' verdict, not a probability or a forecast, and it does not classify event types — telling a guidance cut from a guidance raise is what the learned backends are for. Inventing any of the three here would turn a threshold into a return estimate. |
| D9 | The briefing viewer renders **no text** fields | `src/briefing/view.rs` (SS-42) displays `BriefingText` and its `source_doc_ids` when they exist, but nothing fills them yet: that is L4's offline crunch pipeline, which is blocked on owner decision D7. The viewer labels the gap `NOT-AVAILABLE: L4 owns the text-crunch pipeline` in the provenance block rather than rendering an empty field as if a model had written it. |
| D10 | `--briefing` is a CLI flag, not a web page | W6 renders briefings from a committed JSONL history fixture, offline. The web surface is W1–W3, which need T6 (decision decoupled from execution) and T11 (metrics rewrite) first. Same rendering code serves both; only the transport differs. |
| D11 | The risk governor's limits are not spec numbers | Addendum §3.4 asks for a governor owning buying power, exposure, positions/day and daily loss but records no values for them, so `[risk_governor]` in `config/risk.toml` holds numbers chosen to make the SS-22 stress scenario assertable, not a real risk appetite. `max_positions` is **not** duplicated there — it stays in `[risk]` and the governor reads it from there. |
| D12 | `submit_buy` keeps its reservation on a transport failure | A timeout leaves it unknown whether the venue took the order, so releasing the capital could let a second order believe it is free. A temporarily-committed balance is the safer failure. |
| D13 | The event publisher is wired for decisions, not for orders | SS-37 (W1) builds `src/publish/` — the bounded drop-oldest channel, the `EngineEvent` envelope and the drop counter — and SS-37's acceptance criteria are all about that machinery, so they are met and tested. SS-71 wired the publisher into the engine: one `scored_decision` event per event that reached the scorer, carrying the score and the per-event decision time. **Order and fill events are still not published.** They are produced on the execution task's ack path, and wiring those is the remaining half of this deviation: a reader attached today sees decisions and no orders, which is the honest state rather than an order event nobody emits. |
| D14 | The live view's stream is not live yet | SS-39 (W3) serves the page and its `/events` stream, and `--serve-view` seeds the stream with the demo session's rows so a human opening it sees a real session rather than an empty table. Those rows carry `Uuid::nil()` because `SessionReport` keeps no event ids — the page is not claiming a correlation with the audit trail that does not exist. The connection is genuinely live (an event published after the server starts reaches a connected tab within a second, which is AC1 and is tested over a socket), but the only source is the run that just finished: the engine publishes decisions now (SS-71) and this page is still seeded from the session report, not from that channel (D13). Two further limits: the rows are published into the ring before any tab has subscribed, so the page's drop counter is fixed at zero rather than reporting five "drops" no reader ever experienced; and the event rows are rendered server-side from the session report, which marks positions to the bid but does not record an event's own provider timestamp, so provider → receive stays a labelled gap. |
| D15 | The company page's events section has no headline, score or decision time | SS-68 renders every section the ticket asks for, and three of the six fields in the events section have no source on this path. `Engine::run`'s audit trail is not reachable from the page path (`run_serve_view` goes through `sim::run_scenario`, which does not return the engine), and `SessionReport`'s `DecisionLine` carries a reason code and detail and nothing else — no headline, no score, no per-event decision time. Rather than deriving a headline from the detail string, which is prose the evaluator wrote, the section says so explicitly. Reaching the audit trail from `--serve-view` means either changing `run_scenario`'s return type or re-implementing the scenario drive, and both are outside this story. |
| D16 | The briefing store is not reachable from `--serve-view` either | The briefing section of the company page renders from pre-rendered HTML the caller supplies, because the only briefing store in the binary is built and consumed inside the same function that would have to hand it over. SS-68's page is therefore driven from the session report and the config, and its briefing section shows the explicit `NOT-AVAILABLE` state until a caller can pass a real briefing through. This is the same shape as D15 and is filed separately because it is a different missing path: the store exists, the wiring does not. |
| D15 | No stop-loss or take-profit level is configured | SS-50 wired the price rules that `ExitManager` already had and nothing could reach, because a quote-driven trigger is one of its acceptance criteria. The *levels* are not set: the governing documents specify a maximum *holding* target and nothing about a stop or a target, so inventing one would be inventing a policy the owner never set. `RiskConfig::stop_loss_pct` and `take_profit_pct` both default to `None`, which is asserted by a test, so the shipped behaviour is unchanged — a position is still only ever closed by its deadline. `labels/builder.rs`'s `stop_loss_bps` is a *labelling* assumption for training data, not a trading rule, and is not read here. |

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

## Exits: three triggers, not one (T7, SS-50)

A position used to be closed only when news arrived **for its symbol**. With no
further news nothing re-examined it, so the five-minute holding target was a rule
nothing ever reached — the rule existed and was unit-tested, but the only caller
of `consider_exits` sat inside `while let Some(event) = news_rx.recv().await`.
Handover 2 item 1.2-1 (P0-10) flagged exactly this, and the tests could not see
it because they call `consider_exits` directly.

The run loop is now a `select!` over three sources, and each one is a trigger:

| Trigger | What it does |
|---|---|
| News | The original driver. Also sweeps every position, so exits still run before entries (SS-22). |
| A quote | Price rules are re-evaluated the moment a new quote lands, rather than waiting for the next headline. |
| A deadline | Every open position's `entry_time + max_holding`, waited on rather than polled. |

**The deadline structure is a min-heap** (`positions::deadline`), so the loop
waits on the *nearest* deadline rather than walking every position each
iteration. The clock is injected (`positions::exit_clock`) and is
**monotonic-derived** by default — `Utc::now()` is never read on this path, so a
corrected host clock cannot move a deadline the engine has already waited on.
`Engine::with_exit_clock` is the seam; `ManualExitClock` is the test clock that
makes it real.

The loop also **never parks while something is actionable**, and it stops when
both feeds are exhausted: a deadline is only worth waiting for while a price
still exists to act on.

Three things were found by running this rather than by reading it, and all three
are covered by tests now:

1. **A closed mpsc channel answers `recv()` immediately, forever.** In a
   `select!` that branch is permanently ready, so it busy-loops and starves the
   deadline timer — the original bug, reintroduced by the fix. The news arm is
   guarded with `if !news_exhausted`.
2. **`is_over_holding_target` used `>` rather than `>=`.** The deadline structure
   wakes at *exactly* the target, so with `>` that instant is not over target,
   `should_exit` returns `None`, and the engine retries a deadline it has already
   reached — forever. Nothing caught it before because every existing test used
   ages comfortably inside or outside the target, never the boundary.
3. **A deadline the sweep could not satisfy would be re-waited forever.** An
   overdue deadline whose exit cannot be submitted is now dropped with an error
   log, which is what turns a silent infinite retry into a visible flag.

## Safety gates on the order path

An order must clear, in order: the universe allowlist (`UniverseStatus::Allowed`,
or nothing else runs) → `strategy::Evaluator` → `scoring::ScoringStage` (SS-71:
only for an event the evaluator passed, and a timeout or an error is a NO-BUY
rather than a trade) → `risk::Limits` (size and notional) →
`risk::PreTradePolicy` (spread, quote staleness) → `execution::OrderManager` →
`execution::idempotency` (a retry cannot double-fill) → `risk::CircuitBreaker`
(three consecutive venue failures open a 60-second stop).

The scorer's position in that order is the invariant, not an implementation
detail: it can confirm or veto a trade that already passed the gates, and it can
never create one. A backend that stops producing scores makes the engine trade
nothing rather than trade blind.

## Access control and safety review

W7 is a review story with teeth: the tests are the deliverable, so a checklist without a test that fails when the rule is broken is the thing handover 2 §5.1 calls out. `tests/access_review.rs` is that test.

Three rules are enforced, not merely documented:

1. **Bind to loopback or an explicit VPN range only.** `bind_is_permitted` is the single decision: loopback always passes, a non-loopback address passes only inside a configured CIDR range, and anything else — public, unspecified, malformed — is refused. An unpinned bind on a trading system is the difference between a demo and an incident.
2. **Sandbox injection is the only write action.** `ALLOWED_WRITE_ROUTES` names the one route permitted to place or cancel an order. When W4 lands the injector it registers there; a write path implemented but not declared fails the build.
3. **No secret reaches a response.** `SECRET_FIELD_NAMES` is the field-name needle list, checked against every render surface: the briefing prefix, its JSON, its human view, and an end-to-end session report.

Note what is *not* asserted: there is no router table to walk, because W3/W4 are unbuilt. So rule 2 is structural — an allowlist plus the enforcement that a route not on it fails the build — rather than an assertion over routes that do not exist, which would pass by vacuity.

One needle is deliberately absent, and the omission is load-bearing. A bare `token` needle fails every briefing render, because a render prints `~N tokens` for its prompt budget — a size, not a credential. The credential forms (`access_token`, `refresh_token`, `auth_token`) still match, so the rule keeps its teeth without asserting nothing.

## Metrics endpoint

The registry already rendered Prometheus text; this exposes it over HTTP.

```bash
# Run a demo session, then serve its metrics until Ctrl-C.
cargo run --release -- --serve-metrics 127.0.0.1:9090

# Or serve for a fixed window, which is what a scripted check wants.
cargo run --release -- --serve-metrics 127.0.0.1:9090 --serve-duration-secs 30

# Scrape it.
curl http://127.0.0.1:9090/metrics
```

Two routes, no others: `/metrics` and `/healthz`. A `Prometheus` data source
pointing at that URL, plus the committed dashboard in `grafana/`, is the whole
observability surface.

**It is a session snapshot, not a live feed.** The demo session runs first and
its numbers are folded into a registry the endpoint serves afterwards. The
engine's own `MetricRegistry` is private with no accessor, so publishing into it
mid-run means changing the engine's field type — a change to `src/engine.rs`,
tracked separately and not claimed here. `decisions_total`, `orders_total`,
`open_positions` and the session's latency percentiles are real figures from the
run, so a scrape is not empty.

**Write actions: none.** Only `GET` is answered; a `POST` gets a `400` rather
than being treated as a scrape. The endpoint binds loopback or a private network
only, and refuses a public bind unless it is explicitly allowed. W7 owns the
access-control review.

**No web dependency.** The transport is a hand-rolled HTTP/1.1 server on tokio's
`TcpListener` — one route serving one file did not justify `axum` and its
transitive surface. Prometheus's scraper speaks a small, stable subset of
HTTP/1.1 and that subset is what is implemented.

A test guards the dashboard: every panel's PromQL must resolve to a metric this
build emits, and the dashboard may not contain a write action. The first of
those caught a live bug — the help-text table was misaligned by one, so a scrape
described `realized_pnl_net` as "Feed reconnects". Nothing failed at the time:
the two tables were the same length, so the existing length check passed.

## The event publisher (W1, SS-37)

Spec §14 asks for a dashboard or a report. What exists here is the first half of
one: the engine-side channel a UI would read, with no UI attached yet (see D13).
The engine publishes into it from SS-71 on.

```rust
let publisher = EventPublisher::with_capacity(1024); // DEFAULT_CAPACITY
let mut ui = publisher.subscribe(); // each subscriber gets its own cursor

// Never awaited, never blocking. A slow reader cannot slow a decision.
publisher.publish(EngineEvent::scored_decision(
    "NOVO-B", event_id, "SIGNAL_OK", "sentiment POSITIVE", true,
    Some("Novo beats".into()),
    Some(score),   // the Score the backend produced, or None
    1_234,         // this event's measured receive-to-decision time, in µs
));

while let Ok(event) = ui.recv().await { /* render a row */ }
```

Three properties, each of which had to be built rather than configured:

**Bounded, drop-oldest.** `publish` on a full ring overwrites the oldest event
and returns immediately. There is no path where a burst makes the caller wait.

**Drops are counted, not silent.** This is the interesting one.
`tokio::sync::broadcast`'s `send` returns `Ok` while silently overwriting the
oldest slot — it only returns `Err` when there are *no* receivers. So a counter
built on `send`'s result reports zero drops for a subscriber that missed every
event, which is the exact failure W1 exists to prevent. The publisher therefore
keeps its own monotonic write position and each `Subscriber` keeps its read
position, and `publish` charges each reader exactly the number of events tokio
has overwritten on its behalf. `tests/event_publisher.rs` cross-checks the total
against tokio's own `Lagged(n)` report, so two independent accounts of the same
loss must agree.

**No await on the publish path.** `publish` is a plain `&self` method: one
non-blocking ring write, two counter reads and a lock over a two-element vector.
A test cannot observe "does not await", so the AC is met structurally and the
module doc says so; what the tests *do* assert is that every publish into a full
ring with a stalled reader returns, and that the drop count is exact rather than
approximate.

## The read-only live view (W3, SS-39)

Spec §14 asks for a dashboard or a report. W2 (SS-38) serves the numbers; W3
serves the view that puts the three latencies beside the decisions and the
positions.

```bash
# Run the demo session, then serve the page until Ctrl-C.
cargo run --release -- --serve-view 127.0.0.1:8080

# Or for a fixed window, which is what a scripted check wants.
cargo run --release -- --serve-view 127.0.0.1:8080 --serve-duration-secs 60
```

Four routes, no others: `/`, `/events` (the stream), `/metrics` and `/healthz`.
A page reached at `/` renders the event stream, the positions marked to the bid,
both P&L figures, and the latency panel.

**Read-only, enforced by the server and not by the page.** There is no form,
button or write method in the page — `EventSource` can only issue GETs — and a
`POST` to any route is refused with a 400. The one write action in the whole
system is the sandbox injector (W4), which is a separate story on purpose.

**A slow tab cannot affect the engine.** The stream reads W1's bounded
drop-oldest broadcast, so a tab that stops reading is dropped by the publisher
and counted in the counter the page itself displays. Each tab gets its own
subscription, so one stalled tab neither starves nor advances another.

**Every BUY/NO-BUY row carries its reason code**, by construction rather than by
hope: a decision with no reason code is not rendered at all. It is dropped
server-side, so the row cannot reach a tab, and the same rule applies to the
stream. This is SS-20's rule applied to a second surface.

**The three latency numbers are shown as three numbers — one real, two named
gaps.** Only `receive → ack` is measured today: it is the session's end-to-end
total. `provider → receive` is not instrumented anywhere (T3 / SS-48), and
`receive → decision` exists only as a session total rather than per segment
(T6). Each gap renders as `NOT-AVAILABLE: <reason> · <owner>` rather than as a
zero, because a zero reads as "instant" and would be a lie. See D14.

## Company list and company pages (C1, SS-68)

Clicking a stock shows everything we know about it. Two routes on the same
hand-rolled server, both read-only:

```bash
# Run the demo session, then serve the pages until Ctrl-C.
cargo run --release -- --serve-view 127.0.0.1:8080

curl http://127.0.0.1:8080/companies
curl http://127.0.0.1:8080/company/XCSE.NOVO-B
```

`GET /companies` lists the 43 instruments with ticker, venue, name, currency,
briefing age, document count and time of the last event. `GET
/company/<venue>.<ticker>` renders six sections: identity, briefing,
documents, recent events and scores, position and realised P&L, and the
playground link.

**Four of the six sections carry real data; two are named gaps.** Identity
comes from `config/instruments.toml`; decisions, positions and realised P&L
come from the session report. Documents render `NOT-AVAILABLE: SS-66` because
the raw document archive is not built. The playground renders
`NOT-AVAILABLE: SS-41` because the playground is not built. Both say what is
missing and who owns it rather than going blank, because a blank reads as
"nothing to show" and a gap reads as "nothing can be shown yet".

**The events section shows decisions and reason codes, and says why it shows
nothing else.** `Engine::run`'s audit trail is not reachable from this path,
and the session report's `DecisionLine` carries a reason code and a detail
string and nothing else — no headline, no score, no per-event decision time.
The detail string is prose the evaluator wrote, so deriving a headline from it
would be inventing data. See D15.

**An unknown id is a 404, not a page rendering nothing.** A page that renders
for an instrument that does not exist would be a page showing nothing as
though it were something.

**Read-only, like every other page.** No form, no button, no script, no fetch.
`POST` is refused by the server for every route, asserted over a socket, so
the guarantee is the server's and not the page's. SS-43's route enumeration
still passes — adding routes did not disturb the ones beside them.

## The nightly ingestion (SS-67, ticket D1)

One command, no daemon:

```bash
# Fetch new documents, archive them, rebuild the briefings of the
# instruments that gained one, swap the snapshot.
cargo run --release -- --ingest

# Rebuild everything instead of only what is new (first run, or after a
# shape change).
cargo run --release -- --ingest --ingest-full

# Pretend it is a different instant, so the market-hours guard permits.
cargo run --release -- --ingest --ingest-now 2026-12-20T02:00:00Z
```

**Idempotent by construction.** The archive dedups on ingest, and the set of
instruments to rebuild is *derived* — "the ones that gained a document in this
run" — rather than remembered in a cursor. A second run with nothing new does
nothing and exits **zero**: an idle night is a healthy night, not a failure.

**The exit code is the contract.** Non-zero only when a step genuinely failed.
That is what `deploy/ingest-nightly.timer` and `ingest-preopen.timer` route to
`OnFailure=`, and what a cron mail reads. Both timers run the same command,
because the idempotence is what lets one entry point serve both.

**A failed run leaves the previous briefing generation live.** Nothing is
swapped unless the build succeeded outright, so the engine keeps scoring on
yesterday's data rather than stopping. Staleness is a separate, explicit
concern — SS-49 owns it.

**The GPU guard refuses rather than schedules.** The crunch will not start
inside the configured venue session, because the scorer shares this GPU. The
timer only decides when to try; the guard decides whether the try proceeds.

`--ingest-now` is not a debug knob. The guard makes the only runnable instant
one *outside* the session, so without an override the success path after the
guard could never be exercised on a machine that is awake during market hours —
which is every machine this will run on.

## The scoring playground (SS-41, ticket W5)

Type a prompt, get the score, the decision and the time it took.

```rust
let request = PlaygroundRequest {
    headline: "Novo Nordisk beats earnings expectations".into(),
    lead_text: "Raised full-year guidance.".into(),
    instrument: "XCSE.NOVO-B".into(),
    runs: 100,          // default; 1_000 is the ceiling
};

let result = playground::run_once(&scorer, &evaluator, &request, instrument, hash, config).await?;
let (stats, runs) = playground::run_n_times(&scorer, &evaluator, &request, instrument, hash, config).await?;

println!("{}", result.timing.total_ms());          // the sum of its parts
println!("{:?}", stats.histogram);                  // eight buckets over the range
```

**The playground runs the engine's own backend**, not a copy of it: the
`Scorer` and `StageConfig` are the values `Engine::run` builds from `[scorer]`,
so the timing reported is the timing the engine would see. That is AC2, and it
is asserted by a test that drives both paths and compares their totals — not by
a comment. Adding unmeasured work to the playground fails it.

**The gates run before the scorer**, exactly as the engine runs them (invariant
4). A playground that scored first and asked about gates afterwards would show
a decision the engine could never reach.

**Timing is three numbers, not one.** Queue-and-inference and decision are
measured separately, and the total is their sum — so a caller cannot be shown a
total its components do not add up to. The browser round trip is deliberately
excluded: a page that folded network time into the decision would be reporting
the network as part of it, which is the confusion this page exists to remove.

**One backend, and the page says so.** The side-by-side layout arrives when a
second backend exists; that is the ticket's own condition, not a shortcut.

## Audit and latency instrumentation

### What the audit store is, and is not

There are **two** writers behind the `AuditWriter` seam:

- `InMemoryAuditWriter` — a ring drained by a background thread. This is what
  the engine uses. A slow sink cannot slow the decision path, which is proven by
  a test that wedges the sink with a condvar and then times 1,000 `record` calls.
- `SqliteAuditWriter` — WAL-mode SQLite, in batches, on its own task
  (`src/persistence/sqlite_writer.rs`). Records survive a restart, proven by a
  test that commits, **aborts the task with no graceful shutdown**, and then
  reads the rows back through a fresh connection.

**The engine still uses the in-memory writer**, so the audit trail is lost when
the process exits. Wiring the durable one means changing the engine's audit
field type, which is a change to `src/engine.rs`; it is tracked separately and
not claimed here. Queue overflow is counted and exposed in both writers, and
SQLite insert failures get their own counter beside it — a constraint violation
is a lost audit row too, and the original code logged it and moved on.

### How latency percentiles are computed

`hdrhistogram`, one per pipeline segment plus one for the end-to-end total
(`src/telemetry/metrics.rs`). Two properties that matter:

- **Percentiles describe the whole session, not a recent window.** The previous
  design re-sorted a `Vec` on every query and described only the last N events,
  so a slow hour was forgotten as soon as the ring filled. A test asserts this
  directly and fails if the semantics are rolled back.
- **Each segment is reported on its own.** `segment_report()` returns p50/p95/p99
  per stage, so a slow broker cannot hide inside a healthy end-to-end total.
  This is the shape handover 2 §5.3 asks for.

Three segments are missing and the gaps are recorded rather than papered over:
`event_age` needs `t_provider`, which only exists once T3 stamps at socket read;
`scorer` had no source before SS-71 wired the scoring stage into the engine, and
that stage is not separately timed — the per-event decision time the engine now
publishes includes it; and the `SubmitToAck`/`AckToFill` pair stays unobserved in
paper mode, where fills are synchronous.

## Tests

Unit tests live next to the code they cover. Integration tests are in `tests/`:

| File | What it guards |
|---|---|
| `strategy_replay.rs` | Replays `data/fixtures/strategy_replay.jsonl` and asserts a mix of BUY / NO-BUY, determinism, and that an open position blocks every event. |
| `order_state_machine.rs` | Legal order transitions, and that a retried submission cannot double-fill. |
| `risk_limits.rs` | Every hard cap, pre-trade rejection, and the circuit breaker trip/recover cycle. |
| `broker_paper.rs` | The full paper path: quote → order → position, with deterministic fills. |

### The FX fixture bound

`config/fx.toml` carries observed-once **placeholder** rates. They are not a
live feed, and they are never refreshed, so `max_rate_age_secs` there is a
property of the fixture rather than of real FX data.

It is deliberately wide — 30 days — and `tests/instrument_identity.rs`
pins it inside a window of one week to one year. Leaving that window in either
direction fails the test on purpose:

- **Too tight**, the shipped config fails closed mid-review for a reason no
  reviewer can act on. That was the original defect: a 25-hour bound on a rate
  observed once, written alongside a test that passed `Utc::now()`, made
  `cargo test` red on the base branch from the day after it was committed.
- **Too loose**, and the staleness gate is switched off for the shipped config
  entirely, with nothing to notice.

The gate itself is tested in `src/fx/mod.rs` with a properly injected clock,
where a clock past the bound must fail closed. The real FX feed that lands with
SS-2 replaces this with minutes and deletes that test.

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
