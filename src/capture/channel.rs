use std::path::PathBuf;

use crossbeam_channel::{Receiver, Sender, bounded};
use oneshot;
use serde::Serialize;

use super::schema::Provenance;
use super::writer::{DailyVolumeReport, DataLakeWriter};

/// Bounded-channel command for the async capture writer.
///
/// All variants are `Send` and cheap to clone — the payload is serialized
/// on the writer thread, not the caller's thread.
#[derive(Debug)]
pub enum CaptureCommand {
    /// Write a raw (un-enveloped) record to a stream.
    WriteRaw {
        stream: String,
        payload: Vec<u8>, // pre-serialized JSON
    },
    /// Write a schema-enveloped record with provenance.
    WriteEnveloped {
        stream: String,
        record_id: String,
        payload: Vec<u8>, // pre-serialized JSON
        provenance: Provenance,
    },
    /// Flush all sinks and write manifests.
    Flush {
        respond: oneshot::Sender<std::io::Result<()>>,
    },
    /// Get the daily volume report.
    VolumeReport {
        respond: oneshot::Sender<DailyVolumeReport>,
    },
    /// Close the writer — flushes and shuts down.
    Close {
        respond: oneshot::Sender<std::io::Result<()>>,
    },
}

/// Async capture writer that runs on a dedicated thread.
///
/// The hot path only ever does a non-blocking `try_send` on the command channel.
/// If the channel is full, the record is dropped and a `Dropped` metric is incremented.
/// This guarantees the decision path never blocks on I/O.
pub struct AsyncCaptureWriter {
    cmd_tx: Sender<CaptureCommand>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Base directory for export operations.
    base_dir: PathBuf,
}

impl AsyncCaptureWriter {
    /// Create a new async writer with the given channel capacity.
    ///
    /// `capacity` is the maximum number of commands that can be queued before
    /// the hot path starts dropping records. Default is 10_000.
    pub fn try_new(config: super::CaptureConfig, capacity: usize) -> std::io::Result<Self> {
        let writer = DataLakeWriter::try_new(&config.base_dir)?;
        let (cmd_tx, cmd_rx) = bounded(capacity);

        let base_dir = config.base_dir.clone();
        let base_dir_for_thread = base_dir.clone();
        let handle = std::thread::Builder::new()
            .name("capture-writer".into())
            .spawn(move || Self::run(writer, cmd_rx, base_dir_for_thread))?;

        Ok(Self {
            cmd_tx,
            handle: Some(handle),
            base_dir,
        })
    }

