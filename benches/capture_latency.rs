use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box as bb;
use std::time::Duration;

use rust_news_trading_poc::capture::{
    AsyncCaptureConfig, AsyncCaptureLayer, CaptureConfig, CaptureLayer,
};

use chrono::Utc;
use tempfile::tempdir;

/// Benchmark the sync CaptureLayer (direct writes).
fn bench_sync_capture(c: &mut Criterion) {
    let mut group = c.benchmark_group("sync_capture");
    group.measurement_time(Duration::from_secs(10));
    group.sample_size(1000);

    #[derive(serde::Serialize)]
    struct TestEvent {
        seq: u64,
        symbol: String,
        price: f64,
        volume: u64,
    }

    for capacity in [100, 1000, 10000] {
        group.throughput(Throughput::Elements(capacity as u64));
        group.bench_with_input(
            BenchmarkId::new("write_raw", capacity),
            &capacity,
            |b, &_cap| {
                let dir = tempdir().unwrap();
                let config = CaptureConfig {
                    base_dir: dir.path().to_path_buf(),
                    retention: rust_news_trading_poc::capture::RetentionPolicy {
                        retention_days: 30,
                    },
                };
                let layer = CaptureLayer::try_new(config).unwrap();
                layer.register_stream("quotes", None);

                let mut seq = 0u64;
                b.iter(|| {
                    let event = TestEvent {
                        seq: bb(seq),
                        symbol: "AAPL".into(),
                        price: 150.0 + (seq as f64 * 0.01),
                        volume: 1000,
                    };
                    seq = seq.wrapping_add(1);
                    layer.write_raw("quotes", &event).unwrap();
                    bb(());
                });
            },
        );
    }

    group.finish();
}

/// Benchmark the async CaptureLayer (bounded channel writes).
fn bench_async_capture(c: &mut Criterion) {
    let mut group = c.benchmark_group("async_capture");
    group.measurement_time(Duration::from_secs(10));
    group.sample_size(1000);

    #[derive(serde::Serialize)]
    struct TestEvent {
        seq: u64,
        symbol: String,
        price: f64,
        volume: u64,
    }

    for capacity in [100, 1000, 10000] {
        group.throughput(Throughput::Elements(capacity as u64));
        group.bench_with_input(
            BenchmarkId::new("try_write_raw", capacity),
            &capacity,
            |b, &cap| {
                let dir = tempdir().unwrap();
                let config = AsyncCaptureConfig {
                    base_dir: dir.path().to_path_buf(),
                    channel_capacity: cap,
                };
                let layer = AsyncCaptureLayer::try_new(config).unwrap();
                layer.register_stream("quotes", None);

                let mut seq = 0u64;
                b.iter(|| {
                    let event = TestEvent {
                        seq: bb(seq),
                        symbol: "AAPL".into(),
                        price: 150.0 + (seq as f64 * 0.01),
                        volume: 1000,
                    };
                    seq = seq.wrapping_add(1);
                    layer.try_write_raw("quotes", &event).unwrap();
                    bb(());
                });
            },
        );
    }

    group.finish();
}

/// Benchmark async capture with provenance (full envelope).
fn bench_async_capture_with_provenance(c: &mut Criterion) {
    let mut group = c.benchmark_group("async_capture_provenance");
    group.measurement_time(Duration::from_secs(10));
    group.sample_size(500);

    #[derive(serde::Serialize)]
    struct NewsEvent {
        seq: u64,
        headline: String,
        source: String,
        timestamp: i64,
    }

    let dir = tempdir().unwrap();
    let config = AsyncCaptureConfig {
        base_dir: dir.path().to_path_buf(),
        channel_capacity: 10_000,
    };
    let layer = AsyncCaptureLayer::try_new(config).unwrap();
    layer.register_stream("news", None);

    let mut seq = 0u64;
    group.bench_function("try_write_with_provenance", |b| {
        b.iter(|| {
            let event = NewsEvent {
                seq: bb(seq),
                headline: "Company beats earnings estimates".into(),
                source: "reuters".into(),
                timestamp: Utc::now().timestamp(),
            };
            seq = seq.wrapping_add(1);
            let prov = rust_news_trading_poc::capture::schema::Provenance {
                source: "reuters_feed".into(),
                t_provider: Utc::now(),
                t_received: Utc::now(),
            };
            bb(layer
                .try_write_with_provenance("news", seq.to_string(), event, prov)
                .unwrap());
        });
    });

    group.finish();
}

