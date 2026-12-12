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
    /// Total measured time, or `None` when the event never completed.
    #[must_use]
    pub fn end_to_end_us(&self) -> Option<u64> {
        let segments = [
            self.feed_to_rules_us,
            self.rules_to_submit_us,
            self.submit_to_ack_us,
            self.ack_to_fill_us,
        ];
        if segments.iter().any(Option::is_none) {
            return None;
        }
        Some(segments.iter().flatten().sum())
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
        let clamped = percentile.clamp(0.0, 100.0);
        // Nearest-rank: the index of the value at or above the percentile.
        let rank = ((clamped / 100.0) * samples.len() as f64).ceil() as usize;
        let index = rank.saturating_sub(1).min(samples.len() - 1);
        Some(samples[index])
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
    fn end_to_end_sums_only_complete_segments() {
        let done = snapshot(Uuid::nil(), 100);
        assert_eq!(done.end_to_end_us(), Some(400));
        assert_eq!(done.end_to_end_ms(), Some(0.4));

        let partial = LatencySnapshot {
            ack_to_fill_us: None,
            ..snapshot(Uuid::nil(), 100)
        };
        assert_eq!(partial.end_to_end_us(), None);
        assert_eq!(partial.to_string(), "incomplete");
        assert_eq!(done.to_string(), "0.400ms");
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
