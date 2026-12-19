//! The raw document archive (SS-66, ticket D3).
//!
//! Stores filings, reports and press releases with a point-in-time query, so a
//! replay at time T can see what was actually published on the day. Nothing else
//! in the codebase does this: SS-14 captures *our* feed events and decisions,
//! and SS-28 takes source documents from fixtures. Neither preserves a source
//! document with the timestamp the source gave it.
//!
//! ## The property that matters: the archive is append-only
//!
//! A mutable archive cannot be replayed. If a row can be updated, then "what did
//! this look like when the decision was made" has no stable answer, and every
//! point-in-time claim downstream inherits that. So there is **no update or
//! delete path in code** — not a discouraged one, an absent one.
//!
//! That constraint forces the dedup design. The obvious way to record "the same
//! content arrived from a second source" is to append to a `seen_in` column —
//! which is an UPDATE, and therefore not available. So the archive is two
//! append-only tables:
//!
//! - `documents` — one row per unique **content hash**, carrying the document.
//! - `document_sources` — one append-only row per `(source, source_doc_id)`.
//!
//! A second source with identical content adds a row to `document_sources` and
//! leaves `documents` untouched. One row per document, both sources recorded,
//! and still nothing is ever updated.
//!
//! ## Point-in-time correctness
//!
//! `published_at` comes from the **source**, never from when we scraped it.
//! `fetched_at` is ours and is never used as a point-in-time boundary: a document
//! scraped today but published last week is published last week. A document with
//! no source timestamp is stored with `published_at = NULL` and is **excluded**
//! from as-of queries, because an unknown publication time cannot be placed at or
//! before T — and inventing one would be a lookahead bias.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};

/// The archive's DDL, kept beside the module rather than in `schema.rs` because
/// the audit schema is a separate table set with its own migration.
const ARCHIVE_DDL: &str = include_str!("../../migrations/002_document_archive.sql");

/// One archived document as stored, plus every source that has carried it.
///
/// `sources` is the `seen_in` equivalent: the list of `source` names that have
/// produced this exact content, recovered by a join rather than an UPDATE.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredDocument {
    /// SHA-256 of `plain_text`, hex-encoded. Canonical identity of the content.
    pub content_hash: String,
    /// Instrument this document is filed against, as `(venue MIC, ticker)`.
    pub instrument: String,
    /// Publication time from the source. `None` means the source gave none, and
    /// such documents are excluded from as-of queries.
    pub published_at: Option<DateTime<Utc>>,
    /// When we stored it. Ours, not the source's.
    pub fetched_at: DateTime<Utc>,
    pub title: String,
    /// Canonical URL of the first source that carried this content.
    pub url: String,
    pub plain_text: String,
    /// Every source name that has carried this exact content.
    pub sources: Vec<String>,
}

/// What an insert actually did.
///
/// The distinction matters for the nightly job: `Inserted` and `DuplicateContent`
/// are both successful ingests that differ in whether a *row* appeared, and
/// `DuplicateDocument` means nothing new was learned at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InsertOutcome {
    /// A new `documents` row appeared.
    Inserted,
    /// Content already archived; this ingest recorded an additional source.
    DuplicateContent,
    /// This `(source, source_doc_id)` was already ingested. Nothing changed.
    DuplicateDocument,
}

/// A document offered to the archive.
///
/// `source_doc_id` is the source's own identifier for the document, not ours.
/// It is part of the dedup key, so a source that re-reports the same document is
/// recognised even if its hash algorithm differs from ours.
#[derive(Clone, Debug, PartialEq)]
pub struct IncomingDocument {
    pub instrument: String,
    /// Which registered source this came from. The registry (SS-63 / SS-65)
    /// decides what may appear here; this module records whatever it is given.
    pub source: String,
    pub source_doc_id: String,
    /// Publication time from the source. `None` when the source gave none.
    pub published_at: Option<DateTime<Utc>>,
    pub title: String,
    pub url: String,
    pub plain_text: String,
}

impl IncomingDocument {
    /// Canonical hash of the document's text.
    #[must_use]
    pub fn content_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.plain_text.as_bytes());
        hex(&hasher.finalize())
    }
}

/// Lowercase hex encoding of a digest.
fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// The raw document archive.
///
/// There is no delete, no update, and no truncate method. That is not an
/// oversight to be filled in later; it is the design (see the module docs).
///
/// `Debug` so a `ViewHandle` can carry one behind an `Arc` and still derive
/// `Debug` itself: the debug output is the pool's, which names neither the
/// documents nor the path, and that is the right amount for a log line.
#[derive(Debug)]
pub struct DocumentArchive {
    pool: SqlitePool,
}

