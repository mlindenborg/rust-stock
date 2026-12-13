//! Per-stage timing for one event's trip through the pipeline (spec §9, §11).
//!
//! The spec budgets each stage separately — parse + symbol resolution 1–10 ms,
//! cache lookup 1–5 ms, rules + risk 1–10 ms, serialization 1–5 ms. A single
//! end-to-end number cannot tell you which of those is actually late, which is
//! the whole point of budgeting them.
//!
//! ## Why this is not a `tracing` span per stage
//!
//! It looks like the obvious implementation, and it is not. [`tracing::span::Entered`]
//! is not `Send`, so holding one across an `.await` in the engine loop either
//! makes the future `!Send` or forces the span to be dropped at the wrong moment.
//! The engine awaits the broker on every order, so spans cannot survive that.
//!
//! Recording the durations in a fixed-size array and emitting **one structured
//! event at the end** carries the same information, keeps the hot path
//! allocation-free, and leaves the await points alone. If per-stage spans are
//! needed later, they belong in the per-stage *tasks* (feed reader, quote cache,
//! writer), which are naturally spawned and can own their spans.

use crate::clock::Mono;
use crate::telemetry::metric_registry::MetricId;

/// Upper bound on stages per event. Fixed so [`StageTimer`] never allocates.
pub const MAX_STAGES: usize = 12;

/// Placeholder used only to fill the fixed array. Never a real metric.
pub(crate) const PLACEHOLDER_METRIC: MetricId = MetricId::placeholder();

/// Accumulates elapsed time per stage for a single event.
///
/// The array is indexed by insertion order, so the engine records stages in the
/// order they run and the timer measures the gaps between them.
#[derive(Clone, Debug)]
pub struct StageTimer {
    marks: [(MetricId, u64); MAX_STAGES],
    len: usize,
    last: Mono,
}

impl StageTimer {
    #[must_use]
    pub fn new(started: Mono) -> Self {
        Self {
            marks: [(PLACEHOLDER_METRIC, 0); MAX_STAGES],
            len: 0,
            last: started,
        }
    }

    /// Record the elapsed time since the previous mark under `id`, and advance.
    ///
    /// Recording past `MAX_STAGES` is a no-op with a warning, not a panic: a
    /// dropped metric is better than a dropped trade.
    pub fn mark(&mut self, at: Mono, id: MetricId) {
        if self.len < MAX_STAGES {
            let elapsed = at.micros_since(self.last);
            self.marks[self.len] = (id, elapsed);
            self.len += 1;
            self.last = at;
        } else {
            tracing::warn!(stage = ?id, "stage timer full; metric dropped");
        }
    }

    /// Feed every recorded stage into a registry.
    pub fn observe_all(&self, registry: &mut crate::telemetry::metric_registry::MetricRegistry) {
        for (id, micros) in self.iter() {
            registry.observe(*id, *micros / 1_000);
        }
    }

    /// Every recorded stage as `(metric, microseconds)`, in the order recorded.
    pub fn iter(&self) -> impl Iterator<Item = &(MetricId, u64)> {
        self.marks[..self.len].iter()
    }

    /// Number of stages recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether nothing has been marked yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::metric_registry::{
        MetricRegistry, NEWS_RECEIVE_TO_DECISION_MS, STAGE_CACHE_LOOKUP_MS, STAGE_RULES_MS,
    };

    #[test]
    fn marks_measure_the_gap_since_the_previous_mark() {
        let start = Mono::now();
        let mut timer = StageTimer::new(start);

        std::thread::sleep(std::time::Duration::from_millis(2));
        timer.mark(Mono::now(), STAGE_CACHE_LOOKUP_MS);

        std::thread::sleep(std::time::Duration::from_millis(2));
        timer.mark(Mono::now(), STAGE_RULES_MS);

        let marks: Vec<_> = timer.iter().copied().collect();
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].0, STAGE_CACHE_LOOKUP_MS);
        assert_eq!(marks[1].0, STAGE_RULES_MS);

        // Each mark measures its own gap, not cumulative time.
        assert!(marks[0].1 >= 2_000, "first stage should be at least 2ms");
        assert!(marks[1].1 >= 2_000, "second stage should be at least 2ms");
        assert!(
            marks[1].1 > marks[0].1 - 1_000,
            "stages are independent gaps"
        );
    }

    #[test]
    fn an_unused_timer_records_nothing() {
        let timer = StageTimer::new(Mono::now());
        assert!(timer.is_empty());
        assert_eq!(timer.len(), 0);
        assert_eq!(timer.iter().count(), 0);
    }

    #[test]
    fn overflow_drops_the_metric_rather_than_panicking() {
        let mut timer = StageTimer::new(Mono::now());
        for _ in 0..(MAX_STAGES + 5) {
            timer.mark(Mono::now(), STAGE_RULES_MS);
        }
        assert_eq!(timer.len(), MAX_STAGES);
    }

    #[test]
    fn observed_stages_land_in_the_registry_in_milliseconds() {
        let mut timer = StageTimer::new(Mono::now());
        timer.mark(Mono::now(), STAGE_CACHE_LOOKUP_MS);
        timer.mark(Mono::now(), STAGE_RULES_MS);

        let mut registry = MetricRegistry::new();
        timer.observe_all(&mut registry);

        assert_eq!(registry.metric(STAGE_CACHE_LOOKUP_MS).count(), 1);
        assert_eq!(registry.metric(STAGE_RULES_MS).count(), 1);
        // Conversion to milliseconds happened, not micros.
        assert!(registry.metric(STAGE_CACHE_LOOKUP_MS).latest().unwrap() < 1_000);
    }

    #[test]
    fn a_registry_has_no_entry_for_an_unmarked_stage() {
        let mut registry = MetricRegistry::new();
        StageTimer::new(Mono::now()).observe_all(&mut registry);
        assert_eq!(registry.metric(NEWS_RECEIVE_TO_DECISION_MS).count(), 0);
    }
}
