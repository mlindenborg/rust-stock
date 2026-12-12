# Addendum: Speed Optimization, Local Model Training, and Multi-Stock Scaling

**Companion to:** `rust_news_trading_poc_spec.md` and `virtual_stock_market_for_poc.md`
**Audience:** The agent/engineer implementing the POC
**Status:** Recommendations. Where this document conflicts with the base spec, it is flagged explicitly in section 0. Everything else extends the spec.

---

## 0. Reconciling the "local LLM" goal with the base spec

The base spec (§2, §3, §7, §19) forbids LLM inference in the critical path and requires deterministic, explainable decisions. The product goal is to use a local model to improve BUY / NO-BUY accuracy. Both hold if the model is split into two roles:

| Role | Where it runs | Model | Latency |
|---|---|---|---|
| **Teacher** (labeling, structured extraction, research) | Offline / overnight | Large LLM (local or otherwise) | Seconds to minutes, irrelevant |
| **Student** (live news classifier) | Hot path | Small distilled encoder, int8, ONNX | Target < 25 ms |
| **Decision layer** | Hot path | Calibrated logistic regression or gradient-boosted trees | < 1 ms |

**Rule:** A generative LLM never runs in the hot path. The hot path runs a small classifier whose outputs are structured features. A simple, inspectable model turns those features plus live market features into BUY / NO-BUY with reason codes (spec §7).

---

## 1. Speed optimization

### 1.1 Measure before optimizing

Provider delivery delay will likely exceed all local processing combined. Before any optimization work:

1. Run Phase 1 (feed capture, no orders) for at least one full week of market sessions.
2. Record `t_provider`, `t_receive` (wall clock), and monotonic timestamps per event, as in spec §16.
3. Report `news_event_age_ms` at p50/p95/p99 per source and per time of day (open, midday, close, pre-market, after-hours).

**Go/no-go gate:** If p50 feed delay already approaches or exceeds the strategy's freshness window (spec default: 2000 ms), local optimization cannot rescue the strategy. Escalate to the project owner rather than continuing to tune Rust code.

### 1.2 Deployment

- Run on a cloud VM in a region close to the broker's API endpoints (for Alpaca US, a US-East region). Do not benchmark from a Copenhagen workstation, because transatlantic RTT adds roughly 80–100 ms per request.
- Linux, wired/cloud network, `chrony` for time sync, and monitor clock drift.
- Pin the process to dedicated cores where the host allows it. Keep the hot-path task off cores shared with logging and the DB writer.
- Record RTT from the deployment host to the broker, the quote feed and the news feed as baseline metrics.

### 1.3 Hot-path engineering checklist

**Connections**
- [ ] WebSockets are connected and authenticated at startup, before the open.
- [ ] Broker HTTP client uses HTTP/2 with keep-alive and a connection pool. Send a cheap periodic request so the connection never idles out.
- [ ] No DNS lookup or TLS handshake can occur on the order path. Verify with a test that submits after a long idle period.

**Data structures**
- [ ] Intern tickers to a `u32` `InstrumentId` at startup. Hot-path lookups index into a `Vec`, not hash a `String`.
- [ ] Hold the overnight snapshot behind `arc_swap::ArcSwap`. Refreshes swap the pointer atomically, with no locks and no torn reads (spec §19.5).
- [ ] Keep the latest quote per instrument in a lock-free slot, written by the quote task and read by the decision task. Do not route quotes through queues on the hot path. Use a seqlock or atomics-based design. Benchmark it against a plain `RwLock<Vec<_>>` first and only adopt the exotic version if profiling justifies it, per spec §19.5.
- [ ] Preallocate, and avoid `String` allocation in the decision path.

**Parsing**
- [ ] Use serde with borrowed `&str` fields, or `simd-json`. Benchmark both against real provider payloads.
- [ ] Parse only the fields the strategy needs.