/// Benchmark the hot-path decision simulation with capture.
///
/// This simulates a decision path that:
/// 1. Receives a news event
/// 2. Evaluates it (trivial work)
/// 3. Writes to capture layer
/// 4. Returns decision
///
/// The benchmark measures the added latency of step 3.
fn bench_decision_path_with_capture(c: &mut Criterion) {
    let mut group = c.benchmark_group("decision_path");
    group.measurement_time(Duration::from_secs(15));
    group.sample_size(2000);

    #[derive(serde::Serialize)]
    struct DecisionInput {
        event_id: u64,
        symbol: String,
        score: f32,
    }

    // Baseline: decision without capture
    group.bench_function("decision_only", |b| {
        let mut event_id = 0u64;
        b.iter(|| {
            let input = DecisionInput {
                event_id: bb(event_id),
                symbol: "AAPL".into(),
                score: 0.85,
            };
            event_id = event_id.wrapping_add(1);
            // Simulate minimal decision work
            let decision = if input.score > 0.5 { "BUY" } else { "NO-BUY" };
            bb(decision)
        });
    });

    // With sync capture
    let dir = tempdir().unwrap();
    let config = CaptureConfig {
        base_dir: dir.path().to_path_buf(),
        retention: rust_news_trading_poc::capture::RetentionPolicy { retention_days: 30 },
    };
    let sync_layer = CaptureLayer::try_new(config).unwrap();
    sync_layer.register_stream("decisions", None);

    group.bench_function("decision_with_sync_capture", |b| {
        let mut event_id = 0u64;
        b.iter(|| {
            let input = DecisionInput {
                event_id: bb(event_id),
                symbol: "AAPL".into(),
                score: 0.85,
            };
            event_id = event_id.wrapping_add(1);
            let decision = if input.score > 0.5 { "BUY" } else { "NO-BUY" };
            // Write to capture (sync)
            sync_layer.write_raw("decisions", &input).unwrap();
            bb(());
            bb(decision)
        });
    });

    // With async capture (bounded channel)
    let dir2 = tempdir().unwrap();
    let config2 = AsyncCaptureConfig {
        base_dir: dir2.path().to_path_buf(),
        channel_capacity: 10_000,
    };
    let async_layer = AsyncCaptureLayer::try_new(config2).unwrap();
    async_layer.register_stream("decisions", None);

    group.bench_function("decision_with_async_capture", |b| {
        let mut event_id = 0u64;
        b.iter(|| {
            let input = DecisionInput {
                event_id: bb(event_id),
                symbol: "AAPL".into(),
                score: 0.85,
            };
            event_id = event_id.wrapping_add(1);
            let decision = if input.score > 0.5 { "BUY" } else { "NO-BUY" };
            // Write to capture (async, non-blocking)
            async_layer.try_write_raw("decisions", &input).unwrap();
            bb(());
            bb(decision)
        });
    });

    group.finish();
}

/// Benchmark flush/close overhead.
fn bench_flush_overhead(c: &mut Criterion) {
    let mut group = c.benchmark_group("flush_overhead");
    group.measurement_time(Duration::from_secs(10));
    group.sample_size(100);

    #[derive(serde::Serialize)]
    struct Event {
        seq: u64,
        data: String,
    }

    group.bench_function("sync_flush_1000_records", |b| {
        b.iter(|| {
            let dir = tempdir().unwrap();
            let config = CaptureConfig {
                base_dir: dir.path().to_path_buf(),
                retention: rust_news_trading_poc::capture::RetentionPolicy { retention_days: 30 },
            };
            let layer = CaptureLayer::try_new(config).unwrap();
            layer.register_stream("events", None);

            for i in 0..1000 {
                layer
                    .write_raw(
                        "events",
                        &Event {
                            seq: i,
                            data: "x".repeat(100),
                        },
                    )
                    .unwrap();
            }
            layer.flush().unwrap();
            bb(());
        });
    });

    group.bench_function("async_flush_1000_records", |b| {
        b.iter(|| {
            let dir = tempdir().unwrap();
            let config = AsyncCaptureConfig {
                base_dir: dir.path().to_path_buf(),
                channel_capacity: 10_000,
            };
            let layer = AsyncCaptureLayer::try_new(config).unwrap();
            layer.register_stream("events", None);

            for i in 0..1000 {
                layer
                    .try_write_raw(
                        "events",
                        &Event {
                            seq: i,
                            data: "x".repeat(100),
                        },
                    )
                    .unwrap();
            }
            layer.flush().unwrap();
            bb(());
        });
    });

    group.finish();
}

criterion_group!(
    capture_benches,
    bench_sync_capture,
    bench_async_capture,
    bench_async_capture_with_provenance,
    bench_decision_path_with_capture,
    bench_flush_overhead
);
criterion_main!(capture_benches);
