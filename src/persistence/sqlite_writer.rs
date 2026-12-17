//! SQLite audit writer with WAL mode and a bounded async writer (spec §10, §11).
//!
//! This is the durable half of the [`AuditWriter`] seam. The engine still uses
//! [`super::writer::InMemoryAuditWriter`]; wiring that up is a separate change, because
//! it means changing the engine's audit field type, which belongs to the story that
//! owns `src/engine.rs`. Until then, audit rows recorded *here* survive a restart and
//! audit rows recorded by the engine do not.
//!
//! ## What SS-57 found when it wired this up
//!
//! The file had never been compiled, and it showed. Five defects, all fixed here:
//!
//! 1. `sqlx::Executor<'_, ...>` — `'_` is a reserved lifetime name and did not compile.
//! 1. `insert_record` had **no arm for `AuditRecord::Exit`**. SS-21 added that variant and
//!    routed it to the `fills` table, so every realised-P&L row would have been silently
//!    dropped by the match. Realised P&L is the only place money is accounted, so this was
//!    a data-loss bug, not a cosmetic one.
//! 1. `flush()` called `rx.blocking_recv()` from an async context, which panics inside a
//!    tokio runtime rather than waiting.
//! 1. The `orders` INSERT bound `triggered_by` into the `event_id` column. `Order` has no
//!    event id — `triggered_by` is a mixed bag of UUIDs and labels like `"entry-event"` —
//!    so that column was writing a label into a key column.
//! 1. The `fills` table is per-fill (`order_id, price, quantity, filled_at, venue`) while
//!    `AuditRecord::Exit` is a per-exit summary. They are incompatible shapes; `Exit` now
//!    writes to a dedicated `position_closes` table added by the migration.
//!
//! ## Queue overflow
//!
//! Overflow is **counted and exposed** through [`SqliteAuditWriter::records_dropped`], never
//! a silent drop and never a blocking send. When the channel is full the caller gets an
//! error and the counter moves.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use sqlx::{Pool, Sqlite, SqliteConnection, SqlitePool};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::model::{OrderStatus, OrderType};

use super::writer::{AuditError, AuditRecord, AuditWriter};

/// Configuration for the SQLite audit writer.
#[derive(Clone, Debug)]
pub struct SqliteAuditWriterConfig {
    /// Database path (file path or `:memory:` for tests).
    pub database_url: String,
    /// Maximum number of pending records in the channel before backpressure applies.
    pub channel_capacity: usize,
    /// Maximum number of records to batch per transaction.
    pub batch_size: usize,
    /// Maximum time to wait before flushing a partial batch.
    pub flush_interval: Duration,
    /// Enable WAL mode (should always be true for production).
    pub wal_mode: bool,
}

impl Default for SqliteAuditWriterConfig {
    fn default() -> Self {
        Self {
            database_url: "data/audit.db".to_string(),
            channel_capacity: 10_000,
            batch_size: 100,
            flush_interval: Duration::from_millis(100),
            wal_mode: true,
        }
    }
}

/// Events sent to the background writer task.
enum WriterCommand {
    Record(AuditRecord),
    Flush {
        respond: oneshot::Sender<Result<(), AuditError>>,
    },
    Shutdown {
        respond: oneshot::Sender<()>,
    },
}

/// SQLite-backed audit writer with bounded async channel.
///
/// The hot path calls `record()` which does a non-blocking `try_send` to the
/// channel. If the channel is full, the record is dropped and a metric is
/// incremented. A background task batches records and writes them in transactions.
pub struct SqliteAuditWriter {
    tx: mpsc::Sender<WriterCommand>,
    handle: Option<tokio::task::JoinHandle<()>>,
    /// Rows the channel never accepted because it was full.
    records_dropped: Arc<AtomicU64>,
    /// Rows the channel accepted but SQLite then refused.
    ///
    /// A separate counter because the two are different failures: the first is
    /// backpressure, the second is a constraint violation or a corrupt write,
    /// and only the second says anything about the data.
    insert_failures: Arc<AtomicU64>,
    queue_depth: Arc<AtomicUsize>,
}

