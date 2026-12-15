//! Named metric streams, aggregation and export (spec §9, §11).
//!
//! Two design choices worth knowing before reading the code:
//!
//! 1. **Metrics are identified by an index, not a name.** Recording a sample is a
//!    `Vec` index — no hashing, no allocation, no `String` on the hot path. This
//!    is the same rule the addendum applies to tickers (§1.3: "hot-path lookups
//!    index into a `Vec`, not hash a `String`"), and it applies here for the same
//!    reason.
//! 2. **Percentiles are nearest-rank over a bounded window**, not a streaming
//!    histogram. The ring keeps the last N samples and the percentile is computed
//!    when the exporter runs. A true histogram (`hdrhistogram`) is the follow-up
//!    if and when the exporter becomes the bottleneck — it is not the
//!    measurement bottleneck now, so adding it here would be optimisation ahead
//!    of measurement.
//!
//! Values are `u64` in each metric's own unit. Latency metrics take whole
//! **milliseconds**, so sub-millisecond resolution is lost by design; the spec's
//! budgets are in 1–10 ms steps, and the microsecond data still lands in the
//! audit store unchanged.

use std::collections::VecDeque;
use std::fmt::Write as _;

/// Number of distinct metric streams.
pub const METRIC_COUNT: usize = 25;

/// Optional `# HELP` text per metric, keyed by the same index as [`METRIC_NAMES`].
///
/// A `HELP` line is optional in the Prometheus text format, so an empty string
/// simply omits it. Keeping help text here rather than in a `match` inside the
/// exporter means the table stays the single place a metric is defined.
pub const METRIC_HELP: &[&str] = &[
    "Age of a news event when locally received, from the provider timestamp",
    "Local receive to decision",
    "Decision to order submit",
    "Order submit to broker acknowledgement",
    "Broker acknowledgement to first fill",
    "Local receive to first fill",
    "Exit trigger to submit",
    "Position open duration",
    "Parse + symbol resolution stage",
    "Cache lookup + feature assembly stage",
    "Rules gate stage",
    "Risk gates stage",
    "Order request serialization stage",
    "Exit handling stage",
    "Realised slippage in basis points",
    "Net realised P&L",
    "Feed reconnects",
    "Quotes rejected for staleness",
    "Queue depth (current)",
    "Orders rejected by the venue or risk",
    "Duplicate events suppressed",
    "Partial fills",
    "Decisions recorded in this session",
    "Orders submitted",
    "Positions open",
];

/// One metric per index. The order is part of the contract: the constants below
/// are the API, and they must be kept in step with this table.
pub const METRIC_NAMES: &[&str] = &[
    "news_event_age_ms",
    "news_receive_to_decision_ms",
    "decision_to_order_submit_ms",
    "order_submit_to_ack_ms",
    "order_ack_to_first_fill_ms",
    "event_to_first_fill_ms",
    "exit_trigger_to_submit_ms",
    "position_duration_ms",
    "stage_parse_and_resolve_ms",
    "stage_cache_lookup_ms",
    "stage_rules_ms",
    "stage_risk_ms",
    "stage_order_serialize_ms",
    "stage_exit_ms",
    "slippage_bps",
    "realized_pnl_net",
    "feed_reconnects_total",
    "stale_quotes_total",
    "queue_depth",
    "rejected_orders_total",
    "duplicate_events_total",
    "partial_fills_total",
    "decisions_total",
    "orders_total",
    "open_positions",
];

/// A metric stream. The field is private so only the constants below can be
/// constructed — an out-of-range id would panic on the `Vec` index otherwise.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct MetricId(u16);

impl MetricId {
    /// Position in [`METRIC_NAMES`].
    ///
    /// Public because it is harmless: the constructor is private, so every id a
    /// caller can hold came from a constant and is therefore in range.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0 as usize
    }

    /// Resolve a metric id by its exact name.
    ///
    /// A linear scan of 22 entries, and only ever called off the hot path — the
    /// engine uses the typed constants. This exists so log tooling and tests can
    /// speak in metric names without duplicating the ordering.
    #[must_use]
    pub fn for_name(name: &str) -> Option<Self> {
        METRIC_NAMES
            .iter()
            .position(|n| *n == name)
            .and_then(|i| u16::try_from(i).ok())
            .map(Self)
    }

    /// A non-metric id, used only to fill fixed-size arrays.
    ///
    /// Deliberately above [`METRIC_COUNT`]: if it ever reached the registry it
    /// would panic on the index rather than silently polluting a live stream.
    #[must_use]
    pub(crate) const fn placeholder() -> Self {
        Self(u16::MAX)
    }
}

