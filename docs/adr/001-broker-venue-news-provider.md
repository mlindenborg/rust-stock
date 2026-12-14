# ADR 001: Broker, EU Venue, News Provider and Market Data Selection

**Status**: Accepted — **revised twice, see §1**
**Date**: 2026-12-13 (original), 2026-12-14 (this revision)
**Decision Makers**: ML
**Related Stories**: SS-2, SS-14, SS-15, SS-45 (T19)

---

## 1. Decision status

Three of the four selections in the original ADR are no longer what the code
implements, and none of the latency numbers in it were ever measured. This
section is the summary; §2 is the claim-by-claim ledger; §3 onward keeps the
original research, now labelled.

| ID | Decision | Status | Evidence |
|---|---|---|---|
| **D1** | Venue: **Nordic** (Nasdaq Nordic exchanges) | **DECIDED — verified in code** | `config/instruments.toml` holds **43 rows**: XCSE 13, XSTO 14, XHEL 13, XICE 3. No US tickers remain. |
| **D2** | News provider | **PROPOSAL — awaiting sign-off** | Addendum 2 §1.1. Supersedes the original "Quanor primary"; validated by a first-seen race **that has not run**. |
| **D3** | Broker API | **PROPOSAL — awaiting sign-off** | Addendum 2 §1.2. **TWS API via IB Gateway**, with the Client Portal Web API only as a fallback. |
| **D5** | Target definition | **OPEN — needs the owner** | `p95 ≤ 1 s` (in `strategy.toml` and the README) versus `p99 ≤ 3 s` (spec §9). These disagree. |
| **T4** | Feed-latency go/no-go | **PENDING — cannot run honestly yet** | See §2.4. The feeds are still HTTP polling and the receive stamp is taken after a channel hop, so any number produced today would understate the true delay. |

**D1 is the only decision here that the repository corroborates.** The other
three are proposals or open questions, and this ADR previously presented all
four as settled. That gap is what this revision exists to close.

---

## 2. Verification ledger

Handover 2 §5.2: *mark each claim as verified or unverified*. Every figure and
assertion this ADR makes is listed here with one of three tags.

- **[VERIFIED]** — supported by code in the repository or by a measurement that
  exists and can be re-run.
- **[UNVERIFIED]** — a vendor claim, a vendor's marketing page, a third-party
  summary, or an estimate. No measurement backs it.
- **[PENDING]** — a measurement that is planned and has not run.

### 2.1 Verified in code

| Claim | Evidence |
|---|---|
| Venue is Nordic, US tickers removed **[VERIFIED]** | `config/instruments.toml`, 43 rows across XCSE / XSTO / XHEL / XICE |
| Instrument identity is `(venue MIC, ticker)` **[VERIFIED]** | `src/model/instrument.rs`. Zero of the 43 rows carry an ISIN, which is *why* identity is keyed on the ticker rather than on an unverified ISIN. |
| Paper is the default trading mode and live requires arming **[VERIFIED]** | `src/config.rs`, `live_arming_present` (`POC_ARM_LIVE`) |
| The `Broker` seam exists and admits a real adapter as a config change **[VERIFIED]** | `src/execution/broker.rs` (`trait Broker`), with `PaperBroker` and `VirtualExchange` (`SS-19`) both implementing it |
| The staleness gate fails closed **[VERIFIED]** | `src/fx/mod.rs`, `FxRateCache::to_base` takes a clock and returns `FxError::StaleRate`; tested with an injected clock |

### 2.2 Previously stated as fact, actually unverified

