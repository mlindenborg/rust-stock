-- Migration 001: audit schema (spec §10).
--
-- Run with:  cargo run --bin rust-news-trading-poc -- --migrate
-- or via `sqlx migrate run --database-url sqlite://data/audit.db?mode=rwc`.
--
-- WAL mode is enabled in code, not here, because it is a per-connection
-- database pragma. No write on this path is ever awaited on the order critical
-- path (spec §10).

CREATE TABLE IF NOT EXISTS events (
    id            TEXT    PRIMARY KEY,
    symbol        TEXT    NOT NULL,
    published_at  TEXT    NOT NULL,      -- RFC3339, exchange clock
    received_at   TEXT    NOT NULL,      -- RFC3339, app clock (feed arrival)
    source        TEXT    NOT NULL,
    headline      TEXT    NOT NULL,
    sentiment     TEXT    NOT NULL,      -- POSITIVE | NEGATIVE | NEUTRAL
    sentiment_sc  REAL    NOT NULL,      -- signed score, -1.0 .. 1.0
    category      TEXT    NOT NULL,
    confidence    REAL    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_events_symbol ON events(symbol, published_at);

CREATE TABLE IF NOT EXISTS decisions (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id      TEXT    NOT NULL REFERENCES events(id),
    symbol        TEXT    NOT NULL,
    reason_code   TEXT    NOT NULL,      -- see strategy::reason_codes
    detail        TEXT    NOT NULL,
    decided_at    TEXT    NOT NULL,
    decision_us   REAL                    -- monotonic microseconds to evaluate
);
CREATE INDEX IF NOT EXISTS idx_decisions_event ON decisions(event_id);

CREATE TABLE IF NOT EXISTS orders (
    id              TEXT    PRIMARY KEY, -- client-generated idempotency key
    event_id        TEXT    REFERENCES events(id),
    symbol          TEXT    NOT NULL,
    side            TEXT    NOT NULL,    -- BUY | SELL
    order_type      TEXT    NOT NULL,    -- MARKET | LIMIT
    quantity        INTEGER NOT NULL,
    limit_price     REAL,
    triggered_by    TEXT    NOT NULL,
    created_at      TEXT    NOT NULL,
    status          TEXT    NOT NULL DEFAULT 'PENDING_NEW'
);
CREATE INDEX IF NOT EXISTS idx_orders_symbol ON orders(symbol, created_at);

CREATE TABLE IF NOT EXISTS fills (
    order_id      TEXT    NOT NULL REFERENCES orders(id),
    price         REAL    NOT NULL,
    quantity      INTEGER NOT NULL,
    filled_at     TEXT    NOT NULL,
    venue         TEXT    NOT NULL,      -- PAPER | LIVE
    PRIMARY KEY (order_id, filled_at)
);

CREATE TABLE IF NOT EXISTS positions (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    symbol         TEXT    NOT NULL,
    side           TEXT    NOT NULL,
    quantity       INTEGER NOT NULL,
    avg_entry      REAL    NOT NULL,
    entry_time     TEXT    NOT NULL,
    exit_time      TEXT,
    exit_price     REAL,
    exit_reason    TEXT,
    triggered_by   TEXT    NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_positions_open ON positions(symbol) WHERE exit_time IS NULL;

CREATE TABLE IF NOT EXISTS position_closes (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id       TEXT    NOT NULL REFERENCES events(id),
    symbol         TEXT    NOT NULL,
    quantity       INTEGER NOT NULL,
    -- Both venue-reported prices: the price the position was opened at and the
    -- price the exit filled at. Recorded, never derived later, so the number in
    -- the audit trail is the number the engine actually saw.
    entry_price    REAL    NOT NULL,
    exit_price     REAL    NOT NULL,
    -- Net of the slippage the venue charged on both legs, in `currency`.
    net_pnl        REAL    NOT NULL,
    currency       TEXT    NOT NULL,
    reason_code    TEXT    NOT NULL,      -- see strategy::reason_codes
    closed_at      TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS latency_samples (
    event_id        TEXT    NOT NULL REFERENCES events(id),
    feed_to_rules_us REAL,
    rules_to_sub_us  REAL,
    submit_to_ack_us REAL,
    ack_to_fill_us   REAL,
    p95_us           REAL,
    p99_us           REAL,
    sampled_at      TEXT    NOT NULL
);