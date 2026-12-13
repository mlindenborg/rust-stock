//! Application-side latency instrumentation (spec §9, §11 `telemetry/metrics.rs`).
//!
//! Only application-side time is measured. Network propagation, broker routing
//! and fill confirmation from the venue are explicitly *not* in these numbers,
//! so the P95/P99 reported here are what the code itself spent.

use std::collections::VecDeque;
use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The four segments of one event's trip through the pipeline, in microseconds.
///
/// `None` means the segment never happened — an event dropped for a bad quote has
/// no submit segment, and reporting `0` there would lie about the P95.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySnapshot {
    pub event_id: Uuid,
    pub feed_to_rules_us: Option<u64>,
    pub rules_to_submit_us: Option<u64>,
    pub submit_to_ack_us: Option<u64>,
    pub ack_to_fill_us: Option<u64>,
}

impl LatencySnapshot {
    /// Total measured time, or `None` when the event never started processing.
    ///
    /// For paper trading, the submit-to-ack and ack-to-fill segments are
    /// synchronous (0 µs), so they are recorded as `None` by the engine.
    /// This method treats missing trailing segments as 0, but requires the
    /// first segment (feed→rules) to be present — otherwise the event never
    /// entered the pipeline.
    #[must_use]
    pub fn end_to_end_us(&self) -> Option<u64> {
        self.feed_to_rules_us.map(|base| {
            base + self.rules_to_submit_us.unwrap_or(0)
                + self.submit_to_ack_us.unwrap_or(0)
                + self.ack_to_fill_us.unwrap_or(0)
        })
    }

    /// Total in milliseconds, for human-readable output.
    #[must_use]
    pub fn end_to_end_ms(&self) -> Option<f64> {
        self.end_to_end_us().map(|us| us as f64 / 1_000.0)
    }
}

impl fmt::Display for LatencySnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.end_to_end_ms() {
            Some(ms) => write!(f, "{ms:.3}ms"),
            None => write!(f, "incomplete"),
        }
    }
}

/// Bounded ring of recent snapshots, with percentile queries.
///
/// A ring buffer, not an unbounded `Vec`: the POC runs for days, and every
/// unmeasured allocation on the metrics path is a latency measurement error.
#[derive(Debug)]
pub struct LatencyTracker {
    recent: VecDeque<LatencySnapshot>,
    capacity: usize,
}

impl LatencyTracker {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            recent: VecDeque::with_capacity(capacity.min(4_096)),
            capacity: capacity.max(1),
        }
    }

    pub fn record(&mut self, snapshot: LatencySnapshot) {
        if self.recent.len() == self.capacity {
            self.recent.pop_front();
        }
        self.recent.push_back(snapshot);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.recent.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }

    /// Nearest-rank percentile of completed events, in microseconds.
    ///
    /// Returns `None` when nothing has completed yet — a layout that reports
    /// `0us` P95 before the first event is worse than no number.
    #[must_use]
    pub fn percentile_us(&self, percentile: f64) -> Option<u64> {
        let mut samples: Vec<u64> = self
            .recent
            .iter()
            .filter_map(LatencySnapshot::end_to_end_us)
            .collect();
        if samples.is_empty() {
            return None;
        }
        samples.sort_unstable();
        Some(nearest_rank(&samples, percentile))
    }

    #[must_use]
    pub fn p95_us(&self) -> Option<u64> {
        self.percentile_us(95.0)
    }

    #[must_use]
    pub fn p99_us(&self) -> Option<u64> {
        self.percentile_us(99.0)
    }

    #[must_use]
    pub fn p50_us(&self) -> Option<u64> {
        self.percentile_us(50.0)
    }

    /// Whether the P95 breached the configured target.
    #[must_use]
    pub fn breaches_p95_target_ms(&self, target_ms: f64) -> bool {
        match self.p95_us() {
            None => false,
            Some(us) => us as f64 > target_ms * 1_000.0,
        }
    }
}

impl Default for LatencyTracker {
    /// 4096 samples: a few minutes of trading at POC rates, and a stable
    /// percentile without keeping the whole session in memory.
    fn default() -> Self {
        Self::new(4_096)
    }
}