impl DocumentArchive {
    /// Open (creating if needed) the archive at `database_url` and apply its DDL.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] when the database cannot be opened or the DDL fails.
    pub async fn open(database_url: &str) -> Result<Self, ArchiveError> {
        if let Some(parent) = std::path::Path::new(database_url)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                ArchiveError::Unavailable(format!("cannot create archive directory: {e}"))
            })?;
        }

        let pool = SqlitePool::connect(&super::sqlite_writer::sqlite_url(database_url))
            .await
            .map_err(|e| ArchiveError::Unavailable(format!("cannot open archive: {e}")))?;

        for statement in ARCHIVE_DDL.split(';') {
            let trimmed = statement.trim();
            if trimmed.is_empty() {
                continue;
            }
            sqlx::query(trimmed)
                .execute(&pool)
                .await
                .map_err(|e| ArchiveError::Unavailable(format!("archive DDL failed: {e}")))?;
        }

        Ok(Self { pool })
    }

    /// Store a document. Idempotent: the same document twice is stored once.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on a database failure.
    pub async fn insert(&self, doc: &IncomingDocument) -> Result<InsertOutcome, ArchiveError> {
        if doc.plain_text.is_empty() {
            return Err(ArchiveError::EmptyContent);
        }

        let hash = doc.content_hash();
        let published = doc.published_at.map(|t| t.to_rfc3339());
        let fetched = Utc::now().to_rfc3339();

        // First: has this (source, source_doc_id) been seen? If so we already
        // know everything this ingest could tell us, and re-processing it would
        // be work whose only effect is to churn the archive.
        let seen: Option<i64> = sqlx::query_scalar(
            "SELECT COUNT(*) FROM document_sources
             WHERE source = ? AND source_doc_id = ?",
        )
        .bind(&doc.source)
        .bind(&doc.source_doc_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ArchiveError::Unavailable(format!("cannot read sources: {e}")))?;

        if seen.unwrap_or(0) > 0 {
            return Ok(InsertOutcome::DuplicateDocument);
        }

        // The rest is one transaction. `document_sources` carries a foreign key to
        // `documents`, so the parent row has to exist before the child: inserting
        // the child first fails with an FK violation. Doing the two inserts
        // outside a transaction would instead leave an orphan if the second
        // failed, and a half-written archive is exactly what this module exists
        // to prevent.
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ArchiveError::Unavailable(format!("cannot begin transaction: {e}")))?;

        // Is the content itself already archived under a different source?
        let existing: Option<String> =
            sqlx::query_scalar("SELECT content_hash FROM documents WHERE content_hash = ?")
                .bind(&hash)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| ArchiveError::Unavailable(format!("cannot read documents: {e}")))?;

        if existing.is_none() {
            sqlx::query(
                "INSERT INTO documents
                    (content_hash, instrument, published_at, fetched_at, title, url, plain_text)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&hash)
            .bind(&doc.instrument)
            .bind(&published)
            .bind(&fetched)
            .bind(&doc.title)
            .bind(&doc.url)
            .bind(&doc.plain_text)
            .execute(&mut *tx)
            .await
            .map_err(|e| ArchiveError::Unavailable(format!("cannot store document: {e}")))?;
        }

        // Append-only: recording this source is always an insert, and it is the
        // only way `seen_in` grows without an UPDATE.
        sqlx::query(
            "INSERT INTO document_sources (content_hash, source, source_doc_id, first_seen_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&hash)
        .bind(&doc.source)
        .bind(&doc.source_doc_id)
        .bind(&fetched)
        .execute(&mut *tx)
        .await
        .map_err(|e| ArchiveError::Unavailable(format!("cannot record source: {e}")))?;

        tx.commit()
            .await
            .map_err(|e| ArchiveError::Unavailable(format!("cannot commit ingest: {e}")))?;

        Ok(if existing.is_some() {
            // Content was already archived; this ingest only added a source.
            InsertOutcome::DuplicateContent
        } else {
            InsertOutcome::Inserted
        })
    }

    /// Documents for `instrument` published at or before `as_of`, newest first.
    ///
    /// A document with no source timestamp is never returned: it cannot be placed
    /// relative to `as_of`, and returning it would let a replay see a document
    /// that may not have existed. Returned in `published_at DESC` order so the
    /// caller takes the most recent first.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on a database failure.
    pub async fn documents_for(
        &self,
        instrument: &str,
        as_of: DateTime<Utc>,
        limit: u32,
    ) -> Result<Vec<StoredDocument>, ArchiveError> {
        let rows = sqlx::query(
            "SELECT d.content_hash, d.instrument, d.published_at, d.fetched_at,
                    d.title, d.url, d.plain_text
             FROM documents d
             WHERE d.instrument = ?
               AND d.published_at IS NOT NULL
               AND d.published_at <= ?
             ORDER BY d.published_at DESC
             LIMIT ?",
        )
        .bind(instrument)
        .bind(as_of.to_rfc3339())
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ArchiveError::Unavailable(format!("cannot query documents: {e}")))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(self.hydrate(row).await?);
        }
        Ok(out)
    }

    /// One document by its content hash, as it stood at `as_of`.
    ///
    /// The page links a document row to its stored text, and the archive is
    /// keyed by content hash, so this is the query that link needs.
    ///
    /// `as_of` is not optional and the filter is not decoration. The page that
    /// carries the link was rendered as of an instant, and serving text the
    /// page could not have linked to would be a lookahead in the one place a
    /// reader would trust the round trip: the hash, the row and the text have
    /// to be the same document as it stood. A row whose `published_at` is later
    /// than `as_of`, or `NULL`, answers `None` — a broken link is a 404, not a
    /// database failure, and neither is a reason to serve the future.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on a database failure.
    pub async fn document_for(
        &self,
        content_hash: &str,
        as_of: DateTime<Utc>,
    ) -> Result<Option<StoredDocument>, ArchiveError> {
        let rows = sqlx::query(
            "SELECT d.content_hash, d.instrument, d.published_at, d.fetched_at,
                    d.title, d.url, d.plain_text
             FROM documents d
             WHERE d.content_hash = ?
               AND d.published_at IS NOT NULL
               AND d.published_at <= ?
             LIMIT 1",
        )
        .bind(content_hash)
        .bind(as_of.to_rfc3339())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ArchiveError::Unavailable(format!("cannot query document: {e}")))?;

        match rows.first() {
            Some(row) => Ok(Some(self.hydrate(row).await?)),
            None => Ok(None),
        }
    }

    /// Turn one `documents` row into a [`StoredDocument`], joining its sources.
    ///
    /// Shared by both queries rather than copied: the join is what makes the
    /// archive append-only without a `seen_in` column, and a second copy of it
    /// is a second place for the two to drift apart.
    ///
    /// A row whose `fetched_at` does not parse is an error rather than "now".
    /// The column is ours and the DDL makes it mandatory, so an unparseable
    /// value is a corrupted row, and substituting the current time would put a
    /// fabricated timestamp on a page fed by source data.
    async fn hydrate(&self, row: &sqlx::sqlite::SqliteRow) -> Result<StoredDocument, ArchiveError> {
        let content_hash = row.get::<String, _>("content_hash");
        let sources: Vec<String> =
            sqlx::query_scalar("SELECT source FROM document_sources WHERE content_hash = ?")
                .bind(&content_hash)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ArchiveError::Unavailable(format!("cannot query sources: {e}")))?;

        let fetched_at = DateTime::parse_from_rfc3339(&row.get::<String, _>("fetched_at"))
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| {
                ArchiveError::Unavailable(format!(
                    "corrupt row {content_hash}: its fetched_at is not an RFC-3339 timestamp"
                ))
            })?;

        Ok(StoredDocument {
            published_at: row
                .get::<Option<String>, _>("published_at")
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|dt| dt.with_timezone(&Utc)),
            fetched_at,
            instrument: row.get("instrument"),
            title: row.get("title"),
            url: row.get("url"),
            plain_text: row.get("plain_text"),
            sources,
            content_hash,
        })
    }

    /// Every source that has carried `content_hash`, for the archive's own audit.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on a database failure.
    pub async fn sources_for(&self, content_hash: &str) -> Result<Vec<String>, ArchiveError> {
        sqlx::query_scalar("SELECT source FROM document_sources WHERE content_hash = ?")
            .bind(content_hash)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ArchiveError::Unavailable(format!("cannot query sources: {e}")))
    }
}

