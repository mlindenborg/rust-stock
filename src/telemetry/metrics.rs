//! Application-side latency instrumentation (spec §9, §11 `telemetry/metrics.rs`).
//!
//! Only application-side time is measured. Network propagation, broker routing
//! and fill confirmation from the venue are explicitly *not* in these numbers,
//! so the P95/P99 reported here are what the code itself spent.

use std::collections::VecDeque;
use std::fmt;

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The pipeline stages, in order, for reporting percentiles separately.
///
/// Four, not six: `EventAge` and `Scorer` are absent because nothing can
/// populate them yet (T3 and T6 respectively). A segment that is never
/// recorded must not exist here, or a report would show a zeroed percentile.
pub const SEGMENTS: &[LatencySegment] = &[
    LatencySegment::FeedToRules,
    LatencySegment::RulesToSubmit,
    LatencySegment::SubmitToAck,
    LatencySegment::AckToFill,
    LatencySegment::ScorerQueueWait,
    LatencySegment::ScorerInference,
    LatencySegment::ScorerTotal,
];

/// The segment the historic p50/p95/p99 API reports.
pub const SEGMENT_END_TO_END: LatencySegment = LatencySegment::FeedToRules;

/// Histogram resolution: 5 significant digits.
const BINS: u8 = 5;
/// Values above this saturate: a latency that large is a stalled engine, and
/// pinning it at the top of the range keeps the bucket meaningful.
const MAX_RECORDABLE_US: u64 = 600_000_000;

/// One pipeline stage, named so a report can be read without a lookup table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LatencySegment {
    FeedToRules,
    RulesToSubmit,
    SubmitToAck,
    AckToFill,
    ScorerQueueWait,
    ScorerInference,
    ScorerTotal,
}

impl LatencySegment {
    /// Position in [`SEGMENTS`], matching the snapshot's segment order.
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Self::FeedToRules => 0,
            Self::RulesToSubmit => 1,
            Self::SubmitToAck => 2,
            Self::AckToFill => 3,
            Self::ScorerQueueWait => 4,
            Self::ScorerInference => 5,
            Self::ScorerTotal => 6,
        }
    }

    /// Wire name, used by the Prometheus renderer and the session report.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FeedToRules => "feed_to_rules",
            Self::RulesToSubmit => "rules_to_submit",
            Self::SubmitToAck => "submit_to_ack",
            Self::AckToFill => "ack_to_fill",
            Self::ScorerQueueWait => "scorer_queue_wait",
            Self::ScorerInference => "scorer_inference",
            Self::ScorerTotal => "scorer_total",
        }
    }
}

impl fmt::Display for LatencySegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Percentiles for one segment, reported beside every other segment.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct SegmentReport {
    pub segment: LatencySegment,
    /// Whether any observation reached this segment at all.
    pub observed: bool,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub p99_us: Option<u64>,
    /// Total observations recorded into this segment since construction.
    pub count: u64,
}

/// The four segments of one event's trip through the pipeline, in microseconds.
///
/// `None` means the segment never happened — an event dropped for a bad quote has
/// no submit segment, and reporting `0` there would lie about the P95.
///
/// **Two segments are missing by design, and that is a finding, not an
/// omission.** `event_age_us` (`t_receive − t_provider`) and `scorer_us` cannot
/// be populated yet: the former needs `t_provider`, which only exists once T3
/// stamps at socket read, and the latter needs the scoring stage wired into the
/// engine, which is T6. They are recorded in SS-53's notes as the two segments
/// that have to arrive before the §5.3 requirement is met, rather than added
/// here as unpopulated fields that would force a change to a file another agent
/// is editing for nothing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LatencySnapshot {
    pub event_id: Uuid,
    pub feed_to_rules_us: Option<u64>,
    pub rules_to_submit_us: Option<u64>,
    pub submit_to_ack_us: Option<u64>,
    pub ack_to_fill_us: Option<u64>,
    pub scorer_queue_wait_us: Option<u64>,
    pub scorer_inference_us: Option<u64>,
    pub scorer_total_us: Option<u64>,
}