/// Nearest-rank percentile over an **already sorted** slice.
///
/// The single definition of "p95" in this crate, shared with
/// [`crate::telemetry::metric_registry::Metric`] so the two aggregation paths
/// cannot disagree about what a percentile means.
///
/// Returns `0` for an empty slice rather than panicking; callers are expected to
/// have checked, and the hot path must not pay for a branch that cannot fire.
pub(crate) fn nearest_rank(sorted: &[u64], percentile: f64) -> u64 {
    debug_assert!(!sorted.is_empty(), "nearest_rank called with no samples");
    if sorted.is_empty() {
        return 0;
    }
    let clamped = percentile.clamp(0.0, 100.0);
    // Index = ceil(p/100 * n) - 1: the value at or above the percentile.
    let rank = ((clamped / 100.0) * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(event_id: Uuid, us: u64) -> LatencySnapshot {
        LatencySnapshot {
            event_id,
            feed_to_rules_us: Some(us),
            rules_to_submit_us: Some(us),
            submit_to_ack_us: Some(us),
            ack_to_fill_us: Some(us),
        }
    }

    #[test]
    fn end_to_end_sums_available_segments() {
        let done = snapshot(Uuid::nil(), 100);
        assert_eq!(done.end_to_end_us(), Some(400));
        assert_eq!(done.end_to_end_ms(), Some(0.4));

        // Trailing None segments are treated as 0 (paper fill), but the event
        // must have started (feed_to_rules_us present).
        let partial = LatencySnapshot {
            ack_to_fill_us: None,
            ..snapshot(Uuid::nil(), 100)
        };
        assert_eq!(partial.end_to_end_us(), Some(300));
        assert_eq!(partial.end_to_end_ms(), Some(0.3));
        assert_eq!(partial.to_string(), "0.300ms");
        assert_eq!(done.to_string(), "0.400ms");

        // Event that never started (no feed_to_rules_us) returns None.
        let never_started = LatencySnapshot {
            feed_to_rules_us: None,
            ..snapshot(Uuid::nil(), 100)
        };
        assert_eq!(never_started.end_to_end_us(), None);
        assert_eq!(never_started.to_string(), "incomplete");
    }

    #[test]
    fn percentiles_are_reported_only_once_events_complete() {
        // Capacity must exceed the sample count, or the ring silently drops the
        // older events and the percentiles describe the tail of the *recent* set.
        let mut tracker = LatencyTracker::new(1_000);
        assert_eq!(tracker.percentile_us(95.0), None);

        // Each snapshot has four equal segments, so an event with `us` per
        // segment totals `4 * us`. Sorted samples are therefore 4k for k in 1..=100.
        for i in 1..=100u64 {
            tracker.record(snapshot(Uuid::from_u128(u128::from(i)), i));
        }
        assert_eq!(tracker.len(), 100);
        // Nearest-rank: index = ceil(p/100 * n) - 1, so p50 -> index 49 -> 4*50.
        assert_eq!(tracker.percentile_us(50.0), Some(200));
        assert_eq!(tracker.percentile_us(95.0), Some(380));
        assert_eq!(tracker.percentile_us(99.0), Some(396));
        assert_eq!(tracker.percentile_us(100.0), Some(400));
    }

    #[test]
    fn incomplete_segments_are_excluded_from_the_percentile() {
        let mut tracker = LatencyTracker::new(16);
        tracker.record(LatencySnapshot::default());
        tracker.record(snapshot(Uuid::nil(), 250));
        assert_eq!(tracker.p95_us(), Some(1_000));
    }

    #[test]
    fn the_ring_evicts_the_oldest_sample() {
        let mut tracker = LatencyTracker::new(2);
        for i in 1..=5u64 {
            tracker.record(snapshot(Uuid::from_u128(u128::from(i)), i * 10));
        }
        assert_eq!(tracker.len(), 2);
        // Only the last two survive: 40us and 50us per segment, so 160/200 total.
        assert_eq!(tracker.p99_us(), Some(200));
        assert_eq!(tracker.p50_us(), Some(160));
    }

    #[test]
    fn the_p95_target_is_compared_in_the_same_units() {
        // The target is in *milliseconds* and the samples in microseconds.
        // A 400us-per-segment event totals 1600us, i.e. 1.6ms.
        let mut tracker = LatencyTracker::new(8);
        tracker.record(snapshot(Uuid::nil(), 400));
        assert_eq!(tracker.p95_us(), Some(1_600));

        assert!(
            tracker.breaches_p95_target_ms(1.0),
            "1.6ms breaches a 1ms target"
        );
        assert!(
            !tracker.breaches_p95_target_ms(10.0),
            "1.6ms fits a 10ms target"
        );
        // Boundary: a target equal to the measurement is not a *breach*.
        assert!(!tracker.breaches_p95_target_ms(1.6));
    }
}