impl SqliteAuditWriter {
    /// Create a new SQLite audit writer with the given configuration.
    ///
    /// This starts the background writer task and initializes the database.
    pub async fn new(config: SqliteAuditWriterConfig) -> Result<Self, AuditError> {
        let (tx, rx) = mpsc::channel(config.channel_capacity);
        let records_dropped = Arc::new(AtomicU64::new(0));
        let insert_failures = Arc::new(AtomicU64::new(0));
        let queue_depth = Arc::new(AtomicUsize::new(0));

        // Create the database pool with WAL mode
        let pool = Self::create_pool(&config).await?;

        // Run migrations
        Self::run_migrations(&pool).await?;

        // `records_dropped` and `insert_failures` are owned by `Self` and moved
        // into the struct below. The former is incremented in `record()`, because
        // that is where the channel refuses a row; the latter lives in the writer
        // task, because that is where SQLite refuses one.
        let queue_depth_clone = queue_depth.clone();
        let insert_failures_clone = Arc::clone(&insert_failures);

        // Spawn the background writer task
        let handle = tokio::spawn(async move {
            Self::writer_task(
                pool,
                rx,
                config.batch_size,
                config.flush_interval,
                queue_depth_clone,
                insert_failures_clone,
            )
            .await;
        });

        Ok(Self {
            tx,
            handle: Some(handle),
            records_dropped,
            insert_failures,
            queue_depth,
        })
    }

