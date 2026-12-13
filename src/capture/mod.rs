//! # Data-lake capture layer (spec §19)
//!
//! Append-only JSONL sinks with schema-versioned writers, parquet export stub,
//! retention policy, volume metering, and provenance tracking.
//!
//! ## Design principles
//!
//! 1. **Append-only** — every record is appended to a `.jsonl.zst` file; never
//!    mutated or deleted while alive.
//! 2. **Daily rotation** — one compressed file per stream per day, with a
//!    companion `.sha256` manifest for integrity verification.
//! 3. **Schema versioning** — every record carries `as_of` (schema version tag)
//!    so the data-lake can evolve without breaking reads.
//! 4. **Off-critical-path** — parquet export is an OFFLINE transform; capture
//!    must never block or slow the decision path (bounded channels only, spec §9).
//! 5. **Point-in-time correctness** — no record carries a timestamp from after
//!    the event it describes.
//! 6. **Licence/rights deferred** — stream licence is stubbed (`None`) until SS-2
//!    decision gate populates the data-rights registry.
//!
//! ## Module layout
//!
//! | Module | Responsibility |
//! |---|---|
//! | [`schema`] | Envelope type, provenance fields, schema version tag |
//! | [`jsonl`] | Append-only JSONL sink, zstd compression, sha256 manifests, volume metering |
//! | [`writer`] | High-level coordinator: per-stream sinks, parquet export stub |

pub mod channel;
pub mod jsonl;
pub mod schema;
pub mod verify;
pub mod writer;

use std::path::PathBuf;

pub use self::channel::{AsyncCaptureConfig, AsyncCaptureLayer, AsyncCaptureWriter};
use self::schema::Provenance;
pub use self::verify::{
    GapReport, print_verification_summary, verify_all, verify_day, verify_day_stream,
};
use self::writer::DataLakeWriter;

/// Retention policy configuration for the data-lake layer.
///
/// Specifies how long (in days) to keep compressed files before the nightly
/// cleanup job may purge them. Default is 90 days — enough for a POC cycle
/// while keeping disk usage modest.
#[derive(Clone, Debug)]
pub struct RetentionPolicy {
    pub retention_days: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self { retention_days: 90 }
    }
}

/// Configuration for the capture layer.
#[derive(Clone, Debug)]
pub struct CaptureConfig {
    /// Base directory for the data-lake material (JSONL files + manifests).
    pub base_dir: PathBuf,
    /// Retention policy.
    pub retention: RetentionPolicy,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            base_dir: PathBuf::from("data/lake"),
            retention: RetentionPolicy::default(),
        }
    }
}

/// The capture layer coordinator.
///
/// Bounded-channel interface (not yet wired) for pushing events into the
/// data-lake without blocking the strategy engine.  For now we provide a
/// direct-write entry point that the engine can call when not on the hot path.
pub struct CaptureLayer {
    writer: DataLakeWriter,
    config: CaptureConfig,
}

impl CaptureLayer {
    /// Create a new capture layer with the given configuration.
    pub fn try_new(config: CaptureConfig) -> std::io::Result<Self> {
        let writer = DataLakeWriter::try_new(&config.base_dir)?;
        Ok(Self { writer, config })
    }

    /// Register a stream for future writes.
    pub fn register_stream(&self, name: &str, licence: Option<String>) {
        self.writer.register_stream(name, licence);
    }

    /// Write a raw record (no envelope) to a stream.
    pub fn write_raw<T: serde::Serialize>(&self, stream: &str, record: &T) -> std::io::Result<()> {
        self.writer.write_raw(stream, record)
    }

    /// Write an enveloped record with explicit provenance.
    pub fn write_with_provenance<T: serde::Serialize>(
        &self,
        stream: &str,
        record_id: impl Into<String>,
        payload: T,
        provenance: Provenance,
    ) -> std::io::Result<()> {
        self.writer
            .write_with_provenance(stream, record_id, payload, provenance)
    }

    /// Flush all pending writes to disk.
    pub fn flush(&self) -> std::io::Result<()> {
        self.writer.flush_all()
    }

    /// Close the capture layer — flushes and releases file handles.
    pub fn close(&self) -> std::io::Result<()> {
        self.writer.close()
    }

    /// Get today's volume report.
    pub fn daily_volume_report(&self) -> self::writer::DailyVolumeReport {
        self.writer.daily_volume_report()
    }

    /// Export a day's data to parquet (OFFLINE, never hot-path).
    pub fn export_parquet(&self, date_str: &str) -> std::io::Result<usize> {
        crate::capture::writer::export_parquet(&self.config.base_dir, date_str)
    }
}

impl Default for CaptureLayer {
    fn default() -> Self {
        Self::try_new(CaptureConfig::default()).expect("capture layer init")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let base = std::env::temp_dir();
        let p = base.join(format!(
            "capture_layer_test_{name}_{:?}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        ));
        fs::create_dir_all(&p).ok();
        p
    }

    #[test]
    fn capture_layer_writes_and_flushes() {
        let base = temp_dir("layer");
        let config = CaptureConfig {
            base_dir: base.clone(),
            retention: RetentionPolicy { retention_days: 30 },
        };

        let layer = CaptureLayer::try_new(config).unwrap();
        layer.register_stream("news", None);

        // Write a record with provenance. Payload must be a struct/map for flatten.
        #[derive(serde::Serialize)]
        struct TestPayload {
            field1: String,
            field2: String,
        }
        let prov = Provenance {
            source: "test_feed".into(),
            t_provider: Utc::now(),
            t_received: Utc::now(),
        };
        layer
            .write_with_provenance(
                "news",
                "rec-001",
                TestPayload {
                    field1: "test".into(),
                    field2: "data".into(),
                },
                prov,
            )
            .unwrap();

        layer.flush().unwrap();

        // The file should exist.
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let data_path = base.join("news").join(format!("{today}.jsonl.zst"));
        assert!(data_path.exists());

        layer.close().unwrap();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn daily_volume_report_counts_records() {
        let _base = temp_dir("volume");
        let config = CaptureConfig::default();
        let layer = CaptureLayer::try_new(config).unwrap();
        layer.register_stream("metrics", None);

        for i in 0..10 {
            layer.write_raw("metrics", &i).unwrap();
        }

        let report = layer.daily_volume_report();
        assert_eq!(
            report.per_stream.get("metrics").map(|v| v.record_count),
            Some(10)
        );
    }
}