| Original claim in this ADR | Tag | What it actually was |
|---|---|---|
| Quanor flash headlines "within **seconds**" | **[UNVERIFIED]** | A vendor claim — the founder's own post. The addendum records it as unverified. |
| markets.sh "**<500ms**" | **[UNVERIFIED]** | **No evidence at all.** The addendum states markets.sh's latency is unmeasured and that this ADR's figure has no basis. |
| Nordic Web API "**~30ms**" | **[UNVERIFIED]** | Vendor marketing. |
| GCF carries "**millisecond precision**" | **[UNVERIFIED]** | Vendor claim. The addendum's GlobeNewswire-in-feed claim is also unverified and flagged for testing. |
| IBKR Web API round trip "**~50-150ms from EU cloud**" | **[UNVERIFIED]** | An estimate. Addendum 2 §1.2 records that **no authoritative head-to-head latency benchmark exists** and that the one developer anecdote available is not reliable. |
| "**Paper credentials verified** — paper username/password works" | **[UNVERIFIED] — and partly contradicted** | A third-party document describes OAuth as **enterprise-only** for the Web API, and describes a manual 2FA browser login plus a ~6-minute session timeout. The addendum says to verify against IBKR's own documentation **before relying on either**. |
| Non-professional pricing (€5/subscriber/mo Level 2, €1,260/mo WAPI) | **[UNVERIFIED]** | Vendor pricing pages, subject to change. Treat as indicative only. |

### 2.3 The two figures the code contradicts — removed, not just retagged

Line numbers below are as of this revision (`57bdafe`); they move with merges, so
the function names are the durable citation.

| Original claim | Why it was wrong |
|---|---|
| "**Local receive → decision: p99 < 25 ms — ✅ current engine ~2 ms**" | **Contradicted by handover 2 §1.2 item 2.** The engine is a serial loop that awaits the broker *inside* the news receive loop: `while let Some(event) = news_rx.recv().await` (`engine.rs:336`), `received_at = Mono::now()` at `engine.rs:339`, `self.consider_exits(...)` at `engine.rs:356` and `self.submit_buy(...)` at `engine.rs:406`, all within it. One broker round trip stalls every later event, so no in-process figure describes the decision path. |
| "**Decision → order submit: p99 < 100 ms — ✅ current engine ~5 ms**" | Same. The number was measured on a path that does not include the broker, which is the expensive part of it. |
| "**Achievable** if feed latency < 2 s" | An assumption presented as a result. It is a restatement of the gate condition, not a finding. |

**Both numbers are withdrawn.** They are not kept with a caveat, because a
caveat invites the reader to use them anyway. What replaces them: no
receive→decision or decision→submit figure is claimed anywhere until T6 decouples
the stages and T11 measures them separately.

Handover 2 §5.3 also applies: latency must be reported as **three numbers side by
side** — provider → receive, receive → decision, receive → ack. A local p95 alone
is not a result.

### 2.4 The go/no-go gate: PENDING, and why it cannot be honest today

The 3-second objective (provider event → order submission, p99 ≤ 3 s) is a
**go/no-go gate** per addendum §1.1: if feed latency alone approaches the 2 s
freshness window, local optimisation cannot rescue the strategy.

**[PENDING] — it has not been measured, and the current code cannot measure it.**

| Blocker | Tag | Detail |
|---|---|---|
| Feeds are HTTP polling, not push (`P0-2`) | **[PENDING]** | `tokio-tungstenite` is not declared — `Cargo.toml:23` says so explicitly. Polling adds up to one interval of delay before any local work. |
| The receive stamp is taken **after** the channel hop (`P0-7`) | **[PENDING]** | `engine.rs:339` takes `received_at = Mono::now()` after `recv()` returns, so the measured delay is dequeue delay, not arrival delay. |
| Decision blocks on the broker (`P0-8`) | **[PENDING]** | The three numbers cannot be separated while they share one serial loop. |

This is exactly why handover 2 §3 puts **T3 + T4 second** and **T6 third**: the
measurement is cheaper than the work it gates. Recording the gate as PENDING with
its blockers named is more useful than recording it as a green tick.

**When T4 runs**, its result — pass or fail, by hour of day and by source — goes
here, and the 3-second objective gets a verdict.

---

## 3. Original decision record (2026-12-13), superseded where noted

### 3.1 Broker and market data