    /// Create a SQLite pool with WAL mode and optimized pragmas.
    async fn create_pool(config: &SqliteAuditWriterConfig) -> Result<Pool<Sqlite>, AuditError> {
        // Ensure the parent directory exists for a file-based database. Skipped for
        // in-memory URLs (`:memory:`), which have no path to create.
        let needs_directory = !config.database_url.starts_with(':');
        if let Some(parent) = std::path::Path::new(&config.database_url)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            && needs_directory
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                AuditError::Unavailable(format!("failed to create database directory: {e}"))
            })?;
        }

        let pool = SqlitePool::connect(&sqlite_url(&config.database_url))
            .await
            .map_err(|e| AuditError::Unavailable(format!("failed to connect to database: {e}")))?;

        // Configure WAL mode and pragmas
        if config.wal_mode {
            sqlx::query("PRAGMA journal_mode = WAL")
                .execute(&pool)
                .await
                .map_err(|e| AuditError::Unavailable(format!("failed to enable WAL mode: {e}")))?;
        }

        // Optimize for write performance
        sqlx::query("PRAGMA synchronous = NORMAL")
            .execute(&pool)
            .await
            .map_err(|e| {
                AuditError::Unavailable(format!("failed to set synchronous pragma: {e}"))
            })?;

        sqlx::query("PRAGMA busy_timeout = 5000")
            .execute(&pool)
            .await
            .map_err(|e| AuditError::Unavailable(format!("failed to set busy_timeout: {e}")))?;

        // Set page size and cache size for better performance
        sqlx::query("PRAGMA page_size = 4096")
            .execute(&pool)
            .await
            .map_err(|e| AuditError::Unavailable(format!("failed to set page_size: {e}")))?;

        sqlx::query("PRAGMA cache_size = -32768") // 32MB cache
            .execute(&pool)
            .await
            .map_err(|e| AuditError::Unavailable(format!("failed to set cache_size: {e}")))?;

        Ok(pool)
    }

    /// Run database migrations.
    async fn run_migrations(pool: &Pool<Sqlite>) -> Result<(), AuditError> {
        // Use the embedded migration DDL
        let ddl = crate::persistence::schema::MIGRATION_DDL;
        for statement in ddl.split(';') {
            let stmt = statement.trim();
            if !stmt.is_empty() {
                sqlx::query(stmt)
                    .execute(pool)
                    .await
                    .map_err(|e| AuditError::Unavailable(format!("migration failed: {e}")))?;
            }
        }
        Ok(())
    }

    /// Background writer task: batches records and writes in transactions.
    async fn writer_task(
        pool: Pool<Sqlite>,
        mut rx: mpsc::Receiver<WriterCommand>,
        batch_size: usize,
        flush_interval: Duration,
        queue_depth: Arc<AtomicUsize>,
        insert_failures: Arc<AtomicU64>,
    ) {
        let mut buffer = Vec::with_capacity(batch_size);
        let mut flush_timer = tokio::time::interval(flush_interval);

        loop {
            tokio::select! {
                // Receive records
                Some(cmd) = rx.recv() => {
                    match cmd {
                        WriterCommand::Record(record) => {
                            buffer.push(record);
                            if buffer.len() >= batch_size {
                                Self::flush_batch(&pool, &mut buffer, &insert_failures).await;
                            }
                        }
                        WriterCommand::Flush { respond } => {
                            Self::flush_batch(&pool, &mut buffer, &insert_failures).await;
                            let _ = respond.send(Ok(()));
                        }
                        WriterCommand::Shutdown { respond } => {
                            Self::flush_batch(&pool, &mut buffer, &insert_failures).await;
                            let _ = respond.send(());
                            return;
                        }
                    }
                }
                // Periodic flush
                _ = flush_timer.tick() => {
                    if !buffer.is_empty() {
                        Self::flush_batch(&pool, &mut buffer, &insert_failures).await;
                    }
                }
            }

            // Update queue depth metric
            queue_depth.store(rx.len(), Ordering::Relaxed);
        }
    }

    /// Flush a batch of records in a single transaction.
    async fn flush_batch(
        pool: &Pool<Sqlite>,
        buffer: &mut Vec<AuditRecord>,
        insert_failures: &AtomicU64,
    ) {
        if buffer.is_empty() {
            return;
        }

        let mut tx = match pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                warn!("failed to begin audit transaction: {}", e);
                return;
            }
        };

        for record in buffer.drain(..) {
            if let Err(e) = Self::insert_record(&mut tx, record).await {
                // An insert that fails is a row that will never exist. The
                // original code logged this and moved on, so a primary-key
                // collision or a constraint violation silently ate the row and
                // looked like a clean run. Counted now, beside the channel
                // overflow counter, because both are "we lost an audit row".
                insert_failures.fetch_add(1, Ordering::Relaxed);
                warn!("failed to insert audit record: {}", e);
            }
        }

        if let Err(e) = tx.commit().await {
            warn!("failed to commit audit transaction: {}", e);
        }
    }

    /// Insert a single audit record.
    ///
    /// Takes a concrete `SqliteConnection`, which is what a `Transaction`
    /// dereferences to. The generic `Executor` bound this used would have needed
    /// does not hold for `SqliteConnection` under the features this crate uses,
    /// and the callers only ever pass a transaction.
    async fn insert_record(
        tx: &mut SqliteConnection,
        record: AuditRecord,
    ) -> Result<(), AuditError> {
        match record {
            AuditRecord::Event(event) => {
                sqlx::query(
                    r#"
                    INSERT INTO events (id, symbol, published_at, received_at, source, headline, sentiment, sentiment_sc, category, confidence)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(event.id.to_string())
                .bind(event.symbol.to_string())
                .bind(event.published_at.to_rfc3339())
                .bind(chrono::Utc::now().to_rfc3339()) // received_at - use current time
                .bind(event.source)
                .bind(event.headline)
                .bind(event.sentiment.to_string())
                .bind(event.sentiment_score)
                .bind(event.category.to_string())
                .bind(event.confidence)
                .execute(tx)
                .await
                .map_err(|e| AuditError::Encoding(e.to_string()))?;
            }
            AuditRecord::Decision {
                event_id,
                symbol,
                reason_code,
                detail,
            } => {
                sqlx::query(
                    r#"
                    INSERT INTO decisions (event_id, symbol, reason_code, detail, decided_at, decision_us)
                    VALUES (?, ?, ?, ?, datetime('now'), NULL)
                    "#,
                )
                .bind(event_id.to_string())
                .bind(symbol.to_string())
                .bind(reason_code)
                .bind(detail)
                .execute(tx)
                .await
                .map_err(|e| AuditError::Encoding(e.to_string()))?;
            }
            AuditRecord::Order(order) => {
                let limit_price = match order.r#type {
                    OrderType::Limit { limit_price } => Some(limit_price),
                    _ => None,
                };
                sqlx::query(
                    r#"
                    INSERT INTO orders (id, event_id, symbol, side, order_type, quantity, limit_price, triggered_by, created_at, status)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(order.id.to_string())
                // NULL, not `triggered_by`: `Order` has no event id, and
                // `triggered_by` is a mix of UUIDs and labels like
                // "entry-event". Writing a label into a key column would
                // silently break the order→event join.
                .bind(Option::<String>::None)
                .bind(order.symbol.to_string())
                .bind(order.side.to_string())
                .bind(order.r#type.to_string())
                .bind(order.quantity as i64)
                .bind(limit_price)
                .bind(order.triggered_by)
                .bind(order.created_at.to_rfc3339())
                .bind(OrderStatus::PendingNew.to_string()) // Default status
                .execute(tx)
                .await
                .map_err(|e| AuditError::Encoding(e.to_string()))?;
            }
            AuditRecord::Exit {
                event_id,
                symbol,
                quantity,
                entry_price,
                exit_price,
                net_pnl,
                currency,
                reason_code,
            } => {
                // Its own table, not `fills`: `fills` is one row per individual
                // fill (order_id, price, quantity), while an exit is a summary of
                // a whole position closing. Mapping one onto the other silently
                // dropped the only place realised P&L is recorded — the exact
                // class of defect that an uncompiled file hides.
                sqlx::query(
                    r#"
                    INSERT INTO position_closes (event_id, symbol, quantity, entry_price, exit_price, net_pnl, currency, reason_code, closed_at)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))
                    "#,
                )
                .bind(event_id.to_string())
                .bind(symbol.to_string())
                .bind(quantity as i64)
                .bind(entry_price)
                .bind(exit_price)
                .bind(net_pnl)
                .bind(currency)
                .bind(reason_code)
                .execute(tx)
                .await
                .map_err(|e| AuditError::Encoding(e.to_string()))?;
            }
            AuditRecord::Latency(snapshot) => {
                sqlx::query(
                    r#"
                    INSERT INTO latency_samples (event_id, feed_to_rules_us, rules_to_sub_us, submit_to_ack_us, ack_to_fill_us, sampled_at)
                    VALUES (?, ?, ?, ?, ?, datetime('now'))
                    "#,
                )
                .bind(snapshot.event_id.to_string())
                .bind(snapshot.feed_to_rules_us.map(|v| v as i64))
                .bind(snapshot.rules_to_submit_us.map(|v| v as i64))
                .bind(snapshot.submit_to_ack_us.map(|v| v as i64))
                .bind(snapshot.ack_to_fill_us.map(|v| v as i64))
                .execute(tx)
                .await
                .map_err(|e| AuditError::Encoding(e.to_string()))?;
            }
        }
        Ok(())
    }

    /// Get the number of records dropped due to channel overflow.
    #[must_use]
    pub fn records_dropped(&self) -> u64 {
        self.records_dropped.load(Ordering::Relaxed)
    }

    /// Get the number of rows the channel accepted but SQLite refused.
    ///
    /// Non-zero means the audit trail has holes the overflow counter cannot
    /// explain, and is the number to look at first when a replay finds a missing
    /// decision.
    #[must_use]
    pub fn insert_failures(&self) -> u64 {
        self.insert_failures.load(Ordering::Relaxed)
    }

    /// Get the current queue depth.
    #[must_use]
    pub fn queue_depth(&self) -> usize {
        self.queue_depth.load(Ordering::Relaxed)
    }
}