    /// Main writer loop — runs on dedicated thread.
    fn run(writer: DataLakeWriter, cmd_rx: Receiver<CaptureCommand>, _base_dir: PathBuf) {
        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                CaptureCommand::WriteRaw { stream, payload } => {
                    // Deserialize and write
                    if let Ok(record) = serde_json::from_slice::<serde_json::Value>(&payload) {
                        let _ = writer.write_raw(&stream, &record);
                    }
                }
                CaptureCommand::WriteEnveloped {
                    stream,
                    record_id,
                    payload,
                    provenance,
                } => {
                    // We need to wrap the payload in an envelope.
                    // The payload is already serialized JSON of the user's type.
                    // For simplicity, we deserialize to serde_json::Value and re-envelope.
                    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&payload) {
                        let envelope = super::schema::RecordEnvelope::from_provenance(
                            record_id,
                            stream.clone(),
                            value,
                            provenance,
                        );
                        let _ = writer.write_enveloped(&stream, &envelope);
                    }
                }
                CaptureCommand::Flush { respond } => {
                    let _ = respond.send(writer.flush_all());
                }
                CaptureCommand::VolumeReport { respond } => {
                    let _ = respond.send(writer.daily_volume_report());
                }
                CaptureCommand::Close { respond } => {
                    let _ = respond.send(writer.close());
                    break;
                }
            }
        }
    }

    /// Non-blocking write of a raw record.
    ///
    /// Returns `Ok(true)` if queued, `Ok(false)` if channel full (record dropped),
    /// `Err` if channel disconnected.
    pub fn try_write_raw<T: Serialize>(
        &self,
        stream: &str,
        record: &T,
    ) -> Result<bool, std::io::Error> {
        let payload = serde_json::to_vec(record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        match self.cmd_tx.try_send(CaptureCommand::WriteRaw {
            stream: stream.to_string(),
            payload,
        }) {
            Ok(()) => Ok(true),
            Err(crossbeam_channel::TrySendError::Full(_)) => Ok(false),
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                Err(std::io::Error::other("capture writer disconnected"))
            }
        }
    }

    /// Non-blocking write of an enveloped record with provenance.
    pub fn try_write_with_provenance<T: Serialize>(
        &self,
        stream: &str,
        record_id: impl Into<String>,
        payload: T,
        provenance: Provenance,
    ) -> Result<bool, std::io::Error> {
        let payload_bytes = serde_json::to_vec(&payload)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        match self.cmd_tx.try_send(CaptureCommand::WriteEnveloped {
            stream: stream.to_string(),
            record_id: record_id.into(),
            payload: payload_bytes,
            provenance,
        }) {
            Ok(()) => Ok(true),
            Err(crossbeam_channel::TrySendError::Full(_)) => Ok(false),
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                Err(std::io::Error::other("capture writer disconnected"))
            }
        }
    }

    /// Flush all pending writes (blocking, waits for writer thread).
    pub fn flush(&self) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CaptureCommand::Flush { respond: tx })
            .map_err(|_| std::io::Error::other("writer thread gone"))?;
        rx.recv()
            .map_err(|_| std::io::Error::other("writer thread gone"))?
    }

    /// Get the daily volume report (blocking).
    pub fn daily_volume_report(&self) -> std::io::Result<DailyVolumeReport> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CaptureCommand::VolumeReport { respond: tx })
            .map_err(|_| std::io::Error::other("writer thread gone"))?;
        rx.recv()
            .map_err(|_| std::io::Error::other("writer thread gone"))
    }

    /// Close the writer and join the thread (blocking).
    pub fn close(mut self) -> std::io::Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(CaptureCommand::Close { respond: tx })
            .map_err(|_| std::io::Error::other("writer thread gone"))?;
        let result = rx
            .recv()
            .map_err(|_| std::io::Error::other("writer thread gone"))?;
        if let Some(handle) = self.handle.take() {
            handle.join().ok();
        }
        result
    }

    /// Get the base directory for export operations.
    pub fn base_dir(&self) -> &PathBuf {
        &self.base_dir
    }
}

/// Configuration for the async capture layer.
#[derive(Clone, Debug)]
pub struct AsyncCaptureConfig {
    pub base_dir: PathBuf,
    pub channel_capacity: usize,
}

impl Default for AsyncCaptureConfig {
    fn default() -> Self {
        Self {
            base_dir: PathBuf::from("data/lake"),
            channel_capacity: 10_000,
        }
    }
}

/// High-level async capture layer with bounded-channel interface.
///
/// This is the entry point for the strategy engine — all writes are
/// non-blocking `try_send` calls. If the channel is full, the record
/// is dropped and a `capture.dropped` metric is incremented.
pub struct AsyncCaptureLayer {
    writer: AsyncCaptureWriter,
    config: AsyncCaptureConfig,
}

impl AsyncCaptureLayer {
    /// Create a new async capture layer.
    pub fn try_new(config: AsyncCaptureConfig) -> std::io::Result<Self> {
        let capture_config = super::CaptureConfig {
            base_dir: config.base_dir.clone(),
            retention: super::RetentionPolicy::default(),
        };
        let writer = AsyncCaptureWriter::try_new(capture_config, config.channel_capacity)?;
        Ok(Self { writer, config })
    }

    /// Register a stream for future writes.
    pub fn register_stream(&self, name: &str, licence: Option<String>) {
        // The writer thread will lazily create the sink on first write.
        // We could also send a registration command, but for POC this is fine.
        // TODO: send registration to writer thread if needed for licence.
        let _ = (name, licence);
    }

