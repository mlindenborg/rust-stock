//! High-level writer interface for the data-lake layer (spec §19).
//!
//! Coordinates per-stream JSONL sinks, volume metering, and the parquet export
//! stub.  This module is deliberately off the critical path: all writes are
//! append-only and fire-and-forget from the perspective of the strategy engine.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use arrow::array::{
    ArrayRef, BooleanBuilder, Float64Builder, Int64Builder, StringArray, StringBuilder,
    TimestampNanosecondBuilder, UInt64Builder,
};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use arrow::record_batch::RecordBatch;
use chrono::Utc;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;
use serde::Serialize;

use super::jsonl::{JsonlSink, JsonlSinkConfig, VolumeMetrics};
use super::schema::{Provenance, RecordEnvelope};

/// Stream registration — tells the writer which streams exist.
#[derive(Clone, Debug)]
pub struct StreamRegistry {
    /// stream_name -> licence/rights (deferred to SS-2).
    registered: HashMap<String, Option<String>>,
}

impl StreamRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            registered: HashMap::new(),
        }
    }

    /// Register a stream with optional licence info (TODO(SS-2)).
    pub fn register(&mut self, stream: &str, licence: Option<String>) {
        self.registered.insert(stream.to_string(), licence);
    }

    /// Check if a stream is registered.
    #[inline]
    #[must_use]
    pub fn contains(&self, stream: &str) -> bool {
        self.registered.contains_key(stream)
    }

    /// Get the licence info for a stream (if any).
    #[inline]
    #[must_use]
    pub fn get_licence(&self, stream: &str) -> Option<String> {
        self.registered.get(stream).cloned().flatten()
    }
}

impl Default for StreamRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Volume report for a single day across all streams.
#[derive(Clone, Debug, Default)]
pub struct DailyVolumeReport {
    /// stream_name -> volume metrics.
    pub per_stream: HashMap<String, VolumeMetrics>,
}

/// The data-lake writer — entry point for every capture module caller.
///
/// Responsibilities:
/// 1. Maintain per-stream JSONL sinks.
/// 2. Meter volume (bytes + records) per stream per day.
/// 3. Flush and rotate sinks on demand.
/// 4. Provide the parquet export stub (OFFLINE, never hot-path).
pub struct DataLakeWriter {
    base_dir: PathBuf,
    registry: Mutex<StreamRegistry>,
    sinks: Mutex<HashMap<String, JsonlSink>>,
}

impl DataLakeWriter {
    /// Create a new writer rooted at `base_dir`.
    pub fn try_new(base_dir: impl AsRef<Path>) -> std::io::Result<Self> {
        fs::create_dir_all(&base_dir)?;
        Ok(Self {
            base_dir: base_dir.as_ref().to_path_buf(),
            registry: Mutex::new(StreamRegistry::new()),
            sinks: Mutex::new(HashMap::new()),
        })
    }

    /// Register a stream.
    pub fn register_stream(&self, name: &str, licence: Option<String>) {
        self.registry.lock().unwrap().register(name, licence);
    }

    /// Get or create the JSONL sink for a given stream.
    fn get_or_create_sink(&self, stream: &str) -> std::io::Result<JsonlSink> {
        // Check if we already have one open.
        {
            let sinks = self.sinks.lock().unwrap();
            if let Some(sink) = sinks.get(stream) {
                return Ok(sink.clone()); // JsonlSink is clonable (Arc-backed internally).
            }
        }

        let licence = self.registry.lock().unwrap().get_licence(stream);

        let config = JsonlSinkConfig {
            base_dir: self.base_dir.clone(),
            stream: stream.to_string(),
            licence,
        };

        let sink = JsonlSink::try_new(config)?;

        // Store it.
        let mut sinks = self.sinks.lock().unwrap();
        sinks.insert(stream.to_string(), sink.clone());
        Ok(sink)
    }