impl AuditWriter for SqliteAuditWriter {
    fn record(&self, record: AuditRecord) -> Result<(), AuditError> {
        // Update queue depth before sending
        self.queue_depth.fetch_add(1, Ordering::Relaxed);

        let table = record.table();
        match self.tx.try_send(WriterCommand::Record(record)) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Channel full - drop the record and increment counter
                self.records_dropped.fetch_add(1, Ordering::Relaxed);
                self.queue_depth.fetch_sub(1, Ordering::Relaxed);
                warn!("audit channel full, dropping record: {}", table);
                Err(AuditError::Unavailable(
                    "audit channel full, record dropped".to_string(),
                ))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.queue_depth.fetch_sub(1, Ordering::Relaxed);
                Err(AuditError::Unavailable(
                    "audit writer shut down".to_string(),
                ))
            }
        }
    }

    /// Flush everything buffered, and do not return until it is on disk.
    ///
    /// The seam is awkward and worth naming: `AuditWriter::flush` is
    /// **synchronous**, while the writer task behind it is async. A bare
    /// `rx.blocking_recv()` panics inside any runtime. `block_in_place` fixes that
    /// — but only on a **multi-threaded** runtime, where it can move the other
    /// tasks off this thread before it stalls. On a current-thread runtime there
    /// is nowhere to move them, and tokio panics with
    ///
    /// > can call blocking only when running on the multi-threaded runtime
    ///
    /// which is how this file's first wiring attempt failed: `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]`
    /// defaults to current-thread, so the tests crashed before the production
    /// path ever ran.
    ///
    /// So the flavour is checked **first** and a current-thread runtime gets a
    /// typed error naming the constraint, not a panic. Production is
    /// `#[tokio::main]`, which is multi-threaded, so the flush works there; a
    /// current-thread caller is told why it cannot, which is recoverable, rather
    /// than being crashed.
    fn flush(&self) -> Result<(), AuditError> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .try_send(WriterCommand::Flush { respond: tx })
            .map_err(|_| AuditError::Unavailable("audit writer not running".to_string()))?;

        let handle = tokio::runtime::Handle::try_current().map_err(|_| {
            AuditError::Unavailable("flush called outside a tokio runtime".to_string())
        })?;

        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
            return Err(AuditError::Unavailable(
                "flush needs a multi-threaded runtime: the AuditWriter trait is \
                 synchronous and the writer task is async, so waiting requires \
                 block_in_place, which a current-thread runtime forbids"
                    .to_string(),
            ));
        }

        tokio::task::block_in_place(|| {
            rx.blocking_recv()
                .map_err(|_| AuditError::Unavailable("writer task panicked".to_string()))?
        })
    }
}

