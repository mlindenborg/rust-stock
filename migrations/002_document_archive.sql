-- SS-66 (ticket D3): the raw document archive.
--
-- Two append-only tables. There is deliberately no UPDATE and no DELETE
-- statement anywhere in this file, and no code path performs one either: a
-- mutable archive cannot be replayed, because "what did this look like when the
-- decision was made" stops having a stable answer.
--
-- The split exists because recording "this content also came from a second
-- source" would naturally be an append to a `seen_in` column — an UPDATE. Two
-- tables make every path an INSERT.

-- The documents themselves: one row per unique content hash.
CREATE TABLE IF NOT EXISTS documents (
    -- SHA-256 of the plain text, hex. The canonical identity of the content.
    content_hash   TEXT PRIMARY KEY,
    -- Instrument this document is filed against, as `(venue MIC, ticker)`.
    instrument     TEXT    NOT NULL,
    -- Publication time from the source, RFC 3339 UTC. NULL means the source gave
    -- no timestamp, and such rows are excluded from as-of queries.
    published_at   TEXT,
    -- When we archived it. Ours, never used as a point-in-time boundary.
    fetched_at     TEXT    NOT NULL,
    title          TEXT    NOT NULL,
    url            TEXT    NOT NULL,
    plain_text     TEXT    NOT NULL
);

-- One row per (source, source_doc_id). Append-only: a second source reporting
-- identical content inserts another row here and leaves `documents` untouched,
-- which is how `seen_in` grows without an UPDATE.
CREATE TABLE IF NOT EXISTS document_sources (
    content_hash   TEXT    NOT NULL,
    source         TEXT    NOT NULL,
    source_doc_id  TEXT    NOT NULL,
    first_seen_at  TEXT    NOT NULL,
    -- The same document re-reported by the same source is one row.
    PRIMARY KEY (source, source_doc_id),
    FOREIGN KEY (content_hash) REFERENCES documents (content_hash)
);

-- The as-of query filter.
CREATE INDEX IF NOT EXISTS idx_documents_instrument_published
    ON documents (instrument, published_at);

-- Survives a restart, and every row in it is immutable by construction.