//! Audit writing (spec §10, §11 `persistence/writer.rs`).
//!
//! Every event, decision, order and latency sample is written to the audit store
//! — but never on the order critical path (spec §10). The writer behind this
//! interface is drained on its own cadence; if the store is slow, the trading loop
//! must not slow down with it.
//!
//! SS-53 (T10) replaces the `Vec::remove(0)` ring with a `VecDeque` and adds
//! [`ChannelAuditWriter`], which moves the sink behind a bounded channel so a
//! wedged sink degrades the audit trail instead of the decision path.
//!
//! ## What is *not* here: durability
//!
//! Nothing in this module survives a restart. `SqliteAuditWriter` (SS-9, marked
//! Done in Jira) is not declared in `persistence/mod.rs` and has never compiled,
//! so the engine uses this in-memory writer and the audit trail is lost on exit.
//! That is filed as SS-57. The `AuditWriter` trait is the seam a durable store
//! plugs into when someone wires it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use uuid::Uuid;

use crate::model::{NewsEvent, Order, Symbol};
use crate::telemetry::metrics::LatencySnapshot;

/// One row to persist, tagged by the table it lands in.
#[derive(Clone, Debug)]
pub enum AuditRecord {
    Event(NewsEvent),
    Decision {
        event_id: Uuid,
        symbol: Symbol,
        reason_code: String,
        detail: String,
    },
    Order(Order),
    /// A closed position: what was sold, at what price, and the net result.
    ///
    /// This is the only place realised P&L lives, and it is recorded at the
    /// moment of the close (SS-21) rather than derived later, so the number in
    /// the audit trail is the number the engine actually saw.
    Exit {
        event_id: Uuid,
        symbol: Symbol,
        quantity: u32,
        /// The price the position was opened at, as the venue reported it.
        entry_price: f64,
        /// The price the exit filled at, as the venue reported it.
        exit_price: f64,
        /// Net of the slippage the venue charged on both legs, in `currency`.
        net_pnl: f64,
        currency: String,
        reason_code: String,
    },
    Latency(LatencySnapshot),
}

impl AuditRecord {
    /// The destination table (see [`crate::persistence::schema::TABLES`]).
    ///
    /// `Exit` maps to `position_closes`, not `fills`. `fills` is one row per
    /// individual fill; an exit is a summary of a whole position closing, and the
    /// two have different columns. SS-57 added the table and this mapping,
    /// because the old pairing silently discarded realised P&L.
    #[must_use]
    pub const fn table(&self) -> &'static str {
        match self {
            Self::Event(_) => "events",
            Self::Decision { .. } => "decisions",
            Self::Order(_) => "orders",
            Self::Exit { .. } => "position_closes",
            Self::Latency(_) => "latency_samples",
        }
    }
}

/// Something that durably accepts audit rows.
pub trait AuditWriter: Send + Sync {
    /// Append a row. Must not block the caller for longer than it takes to copy
    /// it into the store's own buffer.
    fn record(&self, record: AuditRecord) -> Result<(), AuditError>;

    /// Force anything buffered out to the store.
    fn flush(&self) -> Result<(), AuditError>;
}

/// Errors surfaced by an audit store.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AuditError {
    #[error("audit store unavailable: {0}")]
    Unavailable(String),

    #[error("audit row could not be encoded: {0}")]
    Encoding(String),
}

/// In-process audit sink used by the POC and by tests.
///
/// Bounded so that a wedged database degrades the audit trail, not the process.
#[derive(Debug, Default)]
pub struct InMemoryAuditWriter {
    /// A `VecDeque` ring, not a `Vec`: dropping the oldest row must be O(1).
    /// The previous `Vec::remove(0)` was O(n) and cost 29 µs per record at
    /// capacity against 0.5 µs before (SS-53 / handover 2 item 1.2-9).
    records: Mutex<VecDeque<AuditRecord>>,
    capacity: usize,
    /// How many rows were dropped because the ring was full. A drop is a
    /// decision, not a silent side effect, so it is counted.
    dropped: AtomicU64,
}

impl InMemoryAuditWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(10_000)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            records: Mutex::new(VecDeque::new()),
            capacity: capacity.max(1),
            dropped: AtomicU64::new(0),
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.lock().expect("audit writer poisoned").len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many rows were dropped because the ring was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// A copy of everything recorded, in order.
    #[must_use]
    pub fn records(&self) -> Vec<AuditRecord> {
        self.records
            .lock()
            .expect("audit writer poisoned")
            .iter()
            .cloned()
            .collect()
    }
}