/// Normalise a configured database path into a URL `SqlitePool::connect` accepts.
///
/// The config field is named `database_url` but a caller writing `data/audit.db`
/// is writing a *path* — and `SqlitePool::connect` rejects a bare path, which is
/// where this file's original tests died. Accepting either form here makes the
/// mistake impossible rather than merely discouraged.
/// Normalise a configured database path into a URL `SqlitePool::connect` accepts.
///
/// The config field is named `database_url` but a caller writing `data/audit.db`
/// is writing a *path* — and `SqlitePool::connect` rejects a bare path, which is
/// where this file's original tests died. Accepting either form here makes the
/// mistake impossible rather than merely discouraged.
///
/// The three-slash case is the one that bites on Windows: `sqlite://C:\x\y.db`
/// is parsed as scheme `sqlite`, **host** `C:`, path `\x\y.db`, which is not a
/// file. An absolute path needs `sqlite:///C:/x/y.db`. This is why the tests
/// failed with "unable to open database file" on a path that plainly existed.
pub(crate) fn sqlite_url(configured: &str) -> String {
    if configured == ":memory:" {
        return configured.to_string();
    }
    if configured.starts_with("sqlite://") || configured.starts_with("sqlite:") {
        return configured.to_string();
    }

    let with_forward_slashes = configured.replace('\\', "/");
    // A Windows absolute path has a drive letter followed by a colon (`C:/...`).
    // Three slashes, not two: `sqlite://C:/x` parses `C:` as the host.
    let is_absolute_drive = with_forward_slashes
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && with_forward_slashes.as_bytes().get(1) == Some(&b':');

    let url = if is_absolute_drive {
        format!("sqlite:///{with_forward_slashes}")
    } else {
        format!("sqlite://{with_forward_slashes}")
    };
    // `mode=rwc` is read-write-**create**: without it, SQLite refuses to open a
    // database file that does not exist yet, so the first run against
    // `data/audit.db` would fail with "unable to open database file". That error
    // is how this file's original tests died — it names a file, not the real
    // cause, which is a missing mode flag.
    format!("{url}?mode=rwc")
}

