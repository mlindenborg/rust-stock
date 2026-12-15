//! Audit-store schema (spec §11 `persistence/schema.rs`).
//!
//! The DDL is embedded straight from `migrations/001_init.sql`, which is the file
//! `sqlx migrate` actually runs. Embedding rather than copying is the point: the
//! two can never drift, and `cargo test` asserts the tables are all present.

/// The full migration, embedded at compile time.
pub const MIGRATION_DDL: &str = include_str!("../../migrations/001_init.sql");

/// Every table the audit store owns, in dependency order.
pub const TABLES: &[&str] = &[
    "events",
    "decisions",
    "orders",
    "fills",
    "position_closes",
    "positions",
    "latency_samples",
];

/// Indexes that must exist for the queries the POC runs.
pub const INDEXES: &[&str] = &[
    "idx_events_symbol",
    "idx_decisions_event",
    "idx_orders_symbol",
    "idx_positions_open",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_embedded_migration_defines_every_table() {
        for table in TABLES {
            assert!(
                MIGRATION_DDL.contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
                "migrations/001_init.sql is missing a CREATE TABLE for {table}"
            );
        }
    }

    #[test]
    fn the_embedded_migration_defines_every_index() {
        for index in INDEXES {
            assert!(
                MIGRATION_DDL.contains(&format!("CREATE INDEX IF NOT EXISTS {index}")),
                "migrations/001_init.sql is missing index {index}"
            );
        }
    }
}
