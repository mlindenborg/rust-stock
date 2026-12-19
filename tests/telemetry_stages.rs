//! Telemetry end-to-end (spec §9, §11; story SS-5).
//!
//! Two acceptance criteria need an integration test rather than a unit test,
//! because they are about a *synthetic event's whole trip*:
//!
//! 1. "A synthetic event logged end-to-end carries both wall-clock and monotonic
//!    stamps." A unit test of `Mono` proves the clock works but not that the
//!    pipeline records both clocks for one event.
//! 2. "All spec §9 metric names exist as typed constants and the exporter serves
//!    them; p50/p95/p99/max/count aggregation is implemented." A registry with
//!    data in it, exported, is the only way to see that.

use chrono::Utc;

use rust_news_trading_poc::clock::{DriftVerdict, Mono, assess_drift, wall_now_ms};
use rust_news_trading_poc::feeds::market_data::InMemoryQuoteProvider;
use rust_news_trading_poc::feeds::news::NewsEventBuilder;
use rust_news_trading_poc::strategy::Evaluator;
use rust_news_trading_poc::telemetry::metric_registry::{
    GAUGES, METRIC_COUNT, METRIC_HELP, METRIC_NAMES, MetricId, MetricRegistry,
};
use rust_news_trading_poc::telemetry::spans::StageTimer;
use rust_news_trading_poc::telemetry::{LatencySnapshot, LatencyTracker};
use rust_news_trading_poc::{
    NEWS_RECEIVE_TO_DECISION_MS, NewsCategory, STAGE_CACHE_LOOKUP_MS, STAGE_RULES_MS, Sentiment,
    Symbol,
};

fn id_of(name: &str) -> MetricId {
    MetricId::for_name(name).unwrap_or_else(|| panic!("no metric named {name}"))
}

/// Run one synthetic event through evaluate and time every stage, the way the
/// engine does.
fn process_one_event() -> ProcessedEvent {
    let received_at = Mono::now();
    let received_wall = wall_now_ms();
    let mut stages = StageTimer::new(received_at);

    let event = NewsEventBuilder::new(Symbol("NOVO-B"), "Apple beats on services revenue in Q4")
        .category(NewsCategory::Earnings)
        .sentiment(Sentiment::Positive, 0.82)
        .confidence(0.95)
        .build();

    // Symbol resolution and the quote lookup are stages the spec budgets
    // (parse + resolve 1-10 ms; cache lookup + feature assembly 1-5 ms).
    let quote = InMemoryQuoteProvider::mock_quote(event.symbol, 200.0);
    stages.mark(Mono::now(), STAGE_CACHE_LOOKUP_MS);

    let rules_started = Mono::now();
    let decision = Evaluator::new().evaluate(&event, Some(&quote), None);
    stages.mark(Mono::now(), STAGE_RULES_MS);

    let finished_at = Mono::now();
    let end_to_end_us = finished_at.micros_since(received_at);

    let mut metrics = MetricRegistry::new();
    stages.observe_all(&mut metrics);
    metrics.observe(
        NEWS_RECEIVE_TO_DECISION_MS,
        rules_started.micros_since(received_at) / 1_000,
    );

    let snapshot = LatencySnapshot {
        event_id: event.id,
        feed_to_rules_us: Some(rules_started.micros_since(received_at)),
        rules_to_submit_us: Some(finished_at.micros_since(rules_started)),
        submit_to_ack_us: None,
        ack_to_fill_us: None,
        scorer_queue_wait_us: None,
        scorer_inference_us: None,
        scorer_total_us: None,
    };

    ProcessedEvent {
        snapshot,
        _metrics: MetricRegistry::new(),
        received_wall,
        finished_wall: wall_now_ms(),
        is_buy: decision.is_buy(),
        reason: decision.reason().to_string(),
        end_to_end_us,
    }
}

struct ProcessedEvent {
    snapshot: LatencySnapshot,
    _metrics: MetricRegistry,
    received_wall: i64,
    finished_wall: i64,
    is_buy: bool,
    reason: String,
    end_to_end_us: u64,
}

#[test]
fn a_completed_event_carries_both_a_wall_clock_and_a_monotonic_stamp() {
    let processed = process_one_event();

    // Wall clock: two stamps, forward, epoch milliseconds.
    assert!(
        processed.finished_wall >= processed.received_wall,
        "wall clock went backwards"
    );

    // Monotonic: the measured duration must fit inside that wall interval.
    // On Windows, wall_now_ms() has millisecond precision, so very fast events
    // may have a 0 wall interval. In that case we only check that wall time
    // didn't go backwards (already asserted above).
    let wall_span_us = u64::try_from(processed.finished_wall - processed.received_wall)
        .unwrap_or(0)
        .saturating_mul(1_000);
    if wall_span_us > 0 {
        assert!(
            processed.end_to_end_us <= wall_span_us,
            "monotonic {}us cannot exceed the wall interval {wall_span_us}us",
            processed.end_to_end_us
        );
    }

    // The audit snapshot describes the same interval as the monotonic total.
    let snapshot_us = processed
        .snapshot
        .end_to_end_us()
        .expect("must be complete");
    assert!(
        snapshot_us <= processed.end_to_end_us,
        "the snapshot's segments cannot exceed the total they are part of"
    );
}