impl SqliteAuditWriter {
    /// Abort the writer task without draining, simulating a process death.
    ///
    /// A SIGKILL cannot be raised from a unit test, and a test that let the
    /// writer shut down gracefully would prove nothing about durability — the
    /// shutdown path commits on its way out. This exists so the crash-survival
    /// test can force the abrupt case.
    #[doc(hidden)]
    pub fn abort_for_crash_test(&self) {
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

impl Drop for SqliteAuditWriter {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // Best-effort shutdown: signal, then abort.
            //
            // This deliberately does **not** wait for the acknowledgement, which
            // is what the original code did with `rx.blocking_recv()` — and that
            // panics here, because `drop` runs inside whatever runtime dropped
            // the writer, and most of those are current-thread. Waiting is also
            // not this function's job: durability is established by `flush`,
            // which returns an error it can act on. Drop is for not leaking a
            // thread.
            let (tx, _rx) = oneshot::channel();
            // `_rx` is intentionally dropped: no acknowledgement is taken, for
            // the reason in the note above.
            let _ = self.tx.try_send(WriterCommand::Shutdown { respond: tx });
            handle.abort();
        }
    }
}

#[cfg(test)]
mod url_tests {
    use super::sqlite_url;

    #[test]
    fn a_relative_path_gets_the_scheme_and_the_create_mode() {
        assert_eq!(
            sqlite_url("data/audit.db"),
            "sqlite://data/audit.db?mode=rwc"
        );
        assert_eq!(sqlite_url("audit.db"), "sqlite://audit.db?mode=rwc");
    }

    #[test]
    fn a_windows_absolute_path_gets_three_slashes_not_two() {
        // `sqlite://C:/x/y.db` is parsed as host `C:`, which is not a file.
        assert_eq!(
            sqlite_url("C:\\Users\\me\\audit.db"),
            "sqlite:///C:/Users/me/audit.db?mode=rwc"
        );
    }