**Evaluation order (cheapest gate first)**
1. Instrument present in snapshot and eligible (flag check).
2. Event freshness (`now - t_provider`).
3. Dedup check.
4. Quote age.
5. Spread (bps).
6. Existing position / cooldown / risk-governor reservation.
7. Classifier inference.
8. Decision model.

Most events should be rejected before step 7. Record the reason code at the point of rejection.

**Execution**
- [ ] Prebuild order request templates, with only symbol, quantity, limit price and client order ID filled at submit time.
- [ ] Generate client order IDs without I/O (counter plus a process-start nonce, or a UUIDv7).
- [ ] Never await DB writes, logging flush or metrics export on the order path. Use bounded channels to a dedicated writer.

**Instrumentation**
- [ ] `hdrhistogram` for all latency metrics. `criterion` for micro-benchmarks of parse, lookup, inference and decision.
- [ ] A CI benchmark that fails the build if p99 for local receive → decision regresses beyond a configured threshold.

### 1.4 Inference speed targets

| Item | Target | Notes |
|---|---|---|
| Classifier inference (batch = 1) | p99 < 25 ms on CPU | Measure on the deployment host, not a dev laptop |
| Decision model | < 1 ms | Trees or logistic regression |
| Local receive → decision | p99 < 25 ms | Matches spec §14 |
| Local receive → order submitted | p99 < 100 ms | Matches spec §14 |

Inference configuration:
- Use ONNX Runtime from Rust (the `ort` crate), with int8 quantization.
- Encoder of roughly 30–120M parameters. Evaluate whether a smaller model loses accuracy.
- Input is the headline plus the first sentence, with fixed-length truncation and no dynamic shapes.
- Run warm-up inferences at startup. Fix thread counts explicitly. Benchmark 1 vs 2 vs 4 intra-op threads.
- Avoid putting a larger model in the path unless benchmarks on the deployment hardware prove the latency budget holds.

---

## 2. Training the local model

### 2.1 Pipeline overview

```
Historical news + quotes/bars ──► Point-in-time dataset
        │
        ├─► Teacher LLM (offline): structured extraction per article
        │        event_type, polarity, surprise, novelty,
        │        subject_vs_mention, confidence
        │
        ├─► Net-return label generator (simulated trade)
        │
        ├─► Distill teacher → small encoder (student classifier)
        │
        └─► Train decision model on [classifier outputs + overnight features + live features]
                 │
                 ├─► Walk-forward validation, calibration, threshold from replay P&L
                 ├─► Shadow mode in paper trading
                 └─► Promotion gate → hot path
```

### 2.2 Teacher stage: structured extraction

