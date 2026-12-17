//! SS-31 (L7) benchmark: the harness floor and the prompt-assembly cost.
//!
//! Two numbers, both real, both taken on this host:
//!
//! 1. **The harness floor** — an empty pass through `run_cell`. This bounds how
//!    much of any future inference reading is the rig rather than the model.
//! 2. **Prompt assembly** — the real `render_prefix` + `scoring_text` path from
//!    L2, timed through the same rig, cold (assembled per event) and hot (prefix
//!    cached). This is a genuine component of the scorer's latency budget: the
//!    cold tier has to build the prompt before any model sees it.
//!
//! Both are rendered through `render_table`, which is the shape acceptance
//! criterion 1 asks for, so when D8 lands and a model row is added it appears in
//! the same table with the same columns.
//!
//! ## What is deliberately absent
//!
//! There is no model here. No weights exist on this host, no base model has been
//! chosen (D8), and a fabricated inference loop would produce a table that looks
//! like evidence and is not. When D8 lands, a row is added by passing a closure
//! that runs one forward pass — the rig does not change.

use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box as bb;
use std::time::Duration;

use rust_news_trading_poc::briefing::CompanyBriefing;
use rust_news_trading_poc::model::instrument::InstrumentId;
use rust_news_trading_poc::scoring::ScoreRequest;
use rust_news_trading_poc::scoring::bench_matrix::{
    BenchCell, BenchResult, Quantization, SCORER_P99_BUDGET_US, ServingStack, render_table,
    run_cell,
};
use rust_news_trading_poc::venues::VenueMic;

const GOLDEN_BRIEFING: &str =
    include_str!("../data/fixtures/briefings/golden-company-briefing-v1.json");

const ITERATIONS: usize = 2_000;

/// This host, for the report's hardware column.
fn this_host() -> String {
    "see docs/adr/002 (measured per run)".to_string()
}

/// A real `ScoreRequest` for one event against one instrument.
fn request() -> ScoreRequest {
    ScoreRequest {
        event_id: "00000000-0000-0000-0000-000000000001"
            .parse()
            .expect("valid uuid"),
        instrument_id: InstrumentId::new(VenueMic::parse("XCSE").expect("valid MIC"), "NOVO-B"),
        headline: "Novo Nordisk raises full-year guidance after strong Q3".into(),
        lead_text: "The company lifted its outlook and said obesity drug demand exceeded supply."
            .into(),
        t_recv_mono: Duration::ZERO,
        briefing_hash: "golden-v1".into(),
    }
}

/// Benchmark the harness floor and the prompt-assembly cost, then print the
/// table they produce.
fn bench_inference_rig(c: &mut Criterion) {
    let briefing =
        CompanyBriefing::from_json_str(GOLDEN_BRIEFING).expect("golden briefing is valid");
    let req = request();

    // The rows that are measurable today. No model row: D8 has not picked one.
    let floor_cell = BenchCell::new(
        "harness-floor",
        0.0,
        Quantization::None,
        ServingStack::InProcess,
        this_host(),
    );
    let cold_cell = BenchCell::new(
        "prompt-assembly (no model)",
        0.0,
        Quantization::None,
        ServingStack::InProcess,
        this_host(),
    );
    let hot_cell = BenchCell::new(
        "prompt-assembly (no model)",
        0.0,
        Quantization::None,
        ServingStack::InProcess,
        this_host(),
    )
    .hot();
    // The burst row is prompt assembly under SS-22's 20-events-in-one-second
    // load, not a model row: it is the cost the cold tier pays per event when a
    // burst arrives, which is exactly what the burst axis of the matrix is for.
    let burst_cell = BenchCell::new(
        "prompt-assembly (no model)",
        0.0,
        Quantization::None,
        ServingStack::InProcess,
        this_host(),
    )
    .burst();

    let mut group = c.benchmark_group("inference_rig");
    group.sample_size(50);

    println!("\n=== SS-31 (L7): inference rig ===");
    println!("measuring over {ITERATIONS} iterations; the first is discarded as warm-up\n");

    group.bench_function("harness_floor", |b| {
        b.iter(|| {
            let r = run_cell(floor_cell.clone(), 64, || Ok(()));
            bb(r)
        });
    });

    group.bench_function("prompt_assembly_cold", |b| {
        b.iter(|| {
            // Cold: the briefing prefix is re-rendered per event.
            let r = run_cell(cold_cell.clone(), 256, || {
                let prompt = format!("{}{}", briefing.render_prefix(), req.scoring_text());
                bb(prompt);
                Ok(())
            });
            bb(r)
        });
    });

    group.bench_function("prompt_assembly_hot", |b| {
        // Hot: the prefix is rendered once and reused, as the prefix cache would.
        let cached = briefing.render_prefix();
        b.iter(|| {
            let cached = bb(&cached);
            let r = run_cell(hot_cell.clone(), 256, || {
                let prompt = format!("{}{}", cached, req.scoring_text());
                bb(prompt);
                Ok(())
            });
            bb(r)
        });
    });

    // The table acceptance criterion 1 asks for, with only the rows that are
    // real. The empty model column is the honest state of this story.
    let floor: BenchResult =
        run_cell(floor_cell, ITERATIONS, || Ok(())).expect("timing always succeeds");
    let cold: BenchResult = run_cell(cold_cell, ITERATIONS, || {
        let prompt = format!("{}{}", briefing.render_prefix(), req.scoring_text());
        bb(prompt);
        Ok(())
    })
    .expect("prompt assembly always succeeds");
    let cached = briefing.render_prefix();
    let hot: BenchResult = run_cell(hot_cell, ITERATIONS, || {
        let prompt = format!("{}{}", bb(&cached), req.scoring_text());
        bb(prompt);
        Ok(())
    })
    .expect("prompt assembly always succeeds");

    // Burst: one pass assembles all 20 events of SS-22's one-second case, so the
    // row is the per-pass cost of a burst rather than of a single event.
    let burst: BenchResult = run_cell(burst_cell, 500, || {
        for i in 0..20 {
            let prompt = format!("{} {i}{}", briefing.render_prefix(), req.scoring_text());
            bb(prompt);
        }
        Ok(())
    })
    .expect("prompt assembly always succeeds");

    println!("\n=== Measured rows (this host, this build) ===");
    println!(
        "{}",
        render_table(&[floor, cold, hot, burst], SCORER_P99_BUDGET_US)
    );
    println!("No model row exists: D8 (base-model choice) has not been made and no weights");
    println!("are present. See docs/adr/002-inference-stack-selection.md.\n");

    group.finish();
}

criterion_group!(inference_benches, bench_inference_rig);
criterion_main!(inference_benches);