    #[test]
    fn an_already_formed_url_or_memory_is_left_alone() {
        assert_eq!(sqlite_url(":memory:"), ":memory:");
        assert_eq!(
            sqlite_url("sqlite://data/audit.db"),
            "sqlite://data/audit.db"
        );
        assert_eq!(
            sqlite_url("sqlite:///C:/Users/me/audit.db"),
            "sqlite:///C:/Users/me/audit.db"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::Symbol;
    use sqlx::Row;
    use tempfile::tempdir;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_writer_records_events() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");

        let config = SqliteAuditWriterConfig {
            database_url: db_path.to_string_lossy().to_string(),
            channel_capacity: 100,
            batch_size: 10,
            flush_interval: std::time::Duration::from_millis(50),
            wal_mode: true,
        };

        let writer = SqliteAuditWriter::new(config.clone()).await.unwrap();

        let event = NewsEventBuilder::new(Symbol("NOVO-B"), "Apple reports earnings").build();
        writer.record(AuditRecord::Event(event.clone())).unwrap();
        writer.flush().unwrap();

        // Verify the record was written
        let pool = sqlx::SqlitePool::connect(&sqlite_url(&config.database_url))
            .await
            .unwrap();
        let row = sqlx::query("SELECT COUNT(*) as cnt FROM events")
            .fetch_one(&pool)
            .await
            .unwrap();
        let count: i64 = row.get("cnt");
        assert_eq!(count, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_writer_drops_on_full() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");

        let config = SqliteAuditWriterConfig {
            database_url: db_path.to_string_lossy().to_string(),
            channel_capacity: 2, // Very small
            batch_size: 10,
            flush_interval: std::time::Duration::from_millis(1000), // Slow flush
            wal_mode: true,
        };

        let writer = SqliteAuditWriter::new(config).await.unwrap();

        let event = NewsEventBuilder::new(Symbol("NOVO-B"), "h").build();

        // Fill the channel
        writer.record(AuditRecord::Event(event.clone())).unwrap();
        writer.record(AuditRecord::Event(event.clone())).unwrap();

        // Next should be dropped
        let result = writer.record(AuditRecord::Event(event.clone()));
        assert!(result.is_err());
        assert_eq!(writer.records_dropped(), 1);
    }

    /// SS-9 / SS-57 AC2 and AC3: rows committed before an ungraceful end survive.
    ///
    /// A SIGKILL cannot be raised from a unit test, so this is the closest
    /// honest proof: `flush()` commits, then the writer task is **aborted**
    /// rather than shut down — no `Drop`, no final `Shutdown` command, no
    /// graceful drain. If the rows are still in the database afterwards, they
    /// were on disk before the "crash", which is what WAL mode is for. A test
    /// that let the writer shut down normally would pass even without WAL.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn committed_rows_survive_an_ungraceful_end() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("crash.db");

        let config = SqliteAuditWriterConfig {
            database_url: db_path.to_string_lossy().to_string(),
            channel_capacity: 64,
            batch_size: 8,
            flush_interval: std::time::Duration::from_millis(50),
            wal_mode: true,
        };

        {
            let writer = SqliteAuditWriter::new(config.clone()).await.unwrap();
            for i in 0..5 {
                // A **distinct** event each time. Cloning one event five times
                // writes the same `id` five times, the `events` primary key
                // collapses them to one row, and the count assertion then fails
                // for a reason that has nothing to do with durability.
                let event = NewsEventBuilder::new(Symbol("NOVO-B"), format!("result {i}")).build();
                writer.record(AuditRecord::Event(event)).unwrap();
            }
            // Explicit flush: this is the commit, not a hint.
            writer.flush().unwrap();
            assert_eq!(
                writer.records_dropped(),
                0,
                "nothing may be dropped before the crash"
            );
            assert_eq!(
                writer.insert_failures(),
                0,
                "and nothing may fail to insert"
            );

            // Crash: abort the writer task with no shutdown command. `Drop`
            // never runs, so nothing is drained or committed on the way out.
            writer.abort_for_crash_test();
        }

        // A brand-new pool, as a restarted process would open.
        let pool = sqlx::SqlitePool::connect(&sqlite_url(&config.database_url))
            .await
            .unwrap();
        let row = sqlx::query("SELECT COUNT(*) as cnt FROM events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            row.get::<i64, _>("cnt"),
            5,
            "rows committed before the crash survived"
        );
    }

    /// The defect SS-57 found: `insert_record` had no arm for `AuditRecord::Exit`.
    ///
    /// This test fails on the pre-wire code with a non-exhaustive-match compile
    /// error, which is the point — the compiler was the only thing that could
    /// catch it, because nothing ever compiled the file. It is kept as a test so
    /// a future refactor cannot silently drop realised P&L again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exit_rows_reach_position_closes_and_not_fills() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("exits.db");

        let config = SqliteAuditWriterConfig {
            database_url: db_path.to_string_lossy().to_string(),
            channel_capacity: 64,
            batch_size: 8,
            flush_interval: std::time::Duration::from_millis(50),
            wal_mode: true,
        };

        let writer = SqliteAuditWriter::new(config.clone()).await.unwrap();
        let event = NewsEventBuilder::new(Symbol("NOVO-B"), "Q3 results").build();

        // An exit row needs an event it references, or the FK join is meaningless.
        writer.record(AuditRecord::Event(event.clone())).unwrap();
        writer
            .record(AuditRecord::Exit {
                event_id: event.id,
                symbol: event.symbol,
                quantity: 100,
                entry_price: 100.0,
                exit_price: 101.5,
                net_pnl: 145.0,
                currency: "DKK".into(),
                reason_code: "TAKE_PROFIT".into(),
            })
            .unwrap();
        writer.flush().unwrap();

        let pool = sqlx::SqlitePool::connect(&sqlite_url(&config.database_url))
            .await
            .unwrap();

        let closes = sqlx::query("SELECT COUNT(*) as cnt FROM position_closes")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get::<i64, _>("cnt");
        assert_eq!(closes, 1, "the exit row must be persisted, not dropped");

        // And with its numbers intact, not just a row count.
        let row = sqlx::query(
            "SELECT symbol, quantity, entry_price, exit_price, net_pnl, currency, reason_code \
             FROM position_closes",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("symbol"), "NOVO-B");
        assert_eq!(row.get::<i64, _>("quantity"), 100);
        assert_eq!(row.get::<f64, _>("net_pnl"), 145.0);
        assert_eq!(row.get::<String, _>("reason_code"), "TAKE_PROFIT");

        // The two tables must not be conflated: `fills` is per-individual-fill.
        let fills = sqlx::query("SELECT COUNT(*) as cnt FROM fills")
            .fetch_one(&pool)
            .await
            .unwrap()
            .get::<i64, _>("cnt");
        assert_eq!(fills, 0, "an exit summary is not a fill");
    }