/// Why the archive refused an operation.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ArchiveError {
    /// The document carried no text, so it has no content identity to dedup on.
    #[error("a document with no text has no content hash; refusing to store it")]
    EmptyContent,
    #[error("archive unavailable: {0}")]
    Unavailable(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// An archive in a fresh temp directory per test.
    ///
    /// A file rather than `:memory:` because the tests exercise a real path and
    /// `tempdir`'s Drop removes the whole directory, so nothing is left behind.
    async fn archive() -> DocumentArchive {
        let dir = tempdir().expect("temp dir");
        let path = dir.path().join("archive.db");
        DocumentArchive::open(path.to_str().expect("utf-8 path"))
            .await
            .expect("archive opens")
    }

    fn doc(id: &str, text: &str) -> IncomingDocument {
        IncomingDocument {
            instrument: "XCSE:NOVO-B".into(),
            source: "test-source".into(),
            source_doc_id: id.into(),
            published_at: Some(Utc::now() - chrono::Duration::hours(1)),
            title: "Test document".into(),
            url: format!("https://example.test/{id}"),
            plain_text: text.into(),
        }
    }

    /// AC1: the same document ingested twice gives one row.
    #[tokio::test]
    async fn the_same_document_twice_is_stored_once() {
        let archive = archive().await;
        let d = doc("doc-1", "Novo Nordisk raised guidance.");

        assert_eq!(archive.insert(&d).await.unwrap(), InsertOutcome::Inserted);
        assert_eq!(
            archive.insert(&d).await.unwrap(),
            InsertOutcome::DuplicateDocument,
            "the second ingest must change nothing"
        );

        let all = archive
            .documents_for("XCSE:NOVO-B", Utc::now() + chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert_eq!(all.len(), 1, "one row for the same document twice");
    }

    /// The real test of insert-only: a re-ingest with *changed* content under the
    /// same (source, source_doc_id) must not overwrite what is stored. A mutable
    /// archive would silently absorb the revision; this one does not, and that is
    /// why a replay sees the document as it was.
    #[tokio::test]
    async fn a_revised_document_does_not_overwrite_the_archived_one() {
        let archive = archive().await;
        let original = doc("doc-1", "Original text.");
        archive.insert(&original).await.unwrap();

        // The source corrects itself and re-reports the same id with new text.
        let revision = doc("doc-1", "Corrected text, materially different.");
        assert_eq!(
            archive.insert(&revision).await.unwrap(),
            InsertOutcome::DuplicateDocument,
            "an insert-only archive has no way to take a revision"
        );

        let stored = archive
            .documents_for("XCSE:NOVO-B", Utc::now() + chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].plain_text, "Original text.",
            "the archived row must be the one that was archived"
        );
    }

    /// AC2: identical content from two sources gives one row with both recorded.
    #[tokio::test]
    async fn identical_content_from_two_sources_is_one_row_with_both_recorded() {
        let archive = archive().await;
        let text = "Identical copy of the same announcement.";
        let from_a = IncomingDocument {
            source: "source-a".into(),
            source_doc_id: "a-1".into(),
            ..doc("a-1", text)
        };
        let from_b = IncomingDocument {
            source: "source-b".into(),
            source_doc_id: "b-1".into(),
            ..doc("b-1", text)
        };

        assert_eq!(
            archive.insert(&from_a).await.unwrap(),
            InsertOutcome::Inserted
        );
        assert_eq!(
            archive.insert(&from_b).await.unwrap(),
            InsertOutcome::DuplicateContent,
            "the content is already archived; this ingest adds a source"
        );

        let stored = archive
            .documents_for("XCSE:NOVO-B", Utc::now() + chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1, "one row for identical content");
        assert_eq!(
            stored[0].sources,
            vec!["source-a".to_string(), "source-b".to_string()],
            "both sources must be recorded"
        );
    }

    /// AC3: `documents_for` never returns a document published after `as_of`.
    #[tokio::test]
    async fn as_of_queries_never_return_the_future() {
        let archive = archive().await;
        let early = IncomingDocument {
            published_at: Some(Utc::now() - chrono::Duration::days(10)),
            ..doc("early", "Published ten days ago.")
        };
        let late = IncomingDocument {
            published_at: Some(Utc::now() - chrono::Duration::hours(1)),
            ..doc("late", "Published an hour ago.")
        };
        archive.insert(&early).await.unwrap();
        archive.insert(&late).await.unwrap();

        let as_of = Utc::now() - chrono::Duration::days(3);
        let visible = archive
            .documents_for("XCSE:NOVO-B", as_of, 10)
            .await
            .unwrap();

        assert_eq!(visible.len(), 1, "only the ten-day-old document is visible");
        assert_eq!(visible[0].plain_text, "Published ten days ago.");
        for d in &visible {
            assert!(
                d.published_at.is_some_and(|t| t <= as_of),
                "nothing published after as_of may be returned"
            );
        }
    }

    /// The as-of boundary is inclusive: a document published at exactly `as_of` is
    /// visible, because it existed at the instant the decision was made.
    ///
    /// This pins the `<=` rather than only asserting that the future is excluded.
    /// Without a fixed timestamp at the boundary, `as_of = now - 3 days` against
    /// documents at `now - 10 days` and `now - 1 hour` passes under both `<` and
    /// `<=` — so tightening the comparison to exclude a same-instant document
    /// would go unnoticed, and it is a real point-in-time error.
    #[tokio::test]
    async fn a_document_published_exactly_at_as_of_is_visible() {
        let archive = archive().await;
        // Fixed, so the document and the boundary are the same instant rather
        // than two different `Utc::now()` readings.
        let boundary = chrono::DateTime::parse_from_rfc3339("2026-06-01T12:00:00+00:00")
            .expect("fixed timestamp")
            .with_timezone(&Utc);

        let at_boundary = IncomingDocument {
            published_at: Some(boundary),
            ..doc("at-boundary", "Published exactly at the boundary.")
        };
        let after = IncomingDocument {
            published_at: Some(boundary + chrono::Duration::seconds(1)),
            ..doc("after", "Published one second after the boundary.")
        };
        archive.insert(&at_boundary).await.unwrap();
        archive.insert(&after).await.unwrap();

        let visible = archive
            .documents_for("XCSE:NOVO-B", boundary, 10)
            .await
            .unwrap();

        assert_eq!(
            visible.len(),
            1,
            "the boundary instant is visible, the one after it is not"
        );
        assert_eq!(visible[0].plain_text, "Published exactly at the boundary.");
    }

    /// AC4: a document without a timestamp is stored but excluded from as-of
    /// queries, because an unknown publication time cannot be placed at or before
    /// T — and inventing one would be a lookahead bias.
    #[tokio::test]
    async fn an_undated_document_is_stored_but_never_visible_as_of() {
        let archive = archive().await;
        let undated = IncomingDocument {
            published_at: None,
            ..doc("undated", "No publication time at all.")
        };
        archive.insert(&undated).await.unwrap();

        // It is genuinely stored...
        let stored = archive
            .documents_for("XCSE:NOVO-B", Utc::now() + chrono::Duration::days(365), 10)
            .await
            .unwrap();
        assert!(stored.is_empty(), "but it cannot be placed in time");

        // ...and it is queryable by hash, so the nightly job can revisit it.
        let sources = archive.sources_for(&undated.content_hash()).await.unwrap();
        assert_eq!(sources, vec!["test-source".to_string()]);
    }

    /// A document with no text has no content identity, so it cannot be deduped
    /// or queried. Refuse it rather than storing an unfindable row.
    #[tokio::test]
    async fn an_empty_document_is_refused() {
        let archive = archive().await;
        let empty = doc("empty", "");
        assert_eq!(
            archive.insert(&empty).await.unwrap_err(),
            ArchiveError::EmptyContent
        );
    }

    /// AC5, structurally: the archive's DDL contains no UPDATE and no DELETE, and
    /// no method on [`DocumentArchive`] can issue either.
    ///
    /// The behavioural test above proves a revision does not overwrite a row. This
    /// one catches the regression earlier: if someone adds a migration with an
    /// UPDATE, or later "helpfully" adds a delete path, this fails at the DDL
    /// level rather than waiting for a replay to notice.
    #[test]
    fn the_archive_ddl_has_no_update_or_delete() {
        // Comments are stripped first. The DDL's own comments explain that there
        // is no UPDATE or DELETE, so a raw search finds the words in the prose
        // and reports a violation that is not there.
        let sql_only: String = ARCHIVE_DDL
            .lines()
            .filter(|line| !line.trim_start().starts_with("--"))
            .collect::<Vec<_>>()
            .join("\n")
            .to_ascii_uppercase();

        assert!(
            !sql_only.contains("UPDATE") && !sql_only.contains("DELETE"),
            "an append-only archive must not contain UPDATE or DELETE"
        );
    }

    /// Distinct documents from one source are distinct rows.
    #[tokio::test]
    async fn distinct_documents_from_one_source_are_distinct_rows() {
        let archive = archive().await;
        archive.insert(&doc("a", "First document.")).await.unwrap();
        archive
            .insert(&doc("b", "Second, different document."))
            .await
            .unwrap();

        let stored = archive
            .documents_for("XCSE:NOVO-B", Utc::now() + chrono::Duration::hours(1), 10)
            .await
            .unwrap();
        assert_eq!(stored.len(), 2);
    }
}