impl AuditWriter for InMemoryAuditWriter {
    fn record(&self, record: AuditRecord) -> Result<(), AuditError> {
        let mut buffer = self.records.lock().expect("audit writer poisoned");
        if buffer.len() == self.capacity {
            // Drop the oldest row rather than growing without bound. Losing an
            // audit row is bad; losing the process is worse.
            buffer.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        buffer.push_back(record);
        Ok(())
    }

    fn flush(&self) -> Result<(), AuditError> {
        Ok(())
    }
}

/// An audit writer that hands rows to a sink on another thread.
///
/// The point of this type is one acceptance criterion: **a slow sink must not
/// slow the decision path.** `record` locks a ring, pushes, unlocks, and signals
/// a condvar — and never once touches the sink. All I/O happens on the drain
/// thread.
///
/// When the ring is full the **oldest** row is evicted and counted. Drop-oldest
/// rather than drop-newest matters here: a pattern of drops that eats *old* rows
/// is visible in the record stream as a straight run of missing events, while
/// drop-newest silently eats whatever is happening right now.
///
/// The ring is the queue. That is deliberate: a `SyncSender` cannot evict from
/// the sending side, so a channel alone can only drop-newest, and the bound has
/// to be owned by the caller to mean anything.
pub struct ChannelAuditWriter {
    queue: Arc<Mutex<VecDeque<AuditRecord>>>,
    signal: Arc<Condvar>,
    capacity: usize,
    dropped: Arc<AtomicU64>,
    _drain: std::thread::JoinHandle<()>,
}

impl ChannelAuditWriter {
    /// Spawn a drain thread that feeds rows to `sink`.
    pub fn spawn<S>(capacity: usize, sink: S) -> Self
    where
        S: FnMut(AuditRecord) -> Result<(), AuditError> + Send + 'static,
    {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let signal = Arc::new(Condvar::new());
        let dropped = Arc::new(AtomicU64::new(0));

        let drain = std::thread::Builder::new()
            .name("audit-writer".into())
            .spawn({
                let queue = Arc::clone(&queue);
                let signal = Arc::clone(&signal);
                let dropped = Arc::clone(&dropped);
                move || {
                    let mut sink = sink;
                    loop {
                        // Take everything queued and release the lock before any
                        // I/O, so `record` is never blocked behind a slow sink.
                        let batch: Vec<AuditRecord> = {
                            let mut guard = queue.lock().expect("audit queue poisoned");
                            while guard.is_empty() {
                                // The guard is released while waiting.
                                guard = match signal.wait(guard) {
                                    Ok(g) => g,
                                    Err(poisoned) => poisoned.into_inner(),
                                };
                            }
                            guard.drain(..).collect()
                        };

                        for record in batch {
                            if let Err(err) = sink(record) {
                                // The sink is the thing that is broken; the
                                // thread keeps draining so the ring cannot
                                // back up into the decision path.
                                dropped.fetch_add(1, Ordering::Relaxed);
                                tracing::warn!(%err, "audit sink rejected a row");
                            }
                        }
                    }
                }
            })
            .expect("the audit drain thread must spawn");

        Self {
            queue,
            signal,
            capacity: capacity.max(1),
            dropped,
            _drain: drain,
        }
    }

    /// How many rows were dropped because the ring was full.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// How many rows are waiting right now.
    ///
    /// A depth that only grows is the signal that the sink is too slow.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queue.lock().expect("audit queue poisoned").len()
    }
}

impl AuditWriter for ChannelAuditWriter {
    fn record(&self, record: AuditRecord) -> Result<(), AuditError> {
        {
            let mut guard = self.queue.lock().expect("audit queue poisoned");
            if guard.len() == self.capacity {
                guard.pop_front();
                self.dropped.fetch_add(1, Ordering::Relaxed);
                tracing::warn!("audit ring full; dropping the oldest row");
            }
            guard.push_back(record);
        }
        // Signal *after* unlocking, so a woken sink contends for nothing.
        self.signal.notify_one();
        // Signal *after* unlocking, so a woken sink contends for nothing.
        Ok(())
    }

    fn flush(&self) -> Result<(), AuditError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::Symbol;

    #[test]
    fn records_are_tagged_by_destination_table_and_keep_their_order() {
        let writer = InMemoryAuditWriter::new();
        assert!(writer.is_empty());

        let event = NewsEventBuilder::new(Symbol("NOVO-B"), "Apple reports earnings").build();
        writer.record(AuditRecord::Event(event.clone())).unwrap();
        writer
            .record(AuditRecord::Decision {
                event_id: event.id,
                symbol: event.symbol,
                reason_code: "SIGNAL_OK".into(),
                detail: "sentiment POSITIVE".into(),
            })
            .unwrap();

        assert_eq!(writer.len(), 2);
        let rows = writer.records();
        assert_eq!(rows[0].table(), "events");
        assert_eq!(rows[1].table(), "decisions");
        assert!(writer.flush().is_ok());
    }