    /// Write a raw (un-enveloped) record to a stream.
    pub fn write_raw<R: Serialize>(&self, stream: &str, record: &R) -> std::io::Result<()> {
        let sink = self.get_or_create_sink(stream)?;
        // Ensure we have today's file open — use a simple date derived from
        // the current wall-clock.  In production this would be driven by an
        // event timestamp, but for POC purposes Utc::now() is fine.
        {
            let date_str = Utc::now().format("%Y-%m-%d").to_string();
            super::jsonl::rotate_day(&sink, &date_str)?;
        }

        sink.write_record(record)
    }

    /// Write a schema-enveloped record to a stream.
    pub fn write_enveloped<P: serde::Serialize>(
        &self,
        stream: &str,
        envelope: &RecordEnvelope<P>,
    ) -> std::io::Result<()> {
        let sink = self.get_or_create_sink(stream)?;

        // Rotate to the day of the provenance timestamp (point-in-time safety).
        {
            // The envelope doesn't carry a date directly, but the payload's
            // provenance does. For now we use Utc::now() as a reasonable proxy
            // for the POC; in production the caller would supply the event day.
            let date_str = Utc::now().format("%Y-%m-%d").to_string();
            super::jsonl::rotate_day(&sink, &date_str)?;
        }

        sink.write_record(envelope)
    }

    /// Write a record with explicit provenance.
    pub fn write_with_provenance<P: serde::Serialize>(
        &self,
        stream: &str,
        record_id: impl Into<String>,
        payload: P,
        provenance: Provenance,
    ) -> std::io::Result<()> {
        let envelope = RecordEnvelope::from_provenance(
            record_id.into(),
            stream.to_string(),
            payload,
            provenance,
        );
        self.write_enveloped(stream, &envelope)
    }

    /// Flush all sinks (writes pending bytes + sha256 manifests).
    pub fn flush_all(&self) -> std::io::Result<()> {
        let mut sinks = self.sinks.lock().unwrap();
        for sink in sinks.values_mut() {
            let _ = sink.flush();
        }
        Ok(())
    }

    /// Get a daily volume report across all streams.
    pub fn daily_volume_report(&self) -> DailyVolumeReport {
        let mut report = DailyVolumeReport::default();
        let sinks = self.sinks.lock().unwrap();
        for (stream, sink) in sinks.iter() {
            report
                .per_stream
                .insert(stream.clone(), sink.volume_snapshot());
        }
        report
    }

    /// Close all sinks — should be called at shutdown.
    pub fn close(&self) -> std::io::Result<()> {
        let mut sinks = self.sinks.lock().unwrap();
        for sink in sinks.values_mut() {
            let _ = sink.close();
        }
        Ok(())
    }
}

/// Export a day's JSONL data to Parquet (OFFLINE transform — never on the hot path).
///
/// This implements the nightly pipeline stage (spec §19.2):
/// 1. Read all `.jsonl.zst` files for the date.
/// 2. Verify each against its `.sha256` manifest.
/// 3. Decompress and parse JSON records.
/// 4. Write grouped-by-stream to `.parquet` files using the `parquet` crate.
///
/// Returns the number of streams exported.
pub fn export_parquet(base_dir: &Path, date_str: &str) -> std::io::Result<usize> {
    let parquet_dir = base_dir.join("parquet").join(date_str);
    fs::create_dir_all(&parquet_dir)?;

    let mut streams_exported = 0;

    // Iterate over stream directories
    if let Ok(entries) = fs::read_dir(base_dir) {
        for entry in entries.flatten() {
            if !entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
                continue;
            }
            let stream = entry.file_name().to_string_lossy().to_string();
            let stream_dir = base_dir.join(&stream);

            let data_path = stream_dir.join(format!("{date_str}.jsonl.zst"));
            let manifest_path = stream_dir.join(format!("{date_str}.jsonl.zst.sha256"));

            // Skip if no data file for this date
            if !data_path.exists() {
                continue;
            }

            // Verify manifest
            if !verify_manifest(&data_path, &manifest_path)? {
                eprintln!(
                    "WARNING: Manifest verification failed for {stream}/{date_str}, skipping"
                );
                continue;
            }

            // Read and parse records
            let records = read_jsonl_records(&data_path)?;
            if records.is_empty() {
                continue;
            }

            // Convert to Arrow RecordBatch and write Parquet
            let batch = records_to_batch(&stream, records)?;
            let schema = batch.schema();

            let out_path = parquet_dir.join(format!("{stream}.parquet"));
            let file = fs::File::create(&out_path)?;
            let props = WriterProperties::builder()
                .set_compression(Compression::ZSTD(Default::default()))
                .build();
            let mut writer =
                ArrowWriter::try_new(file, schema, Some(props)).map_err(io::Error::other)?;
            writer.write(&batch).map_err(io::Error::other)?;
            writer.close().map_err(io::Error::other)?;

            streams_exported += 1;
        }
    }

    // Write a marker file with metadata
    let marker_content = format!("date={date_str}\nstreams_exported={streams_exported}\n");
    fs::write(parquet_dir.join(".marker"), marker_content)?;

    Ok(streams_exported)
}