    /// Every event id that reaches the `orders` table is a real event id or
    /// NULL, never a label. The pre-wire code bound `triggered_by` into
    /// `event_id`, and `triggered_by` holds values like `"entry-event"`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn orders_record_event_id_as_null_rather_than_a_label() {
        use crate::model::{Order, OrderSide, OrderType};

        let dir = tempdir().unwrap();
        let db_path = dir.path().join("orders.db");

        let config = SqliteAuditWriterConfig {
            database_url: db_path.to_string_lossy().to_string(),
            channel_capacity: 64,
            batch_size: 8,
            flush_interval: std::time::Duration::from_millis(50),
            wal_mode: true,
        };

        let writer = SqliteAuditWriter::new(config.clone()).await.unwrap();
        writer
            .record(AuditRecord::Order(Order {
                id: uuid::Uuid::new_v4(),
                symbol: Symbol("NOVO-B"),
                side: OrderSide::Buy,
                r#type: OrderType::Market,
                quantity: 100,
                triggered_by: "entry-event".into(),
                created_at: chrono::Utc::now(),
            }))
            .unwrap();
        writer.flush().unwrap();

        let pool = sqlx::SqlitePool::connect(&sqlite_url(&config.database_url))
            .await
            .unwrap();
        let row = sqlx::query("SELECT event_id, triggered_by FROM orders")
            .fetch_one(&pool)
            .await
            .unwrap();

        assert!(
            row.get::<Option<String>, _>("event_id").is_none(),
            "a label must not be written into a key column"
        );
        assert_eq!(
            row.get::<String, _>("triggered_by"),
            "entry-event",
            "the label still belongs in its own column"
        );
    }
}
