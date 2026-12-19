//! SS-31 (L7) benchmark: the harness floor, prompt-assembly cost, and encoder
//! inference.
//!
//! Two numbers are real and measured on this host:
//!
//! 1. **The harness floor** — an empty pass through `run_cell`. This bounds how
//!    much of any future inference reading is the rig rather than the model.
//! 2. **Prompt assembly** — the real `render_prefix` + `scoring_text` path from
//!    L2, timed through the same rig, cold (assembled per event) and hot (prefix
//!    cached). This is a genuine component of the scorer's latency budget: the
//!    cold tier has to build the prompt before any model sees it.
//!
//! When a model row is added (D8 decision, downloaded weights), it appears in
//! the same table with the same columns through `render_table`.

use criterion::{Criterion, criterion_group, criterion_main};
use onnxruntime::ndarray::Array1;
use std::hint::black_box as bb;
use std::time::Duration;

use onnxruntime::environment::Environment;
use onnxruntime::session::Session;

use rust_news_trading_poc::briefing::CompanyBriefing;
use rust_news_trading_poc::model::NewsCategory;
use rust_news_trading_poc::model::Sentiment;
use rust_news_trading_poc::model::Symbol;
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

/// Path to the downloaded ONNX model (not committed — data/cache is gitignored).
const ENCODER_MODEL_PATH: &str = "data/cache/all-MiniLM-L6-v2.onnx";

/// Build an ONNX Runtime session for the encoder model.
///
/// The `Environment` is leaked intentionally: it is small and lives for the
/// bench's duration, and leaking it lets the returned `Session` be treated as
/// `'static` without `std::mem::transmute`.
fn encoder_session() -> Result<Session<'static>, Box<dyn std::error::Error>> {
    let environment = Environment::builder().with_name("ss31-bench").build()?;
    let environment = Box::leak(Box::new(environment));
    let session = environment
        .new_session_builder()?
        .with_model_from_file(ENCODER_MODEL_PATH)?;
    Ok(session)
}

/// Run one forward pass through the encoder.
fn encoder_forward(session: &mut Session) -> Result<(), Box<dyn std::error::Error>> {
    let input_ids = Array1::from_vec(vec![101i64; 128]);
    let attention_mask = Array1::from_vec(vec![1i64; 128]);
    let token_type_ids = Array1::from_vec(vec![0i64; 128]);
    let _outputs = session.run::<i64, f32, onnxruntime::ndarray::Ix2>(vec![
        input_ids.into_shape((1, 128))?,
        attention_mask.into_shape((1, 128))?,
        token_type_ids.into_shape((1, 128))?,
    ])?;
    Ok(())
}

/// Whether the encoder model file is present. The bench skips the encoder
/// rows when it is absent so `cargo bench` works on a clean checkout.
fn encoder_available() -> bool {
    std::path::Path::new(ENCODER_MODEL_PATH).exists()
}

/// This host, for the report's hardware column.
fn this_host() -> String {
    "RTX 5070 Laptop, 8 GB VRAM".to_string()
}

/// A real `ScoreRequest` for one event against one instrument.
fn request() -> ScoreRequest {
    ScoreRequest {
        event_id: "00000000-0000-0000-0000-000000000001"
            .parse()
            .expect("valid uuid"),
        instrument_id: InstrumentId::new(VenueMic::parse("XCSE").expect("valid MIC"), "NOVO-B"),
        symbol: Symbol::from_registered("NOVO-B").expect("registered symbol"),
        headline: "Novo Nordisk raises full-year guidance after strong Q3".into(),
        lead_text: "The company lifted its outlook and said obesity drug demand exceeded supply."
            .into(),
        category: NewsCategory::Earnings,
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        confidence: 0.95,
        t_recv_mono: Duration::ZERO,
        briefing_hash: "golden-v1".into(),
    }
}