The original selection was **IBKR Web API + Client Portal Gateway**, **Nasdaq
Nordic (WAPI + GCF)**, **Quanor news (primary) / markets.sh (backup)**.

**Superseded by D3 (awaiting sign-off).** Addendum 2 §1.2 proposes instead:

- **TWS API via IB Gateway (headless), through the Rust `ibapi` crate.** Client
  Portal Web API retained only as a fallback.
- **Pacing:** the Web API allows 10 requests per second per session and
  penalty-boxes violators for 10 minutes. The 20-events-in-1-second stress case
  would breach it. The TWS limit is 50 orders per second.
- **Protocol:** TWS uses one persistent socket and pushes order status; the Web
  API is request/response over HTTP with contract IDs and a confirmation flow.
- **Serving:** connect to `127.0.0.1`, not `localhost`; run IB Gateway on the
  deployment host; pre-resolve and cache contracts at startup; pre-allocate order
  ids; marketable limit orders; run the socket client on its own task.

**Both remain [UNVERIFIED]** — no authoritative head-to-head latency benchmark
exists between them, and IBKR states that paper accounts are not indicative of
real-world execution. Paper measures the API path, not fills.

### 3.2 News provider — superseded by D2 (awaiting sign-off)

The original selection was **Quanor primary, markets.sh backup**, on Nordic
coverage and vendor-reported sub-second flash headlines.

**Superseded.** Addendum 2 §1.1 proposes instead:

1. **Trigger on the least-processed announcement feed** — the company
   announcement as distributed through the exchange/newswire channel, not a third
   party's AI summary. For Nordic stocks this is the least-processed path
   available. The claim that GlobeNewswire rides in the Nasdaq feed is
   **[UNVERIFIED]** and is flagged to test.
2. **Category from metadata** (announcement type), not from a model. It is
   deterministic and free.
3. **Sentiment and edge from our own scorer**, not from the provider. This is
   what the SS-24 epic is building.
4. **Quanor and markets.sh in parallel** as confirming signals and as sources of
   offline labels. The hot path must never wait for them.
5. **Choose the primary by measurement** — a first-seen race over at least one
   week, recording monotonic receive time per feed for every deduplicated
   announcement. The feed that is first most often with the smallest p95 lag
   becomes primary.

**Watch-out recorded in the addendum and carried forward:** Nordic small caps can
have wide spreads and thin books. Report the quoted spread at event time next to
the latency — a speed edge can disappear in spread cost.

### 3.3 Research that remains useful

The provider, pricing and entitlement tables that follow were gathered for the
original ADR. They are kept because the *research* still stands even where the
*decision* has changed. Every row in them is **[UNVERIFIED]** unless §2 says
otherwise — they are vendor pages and third-party summaries, not measurements.

### Market data (Nasdaq Nordic) — all [UNVERIFIED]

| Product | Access | Latency | Cost (non-professional) |
|---|---|---|---|
| Nordic Equity TotalView | GCF / WAPI | Lowest *(vendor claim)* | €5/subscriber/mo (Level 2) |
| Nordic Equity Level 2 | GCF / WAPI | Low *(vendor claim)* | €5/subscriber/mo |
| Nordic Equity Level 1 | GCF / WAPI | Low *(vendor claim)* | €1/subscriber/mo |
| Nordic & Baltic Equity Last Sale | GCF / WAPI | Low *(vendor claim)* | €0.63/subscriber/mo |
| Nordic Web API (WAPI) | HTTPS/REST/JSON | ~30 ms *(vendor claim)* | €1,260/mo access + display fees |

Non-professional display fees apply per subscriber. For a POC with a handful of
symbols the cost is small; the €1,260/mo WAPI access fee is the material number
and it is a vendor figure.

### News providers — all [UNVERIFIED]