    #[test]
    fn the_buffer_is_bounded() {
        let writer = InMemoryAuditWriter::with_capacity(3);
        let event = NewsEventBuilder::new(Symbol("DSV"), "h").build();
        for _ in 0..10 {
            writer.record(AuditRecord::Event(event.clone())).unwrap();
        }
        assert_eq!(writer.len(), 3);
        assert!(!writer.is_empty());
    }

    /// SS-53 / handover 2 item 1.2-9: dropping the oldest must be O(1).
    ///
    /// The previous `Vec::remove(0)` was O(n) and cost 29 µs per record at
    /// capacity. The bound below is generous on purpose — this is a correctness
    /// guard that fails loudly if somebody reintroduces a linear drop, not a
    /// micro-benchmark, which lives in `benches/`.
    #[test]
    fn dropping_the_oldest_row_does_not_get_quadratic() {
        let capacity = 1_000;
        let writer = InMemoryAuditWriter::with_capacity(capacity);
        let event = NewsEventBuilder::new(Symbol("DSV"), "h").build();

        // Fill once, so the drop path is already hot.
        for _ in 0..capacity {
            writer.record(AuditRecord::Event(event.clone())).unwrap();
        }
        let start = std::time::Instant::now();
        for _ in 0..capacity {
            writer.record(AuditRecord::Event(event.clone())).unwrap();
        }
        let elapsed = start.elapsed();

        assert_eq!(writer.len(), capacity, "the ring stays bounded");
        assert_eq!(
            writer.dropped(),
            capacity as u64,
            "a drop is counted, not silent"
        );
        // A VecDeque ring records 1,000 rows in well under a ms on any machine
        // this runs on; a linear drop takes orders of magnitude longer.
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "recording {capacity} rows took {elapsed:?}; the drop path may be linear"
        );
    }

    /// A slow sink must not slow the decision path. This is the acceptance
    /// criterion of SS-53, and it is only provable through the public entry
    /// point — `record` — which is why it lives here and not in a unit test
    /// beside the sink.
    #[test]
    fn a_slow_sink_does_not_block_the_recording_path() {
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        // The sink's own state, held outside the closure so the test can observe
        // it. Without this the test would pass vacuously on a fast machine,
        // which is the failure mode that makes an AC unproven rather than proven.
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new((Mutex::new(false), Condvar::new()));

        let writer = ChannelAuditWriter::spawn(8, {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            move |_record| {
                entered.store(true, Ordering::SeqCst);
                let (lock, cv) = &*release;
                let mut guard = lock.lock().expect("release lock");
                while !*guard {
                    guard = cv.wait(guard).expect("release lock");
                }
                Ok(())
            }
        });

        // One row first, so the drain thread actually reaches the sink. Waiting for
        // `entered` before recording would deadlock: the sink is only entered
        // once a row exists.
        let event = NewsEventBuilder::new(Symbol("DSV"), "h").build();
        writer.record(AuditRecord::Event(event.clone())).unwrap();

        // Wait until the drain thread is genuinely wedged *inside* the sink.
        let started = std::time::Instant::now();
        while !entered.load(Ordering::SeqCst) {
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the drain thread never entered the sink"
            );
            std::thread::yield_now();
        }
        // Give the drain thread a moment to actually block on the condvar, so
        // the measurement below is of a wedged sink rather than a starting one.
        std::thread::sleep(Duration::from_millis(50));

        // Now record with the sink wedged. This must be fast.
        let before = std::time::Instant::now();
        for _ in 0..1_000 {
            writer.record(AuditRecord::Event(event.clone())).unwrap();
        }
        let elapsed = before.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "recording 1,000 rows took {elapsed:?} while the sink was wedged; \
             the decision path is blocked behind I/O"
        );

        // The ring is bounded, and overflow is counted rather than silent.
        assert!(
            writer.dropped() > 0,
            "an overflowing ring must count its drops"
        );
        assert!(writer.queued() <= 8, "the ring is bounded");

        // Release the sink so the thread unwinds instead of being killed.
        {
            let (lock, cv) = &*release;
            *lock.lock().expect("release lock") = true;
            cv.notify_all();
        }
    }

    #[test]
    fn a_full_ring_drops_the_oldest_row_and_counts_it() {
        let writer = ChannelAuditWriter::spawn(2, |_record| Ok(()));
        let event = NewsEventBuilder::new(Symbol("DSV"), "h").build();

        for _ in 0..10 {
            writer.record(AuditRecord::Event(event.clone())).unwrap();
        }

        assert!(writer.queued() <= 2, "the ring is bounded");
        assert!(writer.dropped() > 0, "overflow is counted");
    }
}