/// Verify a SHA-256 manifest file against the data file.
fn verify_manifest(data_path: &Path, manifest_path: &Path) -> io::Result<bool> {
    if !manifest_path.exists() {
        return Ok(false);
    }

    let manifest_content = fs::read_to_string(manifest_path)?;
    let expected_hash = manifest_content
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase();

    if expected_hash.is_empty() {
        return Ok(false);
    }

    use sha2::{Digest, Sha256};
    let data = fs::read(data_path)?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    let actual_hash = format!("{:x}", hasher.finalize());

    Ok(actual_hash == expected_hash)
}

/// Read and parse all JSON records from a compressed JSONL file.
fn read_jsonl_records(path: &Path) -> io::Result<Vec<serde_json::Value>> {
    use std::io::BufRead;
    let file = fs::File::open(path)?;
    let decoder = zstd::stream::read::Decoder::new(file)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let reader = io::BufReader::new(decoder);

    let mut records = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str(&line) {
            records.push(value);
        }
    }
    Ok(records)
}

/// Convert a vector of JSON values to an Arrow RecordBatch.
/// Infers schema from the first record.
fn records_to_batch(stream: &str, records: Vec<serde_json::Value>) -> io::Result<RecordBatch> {
    use std::sync::Arc;

    if records.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no records to convert",
        ));
    }

    // Infer schema from first record
    let first = &records[0];
    let mut fields = Vec::new();

    // Always include stream
    fields.push(Field::new("stream", DataType::Utf8, false));

    // Add fields from the JSON object
    if let serde_json::Value::Object(obj) = first {
        for (key, value) in obj {
            let dtype = infer_arrow_type(value);
            fields.push(Field::new(key, dtype, true)); // nullable
        }
    }

    let schema = Arc::new(Schema::new(fields));
    let num_rows = records.len();

    // Build columns
    let mut columns: Vec<ArrayRef> = Vec::new();

    // Stream column
    let stream_arr = StringArray::from(vec![stream; num_rows]);
    columns.push(Arc::new(stream_arr));

    // Other columns
    if let serde_json::Value::Object(_) = first {
        // Get all keys from first object
        let keys: Vec<String> = if let serde_json::Value::Object(obj) = first {
            obj.keys().cloned().collect()
        } else {
            vec![]
        };

        for key in keys {
            let field = schema.field_with_name(&key).unwrap();
            let dtype = field.data_type();

            let array: ArrayRef = match dtype {
                DataType::UInt64 => {
                    let mut builder = UInt64Builder::with_capacity(num_rows);
                    for rec in &records {
                        if let Some(val) = rec.get(&key).and_then(|v| v.as_u64()) {
                            builder.append_value(val);
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
                DataType::Int64 => {
                    let mut builder = Int64Builder::with_capacity(num_rows);
                    for rec in &records {
                        if let Some(val) = rec.get(&key).and_then(|v| v.as_i64()) {
                            builder.append_value(val);
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
                DataType::Float64 => {
                    let mut builder = Float64Builder::with_capacity(num_rows);
                    for rec in &records {
                        if let Some(val) = rec.get(&key).and_then(|v| v.as_f64()) {
                            builder.append_value(val);
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
                DataType::Boolean => {
                    let mut builder = BooleanBuilder::with_capacity(num_rows);
                    for rec in &records {
                        if let Some(val) = rec.get(&key).and_then(|v| v.as_bool()) {
                            builder.append_value(val);
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
                DataType::Utf8 => {
                    let mut builder = StringBuilder::with_capacity(num_rows, num_rows * 50);
                    for rec in &records {
                        if let Some(val) = rec.get(&key).and_then(|v| v.as_str()) {
                            builder.append_value(val);
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
                DataType::Timestamp(TimeUnit::Nanosecond, _) => {
                    let mut builder = TimestampNanosecondBuilder::with_capacity(num_rows);
                    for rec in &records {
                        if let Some(val) = rec.get(&key).and_then(|v| v.as_str()) {
                            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(val) {
                                builder.append_value(dt.timestamp_nanos_opt().unwrap_or(0));
                            } else {
                                builder.append_null();
                            }
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
                _ => {
                    // Fallback to string
                    let mut builder = StringBuilder::with_capacity(num_rows, num_rows * 50);
                    for rec in &records {
                        if let Some(val) = rec.get(&key) {
                            builder.append_value(val.to_string());
                        } else {
                            builder.append_null();
                        }
                    }
                    Arc::new(builder.finish())
                }
            };
            columns.push(array);
        }
    }

    RecordBatch::try_new(schema, columns).map_err(io::Error::other)
}

/// Infer Arrow data type from a JSON value.
fn infer_arrow_type(value: &serde_json::Value) -> arrow::datatypes::DataType {
    use arrow::datatypes::{DataType, TimeUnit};
    match value {
        serde_json::Value::Number(n) => {
            if n.is_u64() {
                DataType::UInt64
            } else if n.is_i64() {
                DataType::Int64
            } else {
                DataType::Float64
            }
        }
        serde_json::Value::Bool(_) => DataType::Boolean,
        serde_json::Value::String(s) => {
            // Try to detect RFC3339 timestamp
            if chrono::DateTime::parse_from_rfc3339(s).is_ok() {
                DataType::Timestamp(TimeUnit::Nanosecond, None)
            } else {
                DataType::Utf8
            }
        }
        _ => DataType::Utf8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_base() -> PathBuf {
        let base = std::env::temp_dir();
        let p = base.join(format!(
            "datelake_test_{:?}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        ));
        fs::create_dir_all(&p).ok();
        p
    }

    #[test]
    fn writer_registers_streams() {
        let base = temp_base().join("register");
        let w = DataLakeWriter::try_new(&base).unwrap();
        w.register_stream("news", None);
        w.register_stream("quotes", Some("feed-a".into()));

        assert!(w.registry.lock().unwrap().contains("news"));
        assert!(!w.registry.lock().unwrap().contains("orders"));
    }

    #[test]
    fn write_and_read_raw_record() {
        let base = temp_base().join("raw_write");
        let w = DataLakeWriter::try_new(&base).unwrap();
        w.register_stream("events", None);

        let record = vec!["hello", "world"];
        w.write_raw("events", &record).unwrap();

        // The file should exist.
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let data_path = base.join("events").join(format!("{today}.jsonl.zst"));
        assert!(data_path.exists());

        let _ = w.close();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn flush_all_noops_empty() {
        let base = temp_base().join("flush_empty");
        let w = DataLakeWriter::try_new(&base).unwrap();
        assert!(w.flush_all().is_ok());
        fs::remove_dir_all(&base).ok();
    }
}