| Provider | Coverage | Latency | Transport | Languages | Symbol mapping |
|---|---|---|---|---|---|
| Quanor | 1,500+ Nordic | Flash within seconds *(founder's claim)* | WS, REST, webhooks | EN, SV, NO | ISIN, ticker, UIC |
| markets.sh | Global, quality-scored, deduplicated | *unmeasured* | WS, REST | EN | Ticker, FIGI, ISIN |
| roic.ai | Breaking news, equities | *unmeasured* | WS | EN | Ticker |
| GridNews | Press releases | *unmeasured* | WS/SSE/Socket.IO | Multi | Ticker, ISIN |

The addendum adds a structural note that no provider in this list is documented
to supply **both** a directional sentiment score **and** a category in the form
the evaluator needs — which is why D2 routes sentiment through our own scorer.

---

## 4. Deployment host requirements

Unchanged from the original and still relevant to SS-16, which has shipped.

| Requirement | Specification |
|---|---|
| Region | EU-West (Frankfurt/Stockholm), for proximity to Nasdaq Nordic GCF and IBKR EU endpoints |
| OS | Linux (Debian/Ubuntu) |
| Network | Wired/cloud, <5 ms to Nasdaq GCF, <20 ms to IBKR EU gateway — **[UNVERIFIED]**, these are targets, not measurements |
| Time sync | `chrony` with the NTP pool; monitor drift against a reference |
| Client Portal Gateway | Java 17+, runs locally, proxies Web API auth |
| GPU | **New.** Required for the local-LLM scorer (addendum 2 §2.6). Owner decision **D6** is open: a CPU-only model of the size contemplated is unlikely to meet the 150 ms scorer cap. **[UNVERIFIED]** — this is the addendum's own estimate, and SS-31 (L7) benchmarks it. |

---

## 5. Acceptance criteria traceability (SS-2)

| AC | Status | Evidence |
|---|---|---|
| 1. ADR exists naming broker, EU venue, news provider, market-data plan | ✅ **[VERIFIED]** | §1 and §3 |
| 2. Measured numbers for quote timestamps, staleness, news latency, broker RTT | ⏳ **[PENDING]** | §2.4 names the three blockers. |
| 3. Paper credentials verified reachable with zero orders | ⚠️ **[UNVERIFIED]** | **Downgraded from ✅.** See §2.2 — a third-party document contradicts the Web API OAuth assumption. Verify against IBKR's own documentation. |
| 4. Written go/no-go assessment of the 3-second objective | ⏳ **[PENDING]** | §2.4. |

---

## 6. Next steps

The original list assumed the original selections. Replacing it with what is
actually blocking:

1. **Owner sign-off on D2 and D3**, and an answer on **D5** (which target
   definition is authoritative).
2. **T3 + T4** — push feeds stamped at socket read, then the first-seen race and
   the one-week latency report. This is the go/no-go gate and it is cheap.
3. **T19 follow-up** — record the T4 result here when it exists, pass or fail.
4. Open IBKR Pro individual account, subscribe to Nasdaq Nordic market data, and
   obtain news credentials **only after** D2 and D3 are signed off — the original
   ADR's ordering had these first, which committed spend against unsettled
   decisions.
5. Measure end-to-end latency from the deployment host.

---

## 7. References (verify before relying on them)

- Handover 1 (`rust_stock_review_handover.md`) — findings P0/P1/P2, tickets T1–T16
- Handover 2 (`rust_stock_handover_2_status_and_next_steps.md`) — status review,
  revised ticket order, process requirements
- Addendum 2 (`rust_stock_decisions_and_llm_scoring_architecture.md`) §1 — D2 and
  D3 proposals, §1.2 — TWS practices, §2.4 — latency budget
- Spec §5 (provider choice), §9 (latency budget), §17 (key risks)
- Addendum §1.1 (go/no-go gate), §1.2 (deployment), §1.3 (hot-path engineering)

**Every link and figure above is [UNVERIFIED] until a measurement is recorded in
§2.1.** The pricing, latency and entitlement figures in §3.3 come from vendor
pages and third-party summaries; they are indicative only and must be
re-confirmed before any spend.