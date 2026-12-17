# SS-61 Runbook — IB Gateway unattended operation

Scope: keeping **IB Gateway** (headless, TWS API) running unattended next to the
engine, so a real adapter (T14 / SS-60) has a connection to talk to for the whole
session. This runbook is about the **gateway's** availability — it does not cover
the engine's reconnect logic, which belongs to SS-60.

> **Paper caveat, carried through from D3:** a paper round trip measures the API
> path, not fills. IBKR states that paper accounts are not indicative of
> real-world execution. Nothing in this runbook changes that.

## 1. Why this runbook exists

IB Gateway is not a set-and-forget service. Three behaviours make unattended
operation a real engineering problem:

- It **restarts once a day** by design (roughly 23:00–00:00 UTC, configured in the
  gateway's own settings, not by us).
- It asks for a **fresh two-factor login about once a week**. IBKR's own page
  says the weekly authentication cycle starts on Mondays; the IBC project
  describes the weekly login as running after Sunday 01:00 ET. **Confirm which
  applies to the actual account before relying on either** — see §7.
- A **sleeping host drops the API connection**. A desktop that suspends does not
  trade overnight.

A system that assumes the connection stays up forever fails on its first night,
which is exactly what this story is for.

## 2. The quiet period

The engine refuses to open **new positions** inside the maintenance window
(`config/strategy.toml`, `[maintenance]`), so the gateway can be restarted with
nothing in flight. The shutdown ordering is what makes it safe:

```text
  window opens ───────────── gateway restart ──────── window closes
       │                           │                      │
  no new entries              (restart happens)      trading may resume
  exits still allowed
```

**Exits are never gated by the window.** A position opened at 23:15 is closed by
its own 5-minute deadline even if the window opens at 23:20 — stranding an open
position across a restart is precisely the failure this design avoids. The
window blocks entry only (`src/ops/maintenance.rs`).

Times are **UTC** and may cross midnight, so the daily restart is one window
(`23:30..00:20`), not two. The shipped default is `enabled = false`: an unset
window must never silently stop trading, and turning it on is an operator action.

The engine logs which window is in force at startup, and
`Engine::maintenance_window_active()` answers it without reading logs. Decisions
taken during the window carry the reason code `MAINTENANCE_WINDOW`
(`src/strategy/reason_codes.rs`), so the audit trail distinguishes "the operator
said not to trade now" from "the market was too wide".

## 3. How the gateway is started and restarted

**Decision: IBC**, not a hand-rolled supervisor. IBC is a community project
(not affiliated with IBKR) that wraps Gateway and TWS, handles the daily restart
and can log in unattended without re-authentication; a container image exists for
it. Writing our own restart-and-login loop would mean reimplementing exactly the
2FA dance IBC already solves, and getting it subtly wrong in a way that only
fails once a week.

The alternative — a plain systemd unit restarting the gateway — does **not**
solve the weekly two-factor login, so it fails the story's own requirement. It
appears here only as the fallback if IBC cannot be made to work on the host.

```bash
# /etc/systemd/system/ibc-gateway.service  (illustrative, confirm against the
# IBC version installed; IBC's own userguide is the authority — §7)
systemctl enable --now ibc-gateway
systemctl status ibc-gateway
journalctl -u ibc-gateway -f
```

IBC is configured through its own `config.ini` (start time, login mode, trading
mode). **Do not copy a config from a blog post**: set it from the IBC user guide
for the version actually installed. Secrets never go in the repo.

## 4. Alerting when a manual login is needed

The rule is **never retry silently until the market opens**. A gateway stuck on a
2FA prompt looks identical to a gateway that is simply quiet, and that is exactly
the state where money is lost by inaction.

- The engine alerts (via the existing alerting path) when the connection drops
  and is not restored, naming a person, not a channel with no owner.
- The alert also fires if the connection is lost during market hours — an
  unattended overnight restart is expected, a dropped connection at 15:00 CET is
  not.
- AC2 is verified by **simulating an expired login** (clear the credentials /
  force re-authentication in paper) and confirming the alert arrives within the
  agreed time.

## 5. Host configuration

The host must be always-on. A suspended machine drops the API connection, which
the engine sees as a link failure and the operator sees as nothing at all.

```bash
# Disable suspend/sleep on a systemd host (SS-61 AC4).
sudo systemctl mask sleep.target suspend.target hibernate.target hybrid-sleep.target

# Verify it actually took: `systemctl status sleep.target` must read "masked".
systemctl status sleep.target
```

Also confirm the host clock (see `docs/deployment-runbook.md` §5 — a drifted clock
invalidates every latency claim this POC makes, including the ones SS-60 adds).

## 6. Stopping trading quickly

A kill switch must stay reachable at all times, and it must not depend on the
gateway being up:

```bash
# 1. Stop the engine first. This is the switch that matters: no new orders.
sudo systemctl stop rust-news-trading          # or the engine's unit name

# 2. Then the gateway, so nothing can be submitted while positions unwind.
sudo systemctl stop ibc-gateway

# 3. Inspect what is still open (paper account, Client Portal).
ibctl status           # if using IBC's tooling
```

Existing risk limits (`config/risk.toml`: max positions, daily loss, cooldowns)
keep applying — the kill switch adds a manual layer, it does not replace them.

## 7. Runbook scenarios

### A weekly two-factor login is due

1. Expect the alert from §4. Do not let retries accumulate silently.
2. Complete the login in Client Portal / the IBKR UI, as the account's 2FA
   requires. This is an **owner** action: the runbook cannot automate a code only
   a human holds.
3. Confirm the engine reconnected and resumed trading (heartbeat, then trades).
4. If the weekly cadence is wrong for this account (Mondays vs. after Sunday
   01:00 ET), record which one applies here.

### Repeated 1100 messages (connection lost, repeatedly)

1100 means the connection was lost and **open orders and positions are now
unconfirmed**:

1. **Stop the engine.** Do not restart it in a loop; a restart storm against a
   rejected connection is worse than the outage.
2. Rebuild state from IBKR: compare IBKR's open positions and working orders
   against local state, by hand if necessary.
3. If they differ, **stop new orders in that instrument and alert**. Do not fix
   the difference automatically — an automatic reconciliation can close a
   position that was opened deliberately (see SS-60's reconciliation rules).
4. Only then resume.

### The gateway needs restarting now (not on its schedule)

1. Check the maintenance window covers it. If it does not, the engine is still
   placing orders; either widen the window or stop the engine first.
2. Restart IBC/gateway, confirm reconnect, confirm state rebuilt before any
   trade.

## 8. Verification status (what this runbook does NOT yet prove)

Honesty about scope, because several of these need an account that does not
exist yet (blocked on SS-62):

| AC | Claim | Status |
|---|---|---|
| 1 | Restart at the configured time with no orders in flight, trading resumes after state is rebuilt | **Not yet verified in paper.** The window logic is unit-tested; the restart itself needs a live paper gateway (SS-62). |
| 2 | Simulated expired login alerts the named person in time | **Not yet verified.** Needs a paper account to trigger re-authentication. |
| 3 | Runbook committed and reviewed | Committed. **Awaiting owner review.** |
| 4 | Host sleep setting verified | Documented (`systemctl mask`); **not yet run on the deployment host.** |
| 5 | Gates green | `cargo fmt`, `clippy -D warnings`, `test` — all green. See the commit message. |

The engine-side pieces (window gating, fail-closed config, reason code, tests)
are done and tested. The gateway-side pieces are documented decisions awaiting an
account to verify against.

## 9. Sources

Verify each against IBKR's own documentation before relying on it; nothing here
should be treated as settled because it is written down.

- IBC user guide: https://github.com/IbcAlpha/IBC/blob/master/userguide.md
- Daily and weekly re-authentication (IBKR): https://interactivebrokers.com/docs/third-party-integrations/tws-settings/daily-weekly-reauthentication.md
- Keeping an IBKR API system running unattended (not affiliated with IBKR): https://www.interactivebrokers.com/campus/ibkr-quant-news/keeping-an-ibkr-api-system-running-unattended/
- Market data requirements (IBKR): https://interactivebrokers.com/docs/market-data/requirements.md
- `ibapi` crate: https://docs.rs/crate/ibapi/3.0.1