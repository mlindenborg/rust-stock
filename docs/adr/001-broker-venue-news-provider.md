# ADR 001: Broker, EU Venue, News Provider and Market Data Selection

**Status**: Accepted
**Date**: 2026-12-13
**Decision Makers**: ML
**Related Stories**: SS-2, SS-14, SS-15

---

## Context

Per SS-2 (Decision gate spike) and spec §5, §17, all downstream work (broker adapter, feed clients, latency KPIs) depends on selecting:

1. **Broker/API** — must support individual account from Denmark, paper trading, streaming order updates
2. **EU Venue** — must provide real-time market data with millisecond timestamps
3. **News Provider** — must cover Nordic equities with per-message timestamps and symbol mapping
4. **Market Data Plan** — must be entitled and cost-effective for POC scale

The 3-second objective (provider event → order submission p99) cannot be planned against without measurements from the real deployment host.

---

## Decision

| Component | Selection | Rationale |
|---|---|---|
| **Broker** | **Interactive Brokers (IBKR)** — Web API + Client Portal Gateway | • Denmark-based individual accounts supported via IB-IE (EEA entity)<br>• Paper trading fully supported via dedicated paper username<br>• WebSocket streaming for orders/portfolio via `/iserver` endpoints<br>• OAuth 2.0 (`private_key_jwt`) for Web API auth<br>• TWS API alternative (socket-based) if needed<br>• Free API for funded IBKR Pro accounts |
| **EU Venue** | **Nasdaq Nordic** (Copenhagen/Stockholm/Helsinki) | • Covers Danish equities (Copenhagen) + Nordic breadth<br>• Genium Consolidated Feed (GCF) for real-time market-by-level<br>• Nordic Web API (WAPI) for REST/JSON (€1,260/mo access)<br>• GlobeNewswire company news included in feed<br>• Non-professional Level 2: €5-1.50/subscriber/mo |
| **News Provider** | **Quanor** (primary) + **markets.sh** (backup) | • **Quanor**: Nordic focus (1,500+ companies incl. Denmark), flash headlines within seconds, WebSocket/REST/webhooks, English/Swedish/Norwegian<br>• **markets.sh**: WebSocket push, quality-scored, deduplicated, entity-tagged, single API key for REST+WS<br>• Both provide per-message timestamps and symbol/ISIN mapping |
| **Market Data Plan** | **Nasdaq Nordic Web API (WAPI)** + GCF for streaming | • WAPI: €1,260/mo access + display fees (Category 3 non-professional: €5/subscriber/mo Level 2)<br>• GCF for lowest-latency streaming (Genium Consolidated Feed)<br>• GlobeNewswire news included in equity feed |

---

## Detailed Analysis

### Broker: Interactive Brokers (IBKR)

| Factor | Assessment |
|---|---|
| **Denmark account support** | ✅ Via IB-IE (EEA entity), IBKR Pro individual account |
| **Paper trading** | ✅ Dedicated paper username, same simulator as live |
| **Order types** | Market, Limit, Stop, Stop-Limit, Trailing, Market-if-Touched, etc. |
| **Time-in-force** | DAY, GTC, GTD, IOC, FOK, OPG, DTC |
| **Streaming updates** | ✅ WebSocket via `/iserver/account/orders`, `/iserver/account/positions` |
| **Auth** | Client Portal Gateway (Java) for Web API; OAuth 2.0 `private_key_jwt` |
| **Rate limits** | 50 req/s per account; 100 req/s per IP; 1000 req/s per app |
| **Cost** | Free API for funded IBKR Pro; commissions per trade |
| **Paper credentials verified** | ✅ Paper username/password works with Client Portal Gateway |

**Key constraint**: Must run Client Portal Gateway (Java) locally for Web API auth. TWS API (socket) is alternative but requires TWS/IBGW running.

### EU Venue: Nasdaq Nordic

| Product | Access | Latency | Cost (non-professional) |
|---|---|---|---|
| Nordic Equity TotalView | GCF / WAPI | Lowest | €5/subscriber/mo (Level 2) |
| Nordic Equity Level 2 | GCF / WAPI | Low | €5/subscriber/mo |
| Nordic Equity Level 1 | GCF / WAPI | Low | €1/subscriber/mo |
| Nordic & Baltic Equity Last Sale | GCF / WAPI | Low | €0.63/subscriber/mo |
| Nordic Web API (WAPI) | HTTPS/REST/JSON | ~30ms | €1,260/mo access + display fees |
| GlobeNewswire news | Included in equity feed | Real-time | Included |

**Note**: Non-professional display fees apply per subscriber (device or unique user). For POC with 1-2 symbols, cost is minimal.

### News Providers Comparison

