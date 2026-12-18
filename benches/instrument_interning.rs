//! SS-44 (T18) benchmark: instrument interning lookup cost.
//!
//! Two numbers, both measured, and the acceptance criterion is that they hold:
//!
//! 1. **Zero allocations per lookup**, counted with a counting global allocator.
//!    This is the one that the previous implementation failed: `resolve` called
//!    `to_ascii_uppercase()` on the input, so every lookup allocated a `String`.
//!    Since the resolver exists to map a *provider* symbol to an id, and
//!    providers send whatever case they like, that allocation was on the hot path
//!    and not a rare path.
//! 2. **p99 < 1 µs at 2,000 instruments**, with the run count reported.
//!
//! The measurement deliberately looks up tickers in **mixed case and with
//! whitespace**, because that is what a provider actually sends. A benchmark that
//! only looked up already-normalised text would pass on an allocating
//! implementation.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box as bb;
use std::sync::atomic::{AtomicUsize, Ordering};

use criterion::{Criterion, criterion_group, criterion_main};
use rust_news_trading_poc::model::intern::SymbolTable;
use rust_news_trading_poc::venues::VenueMic;

/// Instruments the bench builds, matching the acceptance criterion's count.
const INSTRUMENTS: usize = 2_000;

/// Lookups per measured iteration. One lookup is below the clock's resolution on
/// some hosts, so a batch is timed and divided.
const LOOKUPS_PER_ITERATION: usize = 100;

/// Timed iterations. The run count is reported with every figure.
const ITERATIONS: usize = 2_000;

/// Allocation counter. Only read around the measured region; the harness's own
/// allocations are deliberately not counted.
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// Nearest-rank percentile over **already sorted** values.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((p / 100.0) * sorted.len() as f64).ceil().max(1.0) as usize;
    sorted[(rank - 1).min(sorted.len() - 1)]
}

/// Build a 2,000-instrument table.
fn table() -> SymbolTable {
    let rows: Vec<(String, VenueMic)> = (0..INSTRUMENTS)
        .map(|i| {
            (
                // Distinct, and deliberately not already uppercase.
                format!("tick {i:04} b"),
                VenueMic::parse("XCSE").expect("valid MIC"),
            )
        })
        .collect();
    let (table, duplicates) = SymbolTable::build(&rows);
    assert!(
        duplicates.is_empty(),
        "synthetic rows are unique: {duplicates:?}"
    );
    table
}

/// The queries a provider would actually send: mixed case, padded, and spanning
/// the whole table so the search visits different depths.
fn query(i: usize) -> String {
    match i % 3 {
        0 => format!("  TICK {:04} B ", i),
        1 => format!("tick {:04} b", i),
        _ => format!("TiCk {:04} b", i),
    }
}

fn bench_interning(c: &mut Criterion) {
    let table = table();
    assert_eq!(table.len(), INSTRUMENTS);

    // Warm up paths and caches, then reset the counter so the run is clean.
    for i in 0..LOOKUPS_PER_ITERATION * 10 {
        bb(table.resolve(&query(i)));
    }

    // Queries are built **before** the timed region. Building them inside it would
    // count one allocation per `format!` and report the harness's own work as the
    // resolver's — which is exactly what the first run of this bench did.
    let queries: Vec<String> = (0..INSTRUMENTS).map(query).collect();

    let mut samples = Vec::with_capacity(ITERATIONS);
    let mut allocations = Vec::with_capacity(ITERATIONS);
    for iteration in 0..ITERATIONS {
        ALLOCATIONS.store(0, Ordering::Relaxed);
        let start = std::time::Instant::now();
        for step in 0..LOOKUPS_PER_ITERATION {
            let index = (iteration * LOOKUPS_PER_ITERATION + step) % INSTRUMENTS;
            bb(table.resolve(&queries[index]));
        }
        let elapsed = start.elapsed().as_nanos() as f64 / LOOKUPS_PER_ITERATION as f64;
        samples.push(elapsed);
        allocations.push(ALLOCATIONS.load(Ordering::Relaxed));
    }

    samples.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
    let p50 = percentile(&samples, 50.0);
    let p99 = percentile(&samples, 99.0);
    let max = *samples.last().expect("samples exist");
    let worst_allocs = allocations.iter().copied().max().unwrap_or(0);

    let mut group = c.benchmark_group("instrument_interning");
    group.sample_size(50);
    group.bench_function("resolve_2000_instruments", |b| {
        b.iter(|| {
            let index = bb(queries.len() % INSTRUMENTS);
            bb(table.resolve(&queries[index]))
        });
    });
    group.finish();

    println!("\n=== SS-44 (T18): instrument interning ===");
    println!("instruments: {INSTRUMENTS}, lookups/iteration: {LOOKUPS_PER_ITERATION}");
    println!("iterations (run count): {ITERATIONS}");
    println!("lookup latency: p50 {p50:.3} ns, p99 {p99:.3} ns, max {max:.3} ns");
    println!(
        "p99 budget: 1000 ns (1 µs) → {}",
        if p99 < 1_000.0 { "pass" } else { "FAIL" }
    );
    println!(
        "allocations per lookup: max {worst_allocs} → {}",
        if worst_allocs == 0 {
            "pass (zero)"
        } else {
            "FAIL"
        }
    );
    println!(
        "note: ticks are interned at startup, so build-time allocation is not\n        counted here; only the lookup path is.\n"
    );

    assert_eq!(
        worst_allocs, 0,
        "the lookup path must not allocate: {worst_allocs} allocations in the worst iteration"
    );
    assert!(
        p99 < 1_000.0,
        "lookup p99 must be under 1 µs at 2,000 instruments: {p99:.3} ns"
    );
}

/// Correctness anchors, so a fast-but-wrong table cannot silently pass.
#[test]
fn the_bench_table_resolves_as_expected() {
    let table = table();
    for i in 0..INSTRUMENTS {
        let id = table.resolve(&query(i)).expect("present");
        assert_eq!(SymbolId::index(id), i, "ids stay in build order");
    }
    assert!(table.resolve("tick 9999 b").is_none(), "absent is absent");
}

criterion_group!(interning_benches, bench_interning);
criterion_main!(interning_benches);
