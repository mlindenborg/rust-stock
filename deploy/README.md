# deploy/

Scheduler units and host configuration for the news-trading POC.

## The nightly ingestion (SS-67 / D1)

Two runs, one command:

| Unit | Timer | What it is for |
|---|---|---|
| `ingest-nightly.timer` | 03:00 UTC daily | The full pass: new documents, archive, rebuild, swap |
| `ingest-preopen.timer` | 01:30 UTC Mon–Fri | The short pass: overnight announcements, before the open |

Both run the same thing:

```bash
rust-news-trading-poc --ingest
```

That is deliberate. The run is **idempotent** — the archive dedups on ingest and
the set of instruments to rebuild is derived from what actually arrived, not
remembered in a cursor — so firing the same entry point twice is safe. A cursor
would be a second thing to get right, and a cursor that drifts is a briefing that
is quietly stale.

### The exit code is the contract

- **0** — the run succeeded, *or* had nothing to do. An idle night is a healthy
  night; a cron mail for it is mail nobody reads.
- **non-zero** — a step failed. That is what `OnFailure=` and a cron mail exist
  for. The partial summary is printed either way, so a failed run is diagnosable
  from the journal rather than from a bare exit code.

A failed run **leaves the previous briefing generation live**: nothing is swapped
unless the build succeeded outright. The engine keeps scoring on yesterday's data.
That is the safe direction, and it means staleness is a separate, explicit
concern — SS-69 owns it.

### The GPU guard

The crunch refuses to start inside the configured venue session, because the
scorer shares this GPU. The timer only decides when to *try*; the guard decides
whether the try proceeds. If a host is awake during market hours, the run refuses
with a non-zero exit rather than competing with the hot path.

### On an always-on host

These units assume a host that is awake at 03:00. That is owner decision **O3**
and it is open: a sleeping laptop breaks both the nightly run and the scorer, and
no amount of unit-file correctness fixes that. `Persistent=true` means a missed
run fires at the next opportunity rather than being dropped, which is the right
behaviour on a laptop and the wrong one on a trading host.

### Installing

```bash
sudo cp ingest-*.service ingest-*.timer /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now ingest-nightly.timer ingest-preopen.timer
```

`OnFailure=alert-ingest-failure@%n.service` is a template this repo does not
ship: point it at whatever this deployment already uses to page someone. The
unit files note it rather than inventing a notification path.