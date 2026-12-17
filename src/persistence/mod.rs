//! Persistence (spec §11): the audit schema and the off-critical-path writer,
//! plus the append-only raw document archive (SS-66).

pub mod document_archive;
pub mod schema;
pub mod sqlite_writer;
pub mod writer;

pub use document_archive::{
    ArchiveError, DocumentArchive, IncomingDocument, InsertOutcome, StoredDocument,
};
pub use schema::{INDEXES, MIGRATION_DDL, TABLES};
pub use sqlite_writer::{SqliteAuditWriter, SqliteAuditWriterConfig};
pub use writer::{AuditError, AuditRecord, AuditWriter, InMemoryAuditWriter};