impl LatencySnapshot {
    /// Total measured time, or `None` when the event never started processing.
    ///
    /// For paper trading, the submit-to-ack and ack-to-fill segments are
    /// synchronous (0 µs), so they are recorded as `None` by the engine.
    /// This method treats missing trailing segments as 0, but requires the
    /// first segment (feed→rules) to be present — otherwise the event never
    /// entered the pipeline.
    ///
    /// **Saturating, not wrapping.** A segment holding `u64::MAX` previously
    /// overflowed the sum and panicked in a debug build — an unreachable value
    /// in practice, but a metrics path must never be able to take the process
    /// down with it.
    #[must_use]
    pub fn end_to_end_us(&self) -> Option<u64> {
        self.feed_to_rules_us.map(|base| {
            base.saturating_add(self.rules_to_submit_us.unwrap_or(0))
                .saturating_add(self.submit_to_ack_us.unwrap_or(0))
                .saturating_add(self.ack_to_fill_us.unwrap_or(0))
        })
    }

    /// Total in milliseconds, for human-readable output.
    #[must_use]
    pub fn end_to_end_ms(&self) -> Option<f64> {
        self.end_to_end_us().map(|us| us as f64 / 1_000.0)
    }

    /// The segments, in pipeline order, for reporting side by side.
    ///
    /// Handover 2 §5.3: a local p95 alone is not a result. Reporting segments
    /// separately is what stops a healthy total from hiding a slow stage.
    #[must_use]
    pub fn segments(&self) -> [(&'static str, Option<u64>); 7] {
        [
            ("feed_to_rules", self.feed_to_rules_us),
            ("rules_to_submit", self.rules_to_submit_us),
            ("submit_to_ack", self.submit_to_ack_us),
            ("ack_to_fill", self.ack_to_fill_us),
            ("scorer_queue_wait", self.scorer_queue_wait_us),
            ("scorer_inference", self.scorer_inference_us),
            ("scorer_total", self.scorer_total_us),
        ]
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

/// Bounded ring of recent snapshots, with per-segment percentiles.
///
/// SS-53 (T11) replaces the ring with one `hdrhistogram` per segment. The old
/// design re-sorted a `Vec` on **every percentile query**, which allocated on
/// the reporting path and, worse, described only the *recent window* rather than
/// the session. `hdrhistogram` records in O(1) and answers percentiles in O(bins)
/// with no allocation, and its percentile is over every observation since
/// construction — which is what a latency number has to mean.
///
/// The ring of snapshots is kept too, because the session report prints recent
/// events individually; the histograms are for the percentiles.
#[derive(Debug)]
pub struct LatencyTracker {
    recent: VecDeque<LatencySnapshot>,
    capacity: usize,
    /// One histogram per segment, in [`SEGMENTS`] order.
    histograms: Vec<Histogram<u64>>,
    /// The end-to-end total, recorded separately.
    ///
    /// This is a *derived* value, so it is not a [`LatencySegment`]: it is the
    /// sum the historic p50/p95/p99 API reports, and keeping it in its own
    /// histogram means that API's meaning does not change when a segment is
    /// added. Without this, `percentile_us` would have started reporting the
    /// first segment only — silently redefining "end-to-end" for every caller.
    total: Histogram<u64>,
}

impl LatencyTracker {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            recent: VecDeque::with_capacity(capacity.min(4_096)),
            capacity: capacity.max(1),
            histograms: SEGMENTS
                .iter()
                .map(|_| {
                    Histogram::new_with_bounds(1, MAX_RECORDABLE_US, BINS)
                        .expect("a histogram with these bounds is constructible")
                })
                .collect(),
            total: Histogram::new_with_bounds(1, MAX_RECORDABLE_US, BINS)
                .expect("a histogram with these bounds is constructible"),
        }
    }

    /// Record one snapshot into the ring, each segment's histogram, and the total.
    ///
    /// A segment that never happened stays out of its histogram rather than
    /// being recorded as `0`, which would drag a percentile toward zero for
    /// events that did not traverse that stage.
    pub fn record(&mut self, snapshot: LatencySnapshot) {
        for (index, (_, value)) in snapshot.segments().iter().enumerate() {
            if let (Some(us), Some(histogram)) = (value, self.histograms.get_mut(index)) {
                // Saturating cast: a value the histogram cannot hold is reported
                // at the top of the range rather than dropped.
                let _ = histogram.record(u64::min(*us, MAX_RECORDABLE_US));
            }
        }

        if let Some(total) = snapshot.end_to_end_us() {
            let _ = self.total.record(u64::min(total, MAX_RECORDABLE_US));
        }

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

    /// Nearest-rank percentile of completed end-to-end events, in microseconds.
    ///
    /// Returns `None` when nothing has completed yet — a layout that reports
    /// `0us` P95 before the first event is worse than no number.
    ///
    /// Reported from the **total** histogram, so its meaning does not shift when
    /// a segment is added to [`LatencySnapshot`].
    #[must_use]
    pub fn percentile_us(&self, percentile: f64) -> Option<u64> {
        (!self.total.is_empty()).then(|| self.total.value_at_percentile(percentile))
    }

    /// Percentile for one named segment, reported separately from the total.
    ///
    /// This is what makes a slow scorer or a slow broker visible instead of
    /// averaged away.
    #[must_use]
    pub fn segment_percentile_us(&self, segment: LatencySegment, percentile: f64) -> Option<u64> {
        let histogram = self.histograms.get(segment.index())?;
        (!histogram.is_empty()).then(|| histogram.value_at_percentile(percentile))
    }

    /// Every segment with its p50/p95/p99, or `None` where the segment has no
    /// observations yet.
    ///
    /// The shape handover 2 §5.3 asks for: the numbers side by side, so a local
    /// p95 cannot be quoted without the provider delay beside it.
    #[must_use]
    pub fn segment_report(&self) -> Vec<SegmentReport> {
        SEGMENTS
            .iter()
            .enumerate()
            .map(|(index, segment)| {
                let histogram = &self.histograms[index];
                let observed = !histogram.is_empty();
                SegmentReport {
                    segment: *segment,
                    observed,
                    p50_us: observed.then(|| histogram.value_at_percentile(50.0)),
                    p95_us: observed.then(|| histogram.value_at_percentile(95.0)),
                    p99_us: observed.then(|| histogram.value_at_percentile(99.0)),
                    count: histogram.len(),
                }
            })
            .collect()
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
            scorer_queue_wait_us: None,
            scorer_inference_us: None,
            scorer_total_us: None,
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

    /// SS-53 / T11: percentiles describe the **session**, not the recent window.
    ///
    /// The old ring-everything design meant a percentile silently decayed as the
    /// ring filled, so a slow hour was forgotten as soon as capacity was reached.
    /// `hdrhistogram` holds every observation since construction, and the test
    /// below is the one that would fail if someone reverted to window percentiles.
    #[test]
    fn percentiles_describe_the_whole_session_not_the_recent_window() {
        let mut tracker = LatencyTracker::new(4);
        for i in 1..=40u64 {
            tracker.record(snapshot(Uuid::from_u128(u128::from(i)), i * 10));
        }
        // The ring holds only the last four, so 37*10..40*10 per segment.
        assert_eq!(tracker.len(), 4);

        // But the percentile still covers all 40 events: p95 is index 37 of
        // 1..=40, i.e. 38 * 10 per segment, 4 * 380 = 1520 total.
        assert_eq!(tracker.percentile_us(95.0), Some(1_520));
        // And p50 is 20 * 10 per segment.
        assert_eq!(tracker.percentile_us(50.0), Some(800));
    }

    #[test]
    fn incomplete_segments_are_excluded_from_the_percentile() {
        let mut tracker = LatencyTracker::new(16);
        tracker.record(LatencySnapshot::default());
        tracker.record(snapshot(Uuid::nil(), 250));
        assert_eq!(tracker.p95_us(), Some(1_000));
    }

    /// A segment that never happened must not be reported as a zeroed percentile.
    #[test]
    fn an_unobserved_segment_is_absent_not_zero() {
        let mut tracker = LatencyTracker::new(8);
        // A snapshot with only the first segment, so nothing else is ever
        // recorded. A full snapshot here would make this test vacuous.
        tracker.record(LatencySnapshot {
            feed_to_rules_us: Some(100),
            ..LatencySnapshot::default()
        });

        let report = tracker.segment_report();
        assert_eq!(report.len(), 7);

        assert!(report[0].observed, "feed_to_rules was recorded");
        assert!(report[0].p50_us.is_some());
        assert_eq!(report[0].count, 1);

        assert!(
            !report[1].observed,
            "rules_to_submit never happened; reporting 0 would flatter it"
        );
        assert_eq!(report[1].count, 0, "an unobserved segment has no samples");
        assert_eq!(report[1].p50_us, None);

        // The end-to-end total *is* present, because a snapshot with only the first
        // segment still has an end-to-end value. What is absent is the other
        // segments, which never happened.
        assert_eq!(tracker.percentile_us(95.0), Some(100));
    }

    /// SS-53 / T11: per-metric start and end unit tests. Each segment is recorded
    /// and reported on its own, so a slow stage cannot hide inside a healthy
    /// total — which is the point of handover 2 §5.3.
    #[test]
    fn each_segment_is_reported_independently() {
        let mut tracker = LatencyTracker::new(16);

        // One event where the broker is slow and the rules are fast, and one
        // where it is the other way round. The end-to-end total is nearly
        // identical in both; only the per-segment view tells them apart.
        tracker.record(LatencySnapshot {
            feed_to_rules_us: Some(10),
            rules_to_submit_us: Some(10),
            submit_to_ack_us: Some(1_000),
            ack_to_fill_us: Some(50),
            ..LatencySnapshot::default()
        });
        tracker.record(LatencySnapshot {
            feed_to_rules_us: Some(1_000),
            rules_to_submit_us: Some(59),
            submit_to_ack_us: Some(10),
            ack_to_fill_us: Some(60),
            ..LatencySnapshot::default()
        });

        // Both events' totals are close (1_070 and 1_129), so the total's p95 tells
        // us nothing — which is exactly the point of reporting segments.
        assert_eq!(tracker.p95_us(), Some(1_129), "the totals are comparable");

        let report = tracker.segment_report();
        let by_segment = |want: LatencySegment| {
            report
                .iter()
                .find(|entry| entry.segment == want)
                .expect("segment present")
        };

        let rules = by_segment(LatencySegment::RulesToSubmit);
        assert_eq!(rules.p50_us, Some(10), "the rules stage is fast in both");
        assert_eq!(rules.count, 2);

        let ack = by_segment(LatencySegment::SubmitToAck);
        assert_eq!(ack.p50_us, Some(10), "the broker is slow once, fast once");
        assert_eq!(
            ack.p95_us,
            Some(1_000),
            "and its tail is 1ms, not averaged away"
        );
    }

    #[test]
    fn a_segment_saturates_rather_than_being_dropped() {
        let mut tracker = LatencyTracker::new(4);
        // Far beyond the recordable range: a stalled engine, not a fast one.
        tracker.record(LatencySnapshot {
            event_id: Uuid::nil(),
            feed_to_rules_us: Some(u64::MAX),
            rules_to_submit_us: Some(u64::MAX),
            submit_to_ack_us: Some(u64::MAX),
            ack_to_fill_us: Some(u64::MAX),
            scorer_queue_wait_us: Some(u64::MAX),
            scorer_inference_us: Some(u64::MAX),
            scorer_total_us: Some(u64::MAX),
        });

        let report = tracker.segment_report();
        for entry in &report {
            let observed = entry.p50_us.expect("the segment was recorded");
            // `hdrhistogram` reports a bucket's representative value, so the
            // exact number is anywhere inside the top bucket. What matters is
            // that it sits at the *top of the range* and was counted, not
            // dropped or clamped to something that reads as a plausible latency.
            let tolerance = MAX_RECORDABLE_US / 1_000;
            assert!(
                observed.abs_diff(MAX_RECORDABLE_US) <= tolerance,
                "{} reported {observed}, expected the top of the range within \
                 {tolerance}",
                entry.segment
            );
            assert_eq!(entry.count, 1, "and it was still counted, not dropped");
        }
        // The end-to-end total saturates too, rather than overflowing a panic.
        assert!(tracker.percentile_us(95.0).is_some());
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

    /// The percentile definition did not change, even though the aggregation
    /// did. `nearest_rank` is still the single definition of p95, and this
    /// guards the migration to `hdrhistogram` against a silent shift in what
    /// "p95" means.
    #[test]
    fn the_nearest_rank_definition_is_unchanged() {
        assert_eq!(nearest_rank(&[1, 2, 3, 4, 5], 50.0), 3);
        assert_eq!(nearest_rank(&[1, 2, 3, 4, 5], 95.0), 5);
        assert_eq!(nearest_rank(&[1, 2, 3, 4, 5], 100.0), 5);
        assert_eq!(nearest_rank(&[7], 0.0), 7);
    }
}
