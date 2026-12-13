# SS-16 Runbook — capture-only deployment

Scope: run the **capture-only** service from SS-15 on the Linux host and keep
the clock trustworthy. No orders are ever placed in this mode.

## 1. Host profile (document, then provision)

| Item | Requirement |
|---|---|
| OS | Linux, systemd |
| Network | Wired / cloud VM, region close to the broker API endpoint |
| Time | `chrony` installed; timezone **UTC** |
| CPU/RAM | Any small VM (2 vCPU / 4 GB is plenty for capture-only) |
| Storage | Enough for the data lake under `data/lake` |

```bash
sudo timedatectl set-timezone UTC
sudo cp deploy/chrony.conf /etc/chrony/chrony.conf
sudo systemctl restart chrony
sudo systemctl enable chrony
```

## 2. Install the binary

```bash
sudo mkdir -p /opt/rust-news-trading-poc
sudo cp target/release/rust-news-trading-poc /opt/rust-news-trading-poc/
sudo cp -r config /opt/rust-news-trading-poc/
sudo chmod +x /opt/rust-news-trading-poc/rust-news-trading-poc
```

Keep `config/` with the repo's `strategy.toml`, `risk.toml`, `instruments.toml`
(and any venue/FX/universe files). Secrets stay in the environment only.

## 3. Install and run the service

```bash
sudo cp deploy/capture-only.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now capture-only
```

Run a bounded session instead of the forever service:

```bash
sudo -u trader /opt/rust-news-trading-poc/rust-news-trading-poc \
  --capture-only --capture-duration-secs=$((8 * 3600 + 30 * 60))   # EU session
```

## 4. Start / stop / inspect

```bash
sudo systemctl start capture-only
sudo systemctl stop capture-only
sudo systemctl restart capture-only

sudo systemctl status capture-only
journalctl -u rust-news-capture -f          # live logs
journalctl -u rust-news-capture --since today
```

The service prints a **CAPTURE-ONLY SESSION REPORT** at the end of every
session: event/quote counts, latency p50/p95/p99, reconnects, per-stream volume.
Data lands in `data/lake/<stream>/<date>.jsonl.zst` with `.sha256` manifests.

## 5. Clock drift check (AC1)

```bash
./deploy/check-drift.sh          # fails if |System time| > 20 ms
```

Wire it into monitoring:

```bash
# /etc/cron.d/rust-news-drift
*/5 * * * * trader /opt/rust-news-trading-poc/deploy/check-drift.sh >> /var/log/rust-news/drift.log
```

Drift verdicts are classified by the SS-5 drift guard (`clock::assess_drift`
→ `Ok` / `Drifting` / `Stepped`); treat any `FAIL` as invalidating latency
claims until chrony re-converges. Documented threshold: **20 ms**.

## 6. Troubleshooting

| Symptom | Check |
|---|---|
| No events captured | `journalctl -u rust-news-capture`; feed URL/entitlement (SS-2) |
| Zero quotes | quote feed subscription + instrument universe (SS-8) |
| Latency looks wrong | run `deploy/check-drift.sh`; confirm `chrony` is tracking |
| Disk fills | `data/lake` retention window in `CaptureConfig` |