//! Persistence (spec §11): the audit schema and the off-critical-path writer.

pub mod schema;
pub mod sqlite_writer;
pub mod writer;

pub use schema::{INDEXES, MIGRATION_DDL, TABLES};
pub use sqlite_writer::{SqliteAuditWriter, SqliteAuditWriterConfig};
pub use writer::{AuditError, AuditRecord, AuditWriter, InMemoryAuditWriter};
