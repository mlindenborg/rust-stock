//! Audit writing (spec §10, §11 `persistence/writer.rs`).
//!
//! Every event, decision, order and latency sample is written to the audit store
//! — but never on the order critical path (spec §10). The writer behind this
//! interface is drained on its own cadence; if the store is slow, the trading loop
//! must not slow down with it.
//!
//! `sqlx` is declared per SS-6 but deliberately unused here: wiring the SQLite
//! pool to this interface belongs to the persistence/epic story, not the
//! scaffold. Declaring the dependency now keeps that dependency review honest.

use std::sync::Mutex;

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
    #[must_use]
    pub const fn table(&self) -> &'static str {
        match self {
            Self::Event(_) => "events",
            Self::Decision { .. } => "decisions",
            Self::Order(_) => "orders",
            Self::Exit { .. } => "fills",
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
    records: Mutex<Vec<AuditRecord>>,
    capacity: usize,
}

impl InMemoryAuditWriter {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(10_000)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            records: Mutex::new(Vec::new()),
            capacity: capacity.max(1),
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

    /// A copy of everything recorded, in order.
    #[must_use]
    pub fn records(&self) -> Vec<AuditRecord> {
        self.records.lock().expect("audit writer poisoned").clone()
    }
}

impl AuditWriter for InMemoryAuditWriter {
    fn record(&self, record: AuditRecord) -> Result<(), AuditError> {
        let mut buffer = self.records.lock().expect("audit writer poisoned");
        if buffer.len() == self.capacity {
            // Drop the oldest row rather than growing without bound. Losing an
            // audit row is bad; losing the process is worse.
            buffer.remove(0);
        }
        buffer.push(record);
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
}
