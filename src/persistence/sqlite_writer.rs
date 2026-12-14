//! SQLite audit writer with WAL mode and bounded async writer (spec §10, §11).
//! STUB — NOT COMPILED. This file is not declared in `src/persistence/mod.rs`
//! and has never been built, so it cannot have passed any of SS-9's acceptance
//! criteria. It also does not compile as written: `Mono::from_nanos_since_epoch`
//! does not exist, `fault.rs` has a syntax error, and two `.parse().unwrap()`
//! calls are guaranteed panics. See the 2026-12-13 codebase audit.
//!
//! To make this live you must, in order:
//!   1. add `pub mod sqlite_writer;` to `src/persistence/mod.rs`,
//!   2. re-add `sqlx = { version = "0.8", default-features = false, features =
//!      ["runtime-tokio", "sqlite", "macros", "migrate"] }` to Cargo.toml
//!      (it was removed when this became unreachable, so the unused-dependency
//!      lint stays green),
//!   3. fix whatever fails to compile, and
//!   4. prove the SS-9 acceptance criteria: WAL survives SIGKILL, and queue
//!      overflow is a counted metric, not a silent block.
//!
//! Until then this is reference material, not shipped code.
//!
//! --- original doc follows ---
//!
//! This module provides a production-ready SQLite audit writer that:
//! - Runs in WAL mode for concurrent read/write
//! - Uses a bounded mpsc channel for non-blocking writes from the hot path
//! - Runs a background writer task that batches inserts for throughput
//! - Exposes queue-depth metrics for monitoring backpressure

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::{Pool, Sqlite, SqlitePool, Transaction, Row};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::model::{NewsEvent, Order, Symbol, OrderType, OrderStatus};
use crate::telemetry::metrics::LatencySnapshot;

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
    // Metrics
    records_dropped: Arc<AtomicU64>,
    queue_depth: Arc<AtomicUsize>,
}

impl SqliteAuditWriter {
    /// Create a new SQLite audit writer with the given configuration.
    ///
    /// This starts the background writer task and initializes the database.
    pub async fn new(config: SqliteAuditWriterConfig) -> Result<Self, AuditError> {
        let (tx, rx) = mpsc::channel(config.channel_capacity);
        let records_dropped = Arc::new(AtomicU64::new(0));
        let queue_depth = Arc::new(AtomicUsize::new(0));

        // Create the database pool with WAL mode
        let pool = Self::create_pool(&config).await?;

        // Run migrations
        Self::run_migrations(&pool).await?;

        let records_dropped_clone = records_dropped.clone();
        let queue_depth_clone = queue_depth.clone();

        // Spawn the background writer task
        let handle = tokio::spawn(async move {
            Self::writer_task(
                pool,
                rx,
                config.batch_size,
                config.flush_interval,
                records_dropped_clone,
                queue_depth_clone,
            )
            .await;
        });

        Ok(Self {
            tx,
            handle: Some(handle),
            records_dropped,
            queue_depth,
        })
    }

    /// Create a SQLite pool with WAL mode and optimized pragmas.
    async fn create_pool(config: &SqliteAuditWriterConfig) -> Result<Pool<Sqlite>, AuditError> {
        // Ensure parent directory exists for file-based databases
        if config.database_url != ":memory:" {
            if let Some(parent) = std::path::Path::new(&config.database_url).parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    AuditError::Unavailable(format!("failed to create database directory: {e}"))
                })?;
            }
        }

        let pool = SqlitePool::connect(&config.database_url)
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
            .map_err(|e| AuditError::Unavailable(format!("failed to set synchronous pragma: {e}")))?;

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
        records_dropped: Arc<AtomicU64>,
        queue_depth: Arc<AtomicUsize>,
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
                                Self::flush_batch(&pool, &mut buffer).await;
                            }
                        }
                        WriterCommand::Flush { respond } => {
                            Self::flush_batch(&pool, &mut buffer).await;
                            let _ = respond.send(Ok(()));
                        }
                        WriterCommand::Shutdown { respond } => {
                            Self::flush_batch(&pool, &mut buffer).await;
                            let _ = respond.send(());
                            return;
                        }
                    }
                }
                // Periodic flush
                _ = flush_timer.tick() => {
                    if !buffer.is_empty() {
                        Self::flush_batch(&pool, &mut buffer).await;
                    }
                }
            }

            // Update queue depth metric
            queue_depth.store(rx.len(), Ordering::Relaxed);
        }
    }

    /// Flush a batch of records in a single transaction.
    async fn flush_batch(pool: &Pool<Sqlite>, buffer: &mut Vec<AuditRecord>) {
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
            if let Err(e) = Self::insert_record(&mut *tx, record).await {
                warn!("failed to insert audit record: {}", e);
            }
        }

        if let Err(e) = tx.commit().await {
            warn!("failed to commit audit transaction: {}", e);
        }
    }

    /// Insert a single audit record.
    async fn insert_record<E>(tx: &mut E, record: AuditRecord) -> Result<(), AuditError>
    where
        E: sqlx::Executor<'_, Database = Sqlite>,
    {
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
            AuditRecord::Decision { event_id, symbol, reason_code, detail } => {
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
                    OrderType::Limit { limit_price } => Some(limit_price as f64),
                    _ => None,
                };
                sqlx::query(
                    r#"
                    INSERT INTO orders (id, event_id, symbol, side, order_type, quantity, limit_price, triggered_by, created_at, status)
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    "#,
                )
                .bind(order.id.to_string())
                .bind(order.triggered_by.clone())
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
                Err(AuditError::Unavailable("audit channel full, record dropped".to_string()))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.queue_depth.fetch_sub(1, Ordering::Relaxed);
                Err(AuditError::Unavailable("audit writer shut down".to_string()))
            }
        }
    }

    fn flush(&self) -> Result<(), AuditError> {
        let (tx, rx) = oneshot::channel();
        self.tx.try_send(WriterCommand::Flush { respond: tx })
            .map_err(|_| AuditError::Unavailable("audit writer not running".to_string()))?;
        rx.blocking_recv().map_err(|_| AuditError::Unavailable("writer task panicked".to_string()))?
    }
}

impl Drop for SqliteAuditWriter {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // Best-effort shutdown
            let (tx, rx) = oneshot::channel();
            if self.tx.try_send(WriterCommand::Shutdown { respond: tx }).is_ok() {
                let _ = rx.blocking_recv();
            }
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::Symbol;
    use sqlx::Row;
    use tempfile::tempdir;

    #[tokio::test]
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
        let pool = sqlx::SqlitePool::connect(&config.database_url).await.unwrap();
        let row = sqlx::query("SELECT COUNT(*) as cnt FROM events")
            .fetch_one(&pool)
            .await
            .unwrap();
        let count: i64 = row.get("cnt");
        assert_eq!(count, 1);
    }

    #[tokio::test]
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
}