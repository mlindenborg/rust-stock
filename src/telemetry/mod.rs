//! Telemetry (spec §9, §11): clocks, per-stage timing, named metric streams with
//! aggregation and a Prometheus-compatible exporter, and structured logging with
//! secret redaction.

pub mod metric_registry;
pub mod metrics;
pub mod server;
pub mod spans;
pub mod tracing;

pub use metric_registry::{
    GAUGES, METRIC_COUNT, METRIC_HELP, METRIC_NAMES, Metric, MetricId, MetricRegistry,
};
pub use metrics::{LatencySnapshot, LatencyTracker};
pub use server::{MetricsServerConfig, MetricsServerError, serve};
pub use spans::{MAX_STAGES, StageTimer};