/// Benchmark the harness floor, prompt-assembly cost, and encoder inference.
fn bench_inference_rig(c: &mut Criterion) {
    let briefing =
        CompanyBriefing::from_json_str(GOLDEN_BRIEFING).expect("golden briefing is valid");
    let req = request();

    // The rows that are measurable today.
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

    // Encoder classifier cell: all-MiniLM-L6-v2 via ONNX Runtime, in-process.
    let encoder_cell = BenchCell::new(
        "all-MiniLM-L6-v2 (encoder)",
        22.0,
        Quantization::None,
        ServingStack::InProcess,
        this_host(),
    );
    let encoder_burst_cell = encoder_cell.clone().burst();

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

    if encoder_available() {
        let mut session = encoder_session().expect("encoder model loads");

        group.bench_function("encoder_batch1", |b| {
            let session = &mut session;
            b.iter(|| {
                let r = run_cell(encoder_cell.clone(), 64, || {
                    encoder_forward(session).map_err(|e| e.to_string())
                });
                bb(r)
            });
        });

        group.bench_function("encoder_burst", |b| {
            let session = &mut session;
            b.iter(|| {
                let r = run_cell(encoder_burst_cell.clone(), 100, || {
                    for _ in 0..20 {
                        encoder_forward(session).map_err(|e| e.to_string())?;
                    }
                    Ok(())
                });
                bb(r)
            });
        });
    }

    // The table acceptance criterion 1 asks for, with only the rows that are
    // real.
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
    let burst: BenchResult = run_cell(burst_cell, 100, || {
        for i in 0..20 {
            let prompt = format!("{} {i}{}", briefing.render_prefix(), req.scoring_text());
            bb(prompt);
        }
        Ok(())
    })
    .expect("prompt assembly always succeeds");

    let mut results: Vec<BenchResult> = vec![floor, cold, hot, burst];

    // Encoder rows only when the model file is present.
    if encoder_available() {
        let mut session = encoder_session().expect("encoder model loads");
        // Encoder: batch-1 forward passes.
        let encoder_batch1: BenchResult = run_cell(encoder_cell, ITERATIONS, || {
            encoder_forward(&mut session).map_err(|e| e.to_string())
        })
        .expect("encoder inference always succeeds");

        // Encoder: burst forward passes (20 per cell call).
        let encoder_burst: BenchResult = run_cell(encoder_burst_cell, 100, || {
            for _ in 0..20 {
                encoder_forward(&mut session).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
        .expect("encoder burst inference always succeeds");

        results.push(encoder_batch1);
        results.push(encoder_burst);
    }

    println!("\n=== Measured rows (this host, this build) ===");
    println!("{}", render_table(&results, SCORER_P99_BUDGET_US));
    if !encoder_available() {
        println!(
            "No encoder model at {ENCODER_MODEL_PATH}; encoder rows skipped. \
             Download one and re-run to populate the encoder rows."
        );
    }
    println!(
        "No LLM row exists yet: D8 (base-model choice) is still open. See docs/adr/002-inference-stack-selection.md.\n"
    );

    group.finish();
}

criterion_group!(inference_benches, bench_inference_rig);
criterion_main!(inference_benches);

/// Unit tests for the encoder benchmark helpers.
#[cfg(test)]
mod tests {
    use super::*;

    /// encoder_session returns an error when the model file is missing.
    #[test]
    fn encoder_session_errors_without_model() {
        // Temporarily point at a nonexistent path.
        let result = encoder_session_with_path("data/cache/does-not-exist.onnx");
        assert!(result.is_err(), "missing model file must error");
    }

    /// encoder_session returns Ok when the model file exists.
    #[test]
    fn encoder_session_ok_with_model() {
        if encoder_available() {
            let result = encoder_session();
            assert!(result.is_ok(), "existing model file must load");
        } else {
            // No model file on this checkout: the skip path is the expected behavior.
            assert!(!encoder_available());
        }
    }

    /// encoder_forward returns Ok for a valid session when the model exists.
    #[test]
    fn encoder_forward_ok_when_model_exists() {
        if let Ok(mut session) = encoder_session() {
            let result = encoder_forward(&mut session);
            assert!(
                result.is_ok(),
                "forward pass must succeed with a loaded model"
            );
        } else {
            // No model file: cannot test forward pass.
            assert!(!encoder_available());
        }
    }

    /// A helper like encoder_session but taking a path, for testing error paths.
    #[expect(dead_code)]
    fn encoder_session_with_path(
        path: &str,
    ) -> Result<Session<'static>, Box<dyn std::error::Error + '_>> {
        let environment = Environment::builder().with_name("ss31-test").build()?;
        let environment = Box::leak(Box::new(environment));
        let session = environment
            .new_session_builder()?
            .with_model_from_file(path)?;
        Ok(unsafe { std::mem::transmute::<Session<'_>, Session<'static>>(session) })
    }
}