macro_rules! metric_id {
    ($name:ident, $index:expr) => {
        pub const $name: MetricId = MetricId($index);
    };
}

metric_id!(NEWS_EVENT_AGE_MS, 0);
metric_id!(NEWS_RECEIVE_TO_DECISION_MS, 1);
metric_id!(DECISION_TO_ORDER_SUBMIT_MS, 2);
metric_id!(ORDER_SUBMIT_TO_ACK_MS, 3);
metric_id!(ORDER_ACK_TO_FIRST_FILL_MS, 4);
metric_id!(EVENT_TO_FIRST_FILL_MS, 5);
metric_id!(EXIT_TRIGGER_TO_SUBMIT_MS, 6);
metric_id!(POSITION_DURATION_MS, 7);
metric_id!(STAGE_PARSE_AND_RESOLVE_MS, 8);
metric_id!(STAGE_CACHE_LOOKUP_MS, 9);
metric_id!(STAGE_RULES_MS, 10);
metric_id!(STAGE_RISK_MS, 11);
metric_id!(STAGE_ORDER_SERIALIZE_MS, 12);
metric_id!(STAGE_EXIT_MS, 13);
metric_id!(SLIPPAGE_BPS, 14);
metric_id!(REALIZED_PNL_NET, 15);
metric_id!(FEED_RECONNECTS_TOTAL, 16);
metric_id!(STALE_QUOTES_TOTAL, 17);
metric_id!(QUEUE_DEPTH, 18);
metric_id!(REJECTED_ORDERS_TOTAL, 19);
metric_id!(DUPLICATE_EVENTS_TOTAL, 20);
metric_id!(PARTIAL_FILLS_TOTAL, 21);
metric_id!(DECISIONS_TOTAL, 22);
metric_id!(ORDERS_TOTAL, 23);
metric_id!(OPEN_POSITIONS, 24);

/// Streams that are gauges — the current value — rather than histograms or
/// running counters. The exporter emits a single value for these.
pub const GAUGES: &[MetricId] = &[QUEUE_DEPTH, OPEN_POSITIONS];

/// Nearest-rank percentile over a bounded window of samples.
///
/// The window holds the most recent `capacity` values, so both the percentile
/// and the max describe the same population. `count` is the *total* observed
/// since construction, which is what a Prometheus counter must mean.
#[derive(Clone, Debug)]
pub struct Metric {
    samples: VecDeque<u64>,
    capacity: usize,
    count: u64,
    latest: u64,
}

impl Metric {
    /// Default window: 4096 samples.
    ///
    /// That is a few minutes of trading at POC rates, enough for a stable
    /// percentile cheaply, and bounded so a session that runs for days does not
    /// grow without limit.
    pub const DEFAULT_CAPACITY: usize = 4_096;

    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(Self::DEFAULT_CAPACITY)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            samples: VecDeque::with_capacity(capacity.min(4_096)),
            capacity: capacity.max(1),
            count: 0,
            latest: 0,
        }
    }

    pub fn observe(&mut self, value: u64) {
        if self.samples.len() == self.capacity {
            self.samples.pop_front();
        }
        self.samples.push_back(value);
        self.latest = value;
        self.count += 1;
    }

    /// Record one more occurrence, for counters.
    pub fn increment(&mut self) {
        self.observe(self.latest + 1);
    }

    #[must_use]
    pub fn nearest_rank(&self, percentile: f64) -> Option<u64> {
        if self.samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<u64> = self.samples.iter().copied().collect();
        sorted.sort_unstable();
        Some(crate::telemetry::metrics::nearest_rank(&sorted, percentile))
    }

    #[must_use]
    pub fn p50(&self) -> Option<u64> {
        self.nearest_rank(50.0)
    }

    #[must_use]
    pub fn p95(&self) -> Option<u64> {
        self.nearest_rank(95.0)
    }

    #[must_use]
    pub fn p99(&self) -> Option<u64> {
        self.nearest_rank(99.0)
    }

    /// Maximum over the retained window. Recomputed rather than tracked, because
    /// eviction can remove the value the running max was holding.
    #[must_use]
    pub fn max(&self) -> Option<u64> {
        self.samples.iter().copied().max()
    }

    /// Total number of samples observed since construction.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Samples currently retained.
    #[must_use]
    pub fn window_len(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn latest(&self) -> Option<u64> {
        if self.count == 0 {
            None
        } else {
            Some(self.latest)
        }
    }
}

