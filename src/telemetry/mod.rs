//! Telemetry (spec §11): application-side latency percentiles and structured
//! logging. No Prometheus exporter or OpenTelemetry bridge yet — those are
//! "optional dependencies" deferred by SS-6.

pub mod metrics;
pub mod tracing;

pub use metrics::{LatencySnapshot, LatencyTracker};