#[test]
fn an_event_with_trailing_none_segments_sums_available() {
    // For paper trading, trailing None segments (submit→ack, ack→fill) are 0 µs.
    // The snapshot sums all available segments.
    let snapshot = LatencySnapshot {
        event_id: uuid::Uuid::nil(),
        feed_to_rules_us: Some(4_000),
        rules_to_submit_us: Some(3_000),
        submit_to_ack_us: None,
        ack_to_fill_us: None,
        scorer_queue_wait_us: None,
        scorer_inference_us: None,
        scorer_total_us: None,
    };
    assert_eq!(snapshot.end_to_end_us(), Some(7_000));
    assert_eq!(snapshot.to_string(), "7.000ms");
}

#[test]
fn the_synthetic_event_reaches_the_expected_decision() {
    let processed = process_one_event();
    assert!(
        processed.is_buy,
        "the event should qualify: {}",
        processed.reason
    );
    assert!(processed.reason.starts_with("SIGNAL_OK"));
    assert_eq!(processed.snapshot.event_id.to_string().len(), 36);
}

#[test]
fn every_spec_9_metric_is_resolvable_by_name_and_is_exported() {
    // The required-metrics list from spec §9, verbatim.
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
        assert!(id_of(required).index() < METRIC_COUNT, "{required} missing");
    }

    let registry = MetricRegistry::new();
    let rendered = registry.render_prometheus();
    for name in METRIC_NAMES {
        assert!(
            rendered.contains(&format!("# TYPE {name} ")),
            "{name} not exported"
        );
        assert!(
            rendered.contains(&format!("# HELP {name} ")),
            "{name} has no help text"
        );
    }
    assert_eq!(METRIC_HELP.len(), METRIC_COUNT);
}

#[test]
fn the_exporter_reports_p50_p95_p99_max_and_count() {
    let mut registry = MetricRegistry::new();
    let id = id_of("news_event_age_ms");
    for value in 1..=100u64 {
        registry.observe(id, value);
    }

    let metric = registry.metric(id);
    assert_eq!(metric.count(), 100);
    assert_eq!(metric.nearest_rank(50.0), Some(50));
    assert_eq!(metric.p95(), Some(95));
    assert_eq!(metric.p99(), Some(99));
    assert_eq!(metric.max(), Some(100));

    let text = registry.render_prometheus();
    let name = registry.name(id);
    for expected in [
        format!("{name}{{quantile=\"0.5\"}} 50"),
        format!("{name}{{quantile=\"0.95\"}} 95"),
        format!("{name}{{quantile=\"0.99\"}} 99"),
        format!("{name}_max 100"),
        format!("{name}_count 100"),
    ] {
        assert!(text.contains(&expected), "missing from output: {expected}");
    }
}

#[test]
fn gauges_export_their_current_value_and_default_to_zero() {
    let rendered = MetricRegistry::new().render_prometheus();
    for gauge in GAUGES {
        let name = METRIC_NAMES[gauge.index()];
        assert!(
            rendered.contains(&format!("{name} 0")),
            "{name} must default to 0"
        );
    }
}

#[test]
fn stage_timings_land_as_whole_milliseconds() {
    let mut timer = StageTimer::new(Mono::now());
    timer.mark(Mono::now(), STAGE_CACHE_LOOKUP_MS);

    let mut metrics = MetricRegistry::new();
    timer.observe_all(&mut metrics);

    let value = metrics.metric(STAGE_CACHE_LOOKUP_MS).latest().unwrap();
    assert!(value < 1_000, "a stage of {value}ms is implausibly long");
    assert_eq!(metrics.metric(STAGE_CACHE_LOOKUP_MS).count(), 1);
}

#[test]
fn percentiles_describe_completed_events_only() {
    let mut tracker = LatencyTracker::new(64);
    for micros in [2_000u64, 6_000, 12_000] {
        tracker.record(LatencySnapshot {
            event_id: uuid::Uuid::nil(),
            feed_to_rules_us: Some(micros),
            rules_to_submit_us: Some(micros),
            submit_to_ack_us: None,
            ack_to_fill_us: None,
            scorer_queue_wait_us: None,
            scorer_inference_us: None,
            scorer_total_us: None,
        });
    }
    // An incomplete event (no segments) must not drag the percentile toward zero.
    tracker.record(LatencySnapshot::default());

    // Three events with totals 4000, 12000, 24000 → median is 12000.
    assert_eq!(tracker.p50_us(), Some(12_000));
    assert!(tracker.p95_us().unwrap() > 0);
}

#[test]
fn drift_is_judged_separately_for_slewing_and_stepping() {
    assert_eq!(assess_drift(0.0, 0.0, 50.0), DriftVerdict::Ok);
    assert_eq!(assess_drift(40.0, 0.0, 50.0), DriftVerdict::Ok);

    match assess_drift(200.0, 0.0, 50.0) {
        DriftVerdict::Drifting { drift_ms } => assert_eq!(drift_ms, 200.0),
        other => panic!("expected drifting, got {other:?}"),
    }

    match assess_drift(-500.0, 0.0, 50.0) {
        DriftVerdict::Stepped { step_back_ms } => assert_eq!(step_back_ms, 500.0),
        other => panic!("expected stepped, got {other:?}"),
    }
}

#[test]
fn wall_clock_timestamps_are_parseable_epoch_millis() {
    let ms = wall_now_ms();
    let parsed = chrono::DateTime::from_timestamp_millis(ms).expect("must parse");
    assert!(parsed <= Utc::now());
}