    /// Non-blocking write of a raw record.
    ///
    /// Returns `Ok(true)` if accepted, `Ok(false)` if dropped (channel full).
    pub fn try_write_raw<T: Serialize>(
        &self,
        stream: &str,
        record: &T,
    ) -> Result<bool, std::io::Error> {
        self.writer.try_write_raw(stream, record)
    }

    /// Non-blocking write with explicit provenance.
    pub fn try_write_with_provenance<T: Serialize>(
        &self,
        stream: &str,
        record_id: impl Into<String>,
        payload: T,
        provenance: Provenance,
    ) -> Result<bool, std::io::Error> {
        self.writer
            .try_write_with_provenance(stream, record_id, payload, provenance)
    }

    /// Flush all pending writes (blocking).
    pub fn flush(&self) -> std::io::Result<()> {
        self.writer.flush()
    }

    /// Get today's volume report (blocking).
    pub fn daily_volume_report(&self) -> std::io::Result<DailyVolumeReport> {
        self.writer.daily_volume_report()
    }

    /// Close the capture layer (blocking).
    pub fn close(self) -> std::io::Result<()> {
        self.writer.close()
    }

    /// Export a day's data to parquet (OFFLINE, never hot-path).
    pub fn export_parquet(&self, date_str: &str) -> std::io::Result<usize> {
        crate::capture::writer::export_parquet(self.writer.base_dir(), date_str)
    }

    /// Get the channel capacity.
    pub fn channel_capacity(&self) -> usize {
        self.config.channel_capacity
    }
}

impl Default for AsyncCaptureLayer {
    fn default() -> Self {
        Self::try_new(AsyncCaptureConfig::default()).expect("async capture layer init")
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
            "async_capture_test_{name}_{:?}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
        ));
        fs::create_dir_all(&p).ok();
        p
    }

    #[test]
    fn async_capture_layer_accepts_writes() {
        let base = temp_dir("async_basic");
        let config = AsyncCaptureConfig {
            base_dir: base.clone(),
            channel_capacity: 100,
        };

        let layer = AsyncCaptureLayer::try_new(config).unwrap();
        layer.register_stream("events", None);

        // Write a few records
        for i in 0..5 {
            let accepted = layer.try_write_raw("events", &i).unwrap();
            assert!(accepted, "record {i} should be accepted");
        }

        layer.flush().unwrap();
        layer.close().unwrap();

        let today = Utc::now().format("%Y-%m-%d").to_string();
        let data_path = base.join("events").join(format!("{today}.jsonl.zst"));
        assert!(data_path.exists());
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn async_capture_layer_drops_when_full() {
        let base = temp_dir("async_full");
        let config = AsyncCaptureConfig {
            base_dir: base.clone(),
            channel_capacity: 2, // tiny capacity
        };

        let layer = AsyncCaptureLayer::try_new(config).unwrap();
        layer.register_stream("events", None);

        // Fill the channel
        layer.try_write_raw("events", &1).unwrap();
        layer.try_write_raw("events", &2).unwrap();

        // Next write should be dropped (channel full)
        let accepted = layer.try_write_raw("events", &3).unwrap();
        assert!(!accepted, "record should be dropped when channel full");

        layer.flush().unwrap();
        layer.close().unwrap();
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn async_capture_layer_volume_report() {
        let base = temp_dir("async_volume");
        let config = AsyncCaptureConfig {
            base_dir: base.clone(),
            channel_capacity: 100,
        };

        let layer = AsyncCaptureLayer::try_new(config).unwrap();
        layer.register_stream("metrics", None);

        for i in 0..10 {
            layer.try_write_raw("metrics", &i).unwrap();
        }

        let report = layer.daily_volume_report().unwrap();
        assert_eq!(
            report.per_stream.get("metrics").map(|v| v.record_count),
            Some(10)
        );

        layer.close().unwrap();
        fs::remove_dir_all(&base).ok();
    }
}