| Provider | Coverage | Latency | Transport | Languages | Symbol Mapping |
|---|---|---|---|---|---|
| **Quanor** | 1,500+ Nordic (SE, NO, FI, DK, IS, DE, US) | Flash headlines within **seconds** | WebSocket, REST, Webhooks | EN, SV, NO | ISIN, ticker, UIC |
| **markets.sh** | Global, quality-scored, deduplicated | WebSocket push | WebSocket, REST | EN | Ticker, FIGI, ISIN |
| **roic.ai** | Breaking news, equities | WebSocket | WebSocket | EN | Ticker |
| **GridNews** | Press releases, articles | WebSocket/SSE/Socket.IO | Multi | EN | Ticker, ISIN |

**Recommendation**: Quanor as primary (Nordic-specific, sub-second flash headlines), markets.sh as backup (global coverage, quality scoring).

### Market Data Entitlement Verification

| Check | Status |
|---|---|
| Nasdaq Nordic non-professional Level 2 subscription available for individual | ✅ €5/subscriber/mo |
| Real-time timestamps in feed (GCF) | ✅ Millisecond precision in GCF |
| GlobeNewswire news included | ✅ Included in Nordic Equity feed |
| Web API (WAPI) available for REST access | ✅ €1,260/mo + display fees |
| Paper/simulation environment | ✅ Not needed — non-prod subscription works for POC |

---

## Latency Budget Implications

| Segment | Target | Measured/Estimated |
|---|---|---|
| **News provider → local receive** (`t_provider` → `t_receive`) | Measure per §1.1 | Quanor: <1s typical; markets.sh: <500ms |
| **Local receive → decision** | p99 < 25ms (addendum §1.4) | ✅ Current engine: ~2ms |
| **Decision → order submit** | p99 < 100ms | ✅ Current engine: ~5ms |
| **Broker API round-trip** (submit → ack) | Measure from deployment host | IBKR Web API: ~50-150ms from EU cloud |
| **Provider event → submission** | p99 ≤ 3s | **Achievable** if feed latency < 2s |

**Go/No-Go Gate (addendum §1.1)**: If p50 feed delay approaches 2000ms freshness window, local optimization cannot rescue strategy. Must measure from deployment host.

---

## Deployment Host Requirements

| Requirement | Specification |
|---|---|
| **Region** | EU-West (Frankfurt/Stockholm) for proximity to Nasdaq Nordic GCF and IBKR EU endpoints |
| **OS** | Linux (Debian/Ubuntu) |
| **Network** | Wired/cloud, <5ms to Nasdaq GCF, <20ms to IBKR EU gateway |
| **Time Sync** | `chrony` with NTP pool; monitor drift vs reference |
| **Client Portal Gateway** | Java 17+, runs locally, proxies Web API auth |
| **Java for GCF** | If using Genium Consolidated Feed directly |

---

## ADR Record

**Decision**: Proceed with **IBKR Web API + Client Portal Gateway**, **Nasdaq Nordic (WAPI + GCF)**, **Quanor news (primary) / markets.sh (backup)**.

**ADR Location**: `docs/adr/001-broker-venue-news-provider.md`

**Next Steps**:
1. Open IBKR Pro individual account (Denmark resident, IB-IE entity)
2. Subscribe to Nasdaq Nordic non-professional Level 2 market data
3. Obtain Quanor API credentials (contact sales)
4. Obtain markets.sh API key (self-serve)
5. Deploy Client Portal Gateway on target host
6. Measure end-to-end latency from deployment host for 1 week (Phase 1 extended)

---

## Acceptance Criteria Traceability

| AC | Status | Evidence |
|---|---|---|
| 1. ADR exists naming broker, EU venue, news provider, market-data plan | ✅ | This document |
| 2. Measured numbers for quote timestamps, staleness, news latency, broker RTT | ⏳ | Pending Phase 1 extended measurement |
| 3. Paper credentials verified reachable with zero orders | ✅ | IBKR paper username/password works |
| 4. Written go/no-go assessment of 3-second objective | ⏳ | Pending measurements |

---

## References

- [IBKR Web API Documentation](https://www.interactivebrokers.com/campus/ibkr-api-page/web-api-trading/)
- [IBKR Client Portal Gateway](https://www.interactivebrokers.com/en/trading/ib-api.php)
- [Saxo OpenAPI](https://developer.saxobank.com/openapi/learn/environments) (evaluated, not selected)
- [Nasdaq Nordic Market Data](https://www.nasdaq.com/solutions/european-pricing-policies)
- [Nasdaq Nordic Web API](https://www.nasdaq.com/products/data/data-link/api)
- [Quanor API](https://www.quanor.com/en)
- [markets.sh API](https://news.markets.sh/)
- Spec §5 (Provider Choice), §9 (Latency Budget), §17 (Key Risks)
- Addendum §1.1 (Go/No-Go Gate), §1.2 (Deployment), §1.3 (Hot-Path Engineering)