impl Default for Metric {
    fn default() -> Self {
        Self::new()
    }
}

/// Every metric stream, addressed by [`MetricId`].
#[derive(Debug, Default)]
pub struct MetricRegistry {
    metrics: Vec<Metric>,
}

impl MetricRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            metrics: (0..METRIC_COUNT).map(|_| Metric::new()).collect(),
        }
    }

    #[inline]
    pub fn observe(&mut self, id: MetricId, value: u64) {
        self.metrics[id.index()].observe(value);
    }

    /// Add 1 to a counter stream.
    #[inline]
    pub fn increment(&mut self, id: MetricId) {
        self.metrics[id.index()].increment();
    }

    /// Set a gauge to its current value.
    #[inline]
    pub fn gauge(&mut self, id: MetricId, value: u64) {
        self.metrics[id.index()].observe(value);
    }

    #[must_use]
    pub fn metric(&self, id: MetricId) -> &Metric {
        &self.metrics[id.index()]
    }

    #[must_use]
    pub fn name(&self, id: MetricId) -> &'static str {
        METRIC_NAMES[id.index()]
    }

    /// Render every metric in the Prometheus text exposition format.
    ///
    /// A histogram-ish stream emits its quantiles as a summary; a gauge emits its
    /// current value; a counter emits its total. This is scrape-compatible
    /// without pulling in an HTTP server — pass the text to whatever serves it.
    #[must_use]
    pub fn render_prometheus(&self) -> String {
        let mut out = String::with_capacity(METRIC_COUNT * 96);
        for (index, name) in METRIC_NAMES.iter().enumerate() {
            let metric = &self.metrics[index];
            if let Some(help) = METRIC_HELP.get(index).copied().filter(|h| !h.is_empty()) {
                let _ = writeln!(out, "# HELP {name} {help}");
            }
            let _ = writeln!(out, "# TYPE {name} gauge");

            if GAUGES.contains(&MetricId(index as u16)) {
                if let Some(latest) = metric.latest() {
                    let _ = writeln!(out, "{name} {latest}");
                } else {
                    let _ = writeln!(out, "{name} 0");
                }
                continue;
            }

            let is_counter = name.ends_with("_total");
            if is_counter {
                let _ = writeln!(out, "{name} {}", metric.count());
                continue;
            }

            for (label, quantile) in [("0.5", 50.0), ("0.95", 95.0), ("0.99", 99.0)] {
                if let Some(value) = metric.nearest_rank(quantile) {
                    let _ = writeln!(out, "{name}{{quantile=\"{label}\"}} {value}");
                }
            }
            if let Some(max) = metric.max() {
                let _ = writeln!(out, "{name}_max {max}");
            }
            let _ = writeln!(out, "{name}_count {}", metric.count());
        }
        out
    }

    /// Write the Prometheus text to `path`. This is the file exporter.
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error; a failed export is a metric gap, not a
    /// reason to stop trading.
    pub fn write_snapshot(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        std::fs::write(path, self.render_prometheus())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tables_are_the_same_length_and_start_at_zero() {
        assert_eq!(METRIC_NAMES.len(), METRIC_COUNT);
        assert_eq!(METRIC_HELP.len(), METRIC_COUNT);
        assert_eq!(METRIC_NAMES.first(), Some(&"news_event_age_ms"));
        assert_eq!(METRIC_NAMES.last(), Some(&"open_positions"));
    }

    /// The `HELP` text must sit beside the metric it describes.
    ///
    /// **This caught a live bug.** The help table was missing an entry —
    /// "Rules gate stage" and "Risk gates stage" were one line where the name
    /// table had two — so every help string from `stage_order_serialize_ms`
    /// onward was shifted by one. A scrape showed `realized_pnl_net` described
    /// as "Feed reconnects". Nothing failed: the two tables were the same
    /// length, so the existing length assertion passed. Only an exact
    /// name-to-help pairing would have caught it, which is what this is.
    #[test]
    fn every_metric_name_is_paired_with_its_own_help_text() {
        // (name, the help it must carry). Pairs that drifted in the bug above.
        let expected = [
            (
                "stage_order_serialize_ms",
                "Order request serialization stage",
            ),
            ("stage_exit_ms", "Exit handling stage"),
            ("slippage_bps", "Realised slippage in basis points"),
            ("realized_pnl_net", "Net realised P&L"),
            ("feed_reconnects_total", "Feed reconnects"),
            ("stale_quotes_total", "Quotes rejected for staleness"),
            ("queue_depth", "Queue depth (current)"),
            (
                "rejected_orders_total",
                "Orders rejected by the venue or risk",
            ),
            ("duplicate_events_total", "Duplicate events suppressed"),
            ("partial_fills_total", "Partial fills"),
        ];
        for (name, help) in expected {
            let index = MetricId::for_name(name)
                .unwrap_or_else(|| panic!("{name} must exist"))
                .index();
            assert_eq!(
                METRIC_HELP.get(index).copied(),
                Some(help),
                "{name} is described as the wrong metric"
            );
        }
    }

    #[test]
    fn the_metric_names_are_the_spec_section_9_set() {
        // These eight are the required-metrics list in spec §9, verbatim.
        for required in [
            "news_event_age_ms",
            "news_receive_to_decision_ms",
            "decision_to_order_submit_ms",
            "order_submit_to_ack_ms",
            "order_ack_to_first_fill_ms",
            "event_to_first_fill_ms",
            "exit_trigger_to_submit_ms",
            "position_duration_ms",
            "slippage_bps",
            "realized_pnl_net",
        ] {
            assert!(
                METRIC_NAMES.contains(&required),
                "metric {required} from spec 9 is missing"
            );
        }
        // Plus the counters the spec lists as required.
        for counter in [
            "feed_reconnects_total",
            "stale_quotes_total",
            "queue_depth",
            "rejected_orders_total",
        ] {
            assert!(
                METRIC_NAMES.contains(&counter),
                "counter {counter} is missing"
            );
        }
    }

    #[test]
    fn every_id_addresses_a_distinct_stream() {
        let ids = [
            NEWS_EVENT_AGE_MS,
            NEWS_RECEIVE_TO_DECISION_MS,
            DECISION_TO_ORDER_SUBMIT_MS,
            ORDER_SUBMIT_TO_ACK_MS,
            ORDER_ACK_TO_FIRST_FILL_MS,
            EVENT_TO_FIRST_FILL_MS,
            EXIT_TRIGGER_TO_SUBMIT_MS,
            POSITION_DURATION_MS,
            STAGE_PARSE_AND_RESOLVE_MS,
            STAGE_CACHE_LOOKUP_MS,
            STAGE_RULES_MS,
            STAGE_RISK_MS,
            STAGE_ORDER_SERIALIZE_MS,
            STAGE_EXIT_MS,
            SLIPPAGE_BPS,
            REALIZED_PNL_NET,
            FEED_RECONNECTS_TOTAL,
            STALE_QUOTES_TOTAL,
            QUEUE_DEPTH,
            REJECTED_ORDERS_TOTAL,
            DUPLICATE_EVENTS_TOTAL,
            PARTIAL_FILLS_TOTAL,
            DECISIONS_TOTAL,
            ORDERS_TOTAL,
            OPEN_POSITIONS,
        ];
        assert_eq!(ids.len(), METRIC_COUNT);
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            assert!(
                seen.insert(id.index()),
                "metric ids collide at {}",
                id.index()
            );
            assert!(id.index() < METRIC_COUNT);
        }
    }

    #[test]
    fn an_empty_stream_reports_nothing_rather_than_zero() {
        let metric = Metric::new();
        assert_eq!(metric.nearest_rank(95.0), None);
        assert_eq!(metric.max(), None);
        assert_eq!(metric.count(), 0);
        assert_eq!(metric.latest(), None);
        assert_eq!(metric.window_len(), 0);
    }

    #[test]
    fn percentiles_max_and_counts_aggregate_correctly() {
        let mut metric = Metric::with_capacity(1_000);
        for value in 1..=100u64 {
            metric.observe(value);
        }
        assert_eq!(metric.count(), 100);
        assert_eq!(metric.window_len(), 100);
        assert_eq!(metric.nearest_rank(50.0), Some(50));
        assert_eq!(metric.p95(), Some(95));
        assert_eq!(metric.p99(), Some(99));
        assert_eq!(metric.max(), Some(100));
    }

    #[test]
    fn the_window_is_bounded_and_evicts_the_oldest() {
        let mut metric = Metric::with_capacity(3);
        for value in [10, 20, 30, 40, 50] {
            metric.observe(value);
        }
        assert_eq!(metric.window_len(), 3);
        assert_eq!(
            metric.max(),
            Some(50),
            "max must describe the retained window"
        );
        assert_eq!(metric.p99(), Some(50));
        assert_eq!(metric.count(), 5, "count is total observed, not retained");
    }

    #[test]
    fn a_counter_accumulates_by_one_each_time() {
        let mut metric = Metric::new();
        metric.increment();
        metric.increment();
        metric.increment();
        assert_eq!(metric.count(), 3);
        assert_eq!(metric.latest(), Some(3));
    }

    #[test]
    fn the_registry_routes_each_id_to_its_own_stream() {
        let mut registry = MetricRegistry::new();
        registry.observe(NEWS_EVENT_AGE_MS, 12);
        registry.observe(NEWS_RECEIVE_TO_DECISION_MS, 40);
        registry.increment(FEED_RECONNECTS_TOTAL);
        registry.increment(FEED_RECONNECTS_TOTAL);

        assert_eq!(registry.metric(NEWS_EVENT_AGE_MS).p50(), Some(12));
        assert_eq!(registry.metric(NEWS_RECEIVE_TO_DECISION_MS).p99(), Some(40));
        assert_eq!(registry.metric(FEED_RECONNECTS_TOTAL).count(), 2);
        assert_eq!(registry.metric(NEWS_EVENT_AGE_MS).count(), 1);
        assert_eq!(registry.name(NEWS_EVENT_AGE_MS), "news_event_age_ms");
    }

    #[test]
    fn the_exporter_emits_prometheus_text_for_every_metric() {
        let mut registry = MetricRegistry::new();
        registry.observe(NEWS_RECEIVE_TO_DECISION_MS, 3);
        registry.observe(NEWS_RECEIVE_TO_DECISION_MS, 9);
        registry.increment(DUPLICATE_EVENTS_TOTAL);
        registry.gauge(QUEUE_DEPTH, 7);

        let text = registry.render_prometheus();

        for (index, name) in METRIC_NAMES.iter().enumerate() {
            assert!(
                text.contains(&format!("# TYPE {name} ")),
                "metric {name} (index {index}) is not exported"
            );
            assert!(
                text.contains(&format!("# HELP {name} ")),
                "metric {name} is missing its HELP line"
            );
        }

        assert!(text.contains("news_receive_to_decision_ms{quantile=\"0.5\"} 3"));
        assert!(text.contains("news_receive_to_decision_ms_count 2"));
        assert!(text.contains("duplicate_events_total 1"));
        assert!(text.contains("queue_depth 7"));

        // Every line must be a comment, a blank, or `name[labels] value`.
        for line in text
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            assert!(
                line.split_whitespace().count() == 2,
                "not a Prometheus metric line: {line}"
            );
        }
    }

    #[test]
    fn the_snapshot_writer_round_trips_through_a_file() {
        let mut registry = MetricRegistry::new();
        registry.observe(EVENT_TO_FIRST_FILL_MS, 777);

        let path = std::env::temp_dir().join("ss5_metrics_snapshot.prom");
        registry.write_snapshot(&path).expect("snapshot must write");
        let written = std::fs::read_to_string(&path).expect("snapshot must read back");
        std::fs::remove_file(&path).ok();

        assert!(written.contains("event_to_first_fill_ms_count 1"));
        assert!(written.contains("event_to_first_fill_ms_max 777"));
        assert_eq!(written, registry.render_prometheus());
    }

    #[test]
    fn gauges_report_zero_rather_than_disappearing_when_unset() {
        let registry = MetricRegistry::new();
        let text = registry.render_prometheus();
        assert!(text.contains("queue_depth 0"));
    }
}