Run a large LLM overnight over historical (and each night's new) news. For each article, extract a fixed JSON schema:

```json
{
  "event_type": "earnings_beat | raised_guidance | regulatory_approval | ... | other",
  "polarity": -1.0,
  "surprise_magnitude": 0.0,
  "novelty": 0.0,
  "ticker_is_subject": true,
  "is_rumor_or_unconfirmed": false,
  "confidence": 0.0
}
```

Requirements:
- Constrain output with a JSON schema or grammar, and validate it.
- Version the prompt and the model. Store both alongside every label.
- Spot-check a sample by hand each run (for example 100 articles) and track agreement. If labels are noisy, the student inherits the noise.
- The teacher sees only information available at the article timestamp. No later price data, no follow-up articles.

### 2.3 Labels: train for the trade you will actually make

For each historical qualifying event, **simulate the real trade**:

1. Entry time = `t_event + measured_latency` (use the real p50/p95 from section 1.1, not zero).
2. Entry price = **ask** at entry time (marketable-limit buy per spec §8, including the configured limit offset and whether it would have filled).
3. Exit = the earlier of stop, take-profit, or the 5-minute deadline, at the **bid** at exit time.
4. Subtract commissions, fees, and a slippage estimate.
5. Label = net return in bps. Also store a binary label (`net_return > threshold`) and a "would not have filled" flag.

Do not label with close-to-close or midpoint returns. A model trained that way will look good in evaluation and lose money live.

### 2.4 Data requirements and constraints

- **Quote data quality is the binding constraint.** Alpaca's free tier uses IEX-only market data (see the second source file). That is thin, misrepresents spreads and fills for many tickers, and will produce noisy labels. Budget for a better historical source for *training*, even if paper trading uses IEX. Verify licensing for stored and derived data (spec §2.4).
- **Sample size is small.** A few hundred symbols with a handful of qualifying events per year gives thousands of labels at best. Therefore:
  - Prefer a small model, strong regularization and few features.
  - Do not fine-tune a large model end-to-end to output BUY / NO-BUY.
  - Report confidence intervals on every metric.
- **Point-in-time correctness is mandatory** (spec §19.6). Features, the fundamentals snapshot, symbol mappings and news timestamps must all be as of the simulated decision time. Reproduce the snapshot version that existed then.
- Keep raw data in an archive layer (spec §19.5). Training reads from versioned, immutable dataset snapshots.

### 2.5 Student stage: distillation

- Train a small encoder to reproduce the teacher's structured fields (multi-task: classification heads for event type and `ticker_is_subject`, regression heads for polarity, surprise and novelty).
- Evaluate against held-out teacher labels *and* a hand-labeled gold set.
- Export to ONNX, quantize to int8, and re-evaluate after quantization. Fail the build if agreement with the unquantized model drops below a set threshold.
- Run the latency benchmark from section 1.4 on the deployment host.

### 2.6 Decision model

Inputs:
- Classifier outputs (polarity, surprise, novelty, event type, subject flag, confidence).
- Overnight `CompanyIntelligence` features (ATR %, liquidity tier, historical reaction to this event type, sector).
- Live features at decision time: spread (bps), quote age, relative volume, price move since the news timestamp, time of day.

Model:
- Start with a regularized logistic regression, then gradient-boosted trees as a comparison. Keep whichever is simpler unless the gain is clear out of sample.
- Output a calibrated probability or expected net return, plus reason codes mapped from feature contributions.
- The hard gates in spec §7 remain separate and are applied first. The model can only *veto or confirm* a trade that already passed the gates. It cannot override a gate.

### 2.7 Validation protocol

- **Walk-forward splits only.** Train on the past, test on a later period. No random shuffling.
- **Purge and embargo.** Remove events from the same ticker, or within a set time window, across the train/test boundary. Remove syndicated duplicates of the same story from opposite sides of a split.
- **Metrics:** net P&L per trade, average net bps, hit rate, profit factor, max drawdown, worst losing streak, fill rate, and performance by regime (volatility, time of day, market cap tier). Accuracy and F1 are secondary.
- **Calibration:** isotonic or Platt scaling. Set the BUY threshold from the replay P&L curve on validation data, not at 0.5.
- **Baselines:** compare against (a) the pure rule engine from spec §7, (b) a "buy every qualifying event" strategy, and (c) random entry with the same exit rules. The model must beat all three net of costs.
- **Multiple-testing discipline:** log every experiment. Selecting the best of many configurations on one validation set will overstate performance. Hold out a final test period that is touched once.

### 2.8 Shadow mode and promotion gate

1. Deploy the model in paper mode **shadow**: it logs its decision, score and reason codes for every event, but does not place orders. The rule engine remains the executing strategy.
2. Compare shadow decisions against realized outcomes, using simulated fills from live quotes and, where possible, the paper-order outcomes of the rule engine.
3. Promote only if shadow-mode net performance is consistent with replay, within pre-declared tolerance, over a pre-declared minimum number of events.
4. Keep a one-line config switch to revert to the rule engine.

An outcome of "no profitable subset found" is a valid and useful POC result. Report it plainly rather than adjusting thresholds until something looks profitable.

### 2.9 Retraining and drift

- Retrain on a schedule (for example monthly) with the same walk-forward protocol. Compare against the incumbent before replacement.
- Monitor input drift (event-type mix, polarity distribution, spread distribution) and live-vs-replay performance. Alert on divergence.
- Version everything: teacher prompt, teacher model, student weights, decision model, feature schema, config. Every `Decision` records the versions used (spec §7 `config_version`).

---

## 3. Scaling to multiple stocks

### 3.1 Universe and data layer

- Start with 50–100 liquid, supported symbols. Do not widen the universe until replay shows a net-positive result on this set. Then grow toward the few-hundred to few-thousand range in spec §19.8.
- **Check your market-data plan's WebSocket symbol-subscription limits first.** They constrain scaling more than code does. Verify the current limits in provider docs, and do not assume.
- Use two tiers:
  - **Hot tier:** pre-subscribed for live quotes. Eligible for the fastest path.
  - **Cold tier:** no standing subscription. On a qualifying news event, fetch a one-off quote snapshot, which adds latency. Lower-priority symbols accept that, or are skipped, per config.
- Keep each `CompanyIntelligence` record compact (spec §19.5), so thousands of symbols fit comfortably in RAM. Measure the actual size.

### 3.2 Concurrency model

- **Shard by symbol.** Hash `InstrumentId` across N worker tasks. Each symbol's state (position state machine, cooldown, pending order, last quote) is owned by exactly one worker. No locks on per-symbol state, and no double entries by construction.
- **Single risk governor** owns buying power, total exposure, concurrent-position count, daily loss and trades/day. Workers call *reserve(notional)* before submitting. The governor returns approve or deny, and a release is issued on reject, cancel, or position close. This prevents two simultaneous signals from both passing the check and breaching limits. Keep the governor's reserve path in memory, non-blocking and fast (target microseconds).
- **Signal prioritization:** when several signals arrive at once and capital or position slots are limited, rank by decision score, then liquidity, and take the best first. Define the tie-break explicitly in config.
- **Exits take priority over entries** in every shared resource (broker request queue, rate-limit budget).
- **Bounded queues with explicit overload behavior.** If a queue exceeds a threshold, drop the *oldest* stale events, not the newest, and count the drops as a metric. Never block the feed reader.

### 3.3 News handling at scale

- **Fan-out:** one article may mention several tickers. Use the classifier's `ticker_is_subject` output so you do not buy every mentioned ticker. Require `symbol_confidence` and `ticker_is_subject` above configured thresholds.
- **Deduplication:** besides provider event ID and `(symbol, event class, time bucket)` from spec §7, deduplicate syndicated copies of the same story across sources, and across ticker aliases and share classes (for example GOOG and GOOGL). Use normalized headline hashing within a time window.
- **Novelty:** an event that repeats earlier news (including a recent earlier headline for the same company) should score low. The classifier's `novelty` field feeds this. Keep a short rolling per-symbol headline-hash window in memory.

### 3.4 Execution layer at scale

- Check the broker's rate limits in current docs. Implement a token-bucket limiter with reserved capacity for exits and cancels.
- Run a timer-based reconciliation loop comparing broker positions and open orders against local state. Alert on any mismatch and fail closed on persistent mismatch (spec §10).
- Streaming order/fill updates route to the owning symbol worker by client order ID.
- Test with the simulator (see section 4): 20+ qualifying events within one second across different symbols. Verify no limit breach, no duplicate order, and correct exit prioritization.

### 3.5 Scaling metrics (add to spec §9 list)

- Events per second received, and events dropped.
- Per-worker queue depth.
- Risk governor reserve latency, and deny counts by reason.
- Signals competing for limited capital, and which were taken versus skipped.
- Hot-tier vs cold-tier decision latency, reported separately.
- Fill rate and slippage by liquidity tier.
- Snapshot RAM usage and pre-open load time.

---

## 4. Simulator requirements (from the second source file)

Build the internal virtual exchange as a second testing layer after Alpaca paper integration. It must support:

- A stock moving +5% (and -5%) after breaking news, with configurable timing.
- News arrival delay: 0, 500 ms, 2 s, configurable distribution.
- Broker API latency: 100 ms, 500 ms, 2 s, with jitter and timeouts.
- Partial fills, rejects, and unfilled limit orders.
- Slippage models: fixed bps, spread-based, size-dependent.
- Stocks that cannot be sold immediately, and trading halts (including halt during a held position).
- Multiple tickers arriving simultaneously (stress test in section 3.4).
- Deterministic seeding so every run is reproducible.
- The same `Broker` trait as the real adapter, so the strategy code is unchanged between simulator, paper and (later) live.

The simulator also generates the net-return labels in section 2.3 when run over historical data.

**Interpretation rule (from the source file):** Alpaca paper trading proves API integration. The simulator proves robustness. Neither proves profitability. Profitability is established only by the replay, shadow-mode and paper results in section 2, net of fees, spread, slippage and adverse selection.

---

## 5. Recommended build order (updates spec §13)

1. **Phase 0:** Resolve the broker/account/jurisdiction gate for a Denmark-based account (spec §5, §13).
2. **Phase 1, extended:** Feed capture with no orders, plus the week-long feed-latency measurement from section 1.1. Apply the go/no-go gate.
3. **Start the training-data pipeline now, in parallel.** It has the longest lead time: news archive, quote data source and licensing, point-in-time dataset, teacher labeling. Do not wait until Phase 5.
4. **Phase 2:** Replayable evaluator, rule-engine strategy only, with net-return label generation.
5. **Simulator** alongside Phases 2–4.
6. **Phases 3–4:** Paper broker, position and exit manager.
7. **Add the distilled classifier and decision model** as additional inputs in shadow mode (section 2.8). The rule engine remains the executing strategy until promotion.
8. **Phase 5:** Benchmark and harden, including the multi-symbol stress test (section 3.4).
9. **Widen the universe** only after the small universe shows a net-positive replay and consistent shadow results.
10. **Phase 6:** Live readiness review, unchanged from the spec. Not automatic.

---

## 6. Acceptance criteria (additions to spec §14)

- [ ] Feed latency baseline (p50/p95/p99, by time of day) is documented and the go/no-go decision recorded.
- [ ] Classifier inference p99 < 25 ms on the deployment host, after int8 quantization, with accuracy regression within the agreed bound.
- [ ] Every training label records: teacher prompt version, teacher model version, snapshot version, simulated latency, fill assumption and cost assumptions.
- [ ] Walk-forward validation report with purge/embargo, baselines compared, confidence intervals, and a held-out final test period used once.
- [ ] Shadow-mode report covering a pre-declared minimum number of events, compared to replay expectations.
- [ ] Hot-path tests show no DNS/TLS setup, no allocation-heavy paths, and no awaited disk I/O between event receive and order submit.
- [ ] Multi-symbol stress test: 20+ simultaneous qualifying events produce no duplicate orders, no breach of exposure, daily-loss or position-count limits, and exits are processed ahead of entries.
- [ ] Risk governor reserve/release is verified under concurrent load, including reject, cancel, timeout and reconnect paths.
- [ ] Any change to the model, prompt, feature schema or thresholds produces a new version identifier recorded on every decision.

---

## 7. Cautions for the implementing agent

- Do not claim profitability, or a 3-second success, from local processing metrics alone. Report provider delay separately (spec §16).
- Do not tune thresholds on the final test period.
- Do not add exotic structures (memory-mapped stores, custom lock-free queues, custom binary formats) until a profile shows a measured bottleneck.
- Do not invent broker endpoints, request fields, or rate limits. Generate and verify against current official documentation (spec §12).
- Paper mode stays the default. Live mode requires the explicit arming procedure in spec §10 and is out of scope for this addendum.
- This is an engineering and research plan, not investment advice. Automated trading can lose money rapidly.
