//! The inference benchmark matrix (SS-31, ticket L7).
//!
//! The addendum says "benchmark it, do not assume": model size, quantization,
//! serving stack and hardware decide whether the scorer's latency budget is
//! reachable at all. This module is the **shape** of that measurement — what a
//! cell is, how a cell is timed, and how the results render as the table
//! acceptance criterion 1 asks for.
//!
//! ## What this module does and does not measure
//!
//! It does **not** contain a model, a tokenizer or a forward pass, and it does
//! not fabricate inference numbers. Those need the D8 base-model decision and
//! downloaded weights, neither of which exists yet. What it does provide is the
//! measurement rig itself: give it a closure that performs one forward pass and
//! it returns p50/p99 for that cell, so the table is one backend away from
//! being real rather than assembled by hand.
//!
//! The one measurement available today is the **harness floor** — timing an
//! empty pass, which bounds how much of a future reading is the rig rather than
//! the model. That is a genuine number worth knowing before trusting any of the
//! others.

use std::cmp::Ordering;
use std::fmt;

use crate::clock::Mono;

/// The scorer's p99 latency budget, addendum §2.6.
pub const SCORER_P99_BUDGET_US: f64 = 150_000.0;

/// Numeric precision a model can be run at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Quantization {
    /// Full precision, the reference the quantized rows are compared against.
    None,
    /// 8-bit integer weights.
    Int8,
    /// 4-bit integer weights.
    Int4,
}

impl Quantization {
    /// The stable label used in the report.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Int8 => "int8",
            Self::Int4 => "int4",
        }
    }
}

impl fmt::Display for Quantization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where the forward pass runs.
///
/// The addendum's open question is in-process integration versus a sidecar over
/// a Unix socket; the difference is IPC overhead, which this enum keeps visible
/// rather than folding into a single "backend" label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServingStack {
    /// The model runs in this process.
    InProcess,
    /// A sidecar process, reached over a socket.
    Sidecar,
}

impl ServingStack {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in-process",
            Self::Sidecar => "sidecar",
        }
    }
}

impl fmt::Display for ServingStack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether the briefing prefix was already cached.
///
/// Hot tier reuses a cached prefix (top-N by liquidity); cold tier assembles the
/// full prompt. They are reported separately because they are different costs,
/// and averaging them would hide the one the strategy actually pays.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
    /// Cached prefix reused across events.
    Hot,
    /// Full prompt assembled per event.
    Cold,
}

impl Tier {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Cold => "cold",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The load pattern a cell is measured under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BatchMode {
    /// One event at a time.
    Single,
    /// The 20-qualifying-events-in-one-second stress case (SS-22).
    Burst,
}

impl BatchMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "batch-1",
            Self::Burst => "burst",
        }
    }
}

impl fmt::Display for BatchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One cell of the matrix: a specific configuration to be timed.
///
/// A cell names everything that changes the number, so two runs of the same cell
/// are comparable and two runs that differ in any field are not. The scorer
/// budget is judged per cell, never averaged across cells.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchCell {
    /// Model identifier, e.g. `Qwen2.5-1.5B-Instruct`.
    pub model: String,
    /// Parameter count in billions, for the report's size column.
    pub params_b: f64,
    pub quantization: Quantization,
    pub serving: ServingStack,
    /// Where it ran, e.g. `RTX 5070 Laptop 8GB` or `CPU (12 vCPU)`.
    pub hardware: String,
    pub tier: Tier,
    pub batch: BatchMode,
}

impl BenchCell {
    /// A cell with the descriptive fields filled and the numeric ones defaulted.
    ///
    /// Defaults to cold tier at batch 1: the conservative reading, so a cell is
    /// never accidentally labelled hot or burst when that was not measured.
    pub fn new(
        model: impl Into<String>,
        params_b: f64,
        quantization: Quantization,
        serving: ServingStack,
        hardware: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            params_b,
            quantization,
            serving,
            hardware: hardware.into(),
            tier: Tier::Cold,
            batch: BatchMode::Single,
        }
    }

    /// This cell measured on the hot tier.
    #[must_use]
    pub fn hot(mut self) -> Self {
        self.tier = Tier::Hot;
        self
    }

    /// This cell measured under the burst load pattern.
    #[must_use]
    pub fn burst(mut self) -> Self {
        self.batch = BatchMode::Burst;
        self
    }
}

impl fmt::Display for BenchCell {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:.1}B, {}, {}, {}, {})",
            self.model, self.params_b, self.quantization, self.serving, self.tier, self.batch
        )
    }
}

/// The measured outcome for one cell.
///
/// `n` is reported alongside the percentiles because a percentile over a handful
/// of samples is not a percentile.
#[derive(Clone, Debug, PartialEq)]
pub struct BenchResult {
    pub cell: BenchCell,
    pub n: usize,
    pub p50_us: f64,
    pub p99_us: f64,
}

impl BenchResult {
    /// Summarise `samples` (microseconds, any order) for `cell`.
    ///
    /// Returns `None` for an empty sample set rather than reporting 0 µs: a
    /// percentile of nothing is missing data, not a fast result.
    #[must_use]
    pub fn from_samples(cell: BenchCell, samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted: Vec<f64> = samples.to_vec();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));
        Some(Self {
            cell,
            n: sorted.len(),
            p50_us: nearest_rank(&sorted, 50.0),
            p99_us: nearest_rank(&sorted, 99.0),
        })
    }

    /// Whether this cell meets the scorer's latency budget.
    ///
    /// Judged on p99 only: a good median with a bad tail is exactly the failure
    /// this budget exists to catch.
    #[must_use]
    pub fn meets_budget_us(&self, budget_us: f64) -> bool {
        self.p99_us <= budget_us
    }
}

impl fmt::Display for BenchResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: p50 {:.1} us / p99 {:.1} us (n={})",
            self.cell, self.p50_us, self.p99_us, self.n
        )
    }
}

/// Nearest-rank percentile over **already sorted** samples.
///
/// Nearest-rank rather than interpolated: with the sample counts a benchmark
/// actually produces, an interpolated p99 claims precision it does not have.
fn nearest_rank(sorted: &[f64], percentile: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    // Nearest-rank: the smallest value whose rank in the sorted set is at least
    // `percentile`. Ranked over `n` (not `n - 1`), so p50 of 1..=100 is the 50th
    // value, 50 — ranking over `n - 1` would answer 51.
    let n = sorted.len() as f64;
    let rank = ((percentile / 100.0) * n).ceil().max(1.0) as usize;
    sorted[(rank - 1).min(sorted.len() - 1)]
}

/// Run one cell: time `iterations` passes of `forward` and summarise.
///
/// `forward` must perform exactly one forward pass for one event. Anything that
/// varies per call (prompt assembly included) belongs inside it, or the cell is
/// measuring the wrong thing.
///
/// The first pass is **discarded** as warm-up: the first inference loads weights
/// and touches pages the later passes reuse, so including it would report the
/// cold start as if it were the steady state. This is the one place a sample is
/// dropped, and it is dropped on purpose.
///
/// A failed pass is still timed — the cost of failing is a number a timeout
/// budget must accommodate — but a cell that cannot run at all is reported as an
/// error, never as a suspiciously fast result.
///
/// # Errors
///
/// The error the closure returned, if any.
pub fn run_cell<F>(
    cell: BenchCell,
    iterations: usize,
    mut forward: F,
) -> Result<BenchResult, String>
where
    F: FnMut() -> Result<(), String>,
{
    if iterations < 2 {
        return Err(format!(
            "cell {cell} needs at least two iterations to warm up"
        ));
    }

    let mut samples = Vec::with_capacity(iterations);
    let mut last_error = None;
    for _ in 0..iterations {
        let start = Mono::now();
        let outcome = forward();
        // `now` elapsed since `start`, not the other way round: `a.micros_since(b)`
        // is `a - b`, so `start.micros_since(now)` saturates to zero and every
        // sample reads as 0 us. Nanoseconds, because the harness floor is a
        // fraction of a microsecond and 0 us there is indistinguishable from a
        // broken clock.
        samples.push(Mono::now().nanos_since(start) as f64 / 1_000.0);
        last_error = outcome.err();
    }

    // Warm-up: discard the first sample rather than reporting the cold start.
    samples.remove(0);

    if let Some(err) = last_error {
        return Err(err);
    }

    // `iterations >= 2` above leaves at least one sample, so `from_samples`
    // always answers. The label is captured first because the error path needs
    // the cell after `from_samples` has taken ownership of it.
    let label = cell.to_string();
    BenchResult::from_samples(cell, &samples)
        .ok_or_else(|| format!("cell {label} produced no samples"))
}

/// The rendered table for a set of results, one row per cell.
///
/// Sorted worst-first by p99, so the cells that fail the budget are at the top
/// rather than wherever the author happened to add them.
#[must_use]
pub fn render_table(results: &[BenchResult], budget_us: f64) -> String {
    let mut ordered: Vec<&BenchResult> = results.iter().collect();
    ordered.sort_by(|a, b| b.p99_us.partial_cmp(&a.p99_us).unwrap_or(Ordering::Equal));

    let mut out = String::new();
    out.push_str(
        "| model | params | quant | serving | tier | batch | n | p50 us | p99 us | budget |\n",
    );
    out.push_str("|---|---|---|---|---|---|---|---|---|---|\n");
    for r in ordered {
        out.push_str(&format!(
            "| {} | {:.1}B | {} | {} | {} | {} | {} | {:.1} | {:.1} | {} |\n",
            r.cell.model,
            r.cell.params_b,
            r.cell.quantization,
            r.cell.serving,
            r.cell.tier,
            r.cell.batch,
            r.n,
            r.p50_us,
            r.p99_us,
            if r.meets_budget_us(budget_us) {
                "pass"
            } else {
                "FAIL"
            },
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell() -> BenchCell {
        BenchCell::new(
            "stub",
            1.5,
            Quantization::Int8,
            ServingStack::InProcess,
            "test-host",
        )
    }

    #[test]
    fn a_cell_names_every_field_that_changes_the_number() {
        let base = cell();
        let hot = base.clone().hot();
        let burst = base.clone().burst();

        assert_ne!(base, hot, "tier changes the cost, so it changes the cell");
        assert_ne!(
            base, burst,
            "batch mode changes the cost, so it changes the cell"
        );
        assert_eq!(base, cell(), "the same configuration is one cell");
    }

    #[test]
    fn a_new_cell_defaults_to_the_conservative_reading() {
        let c = cell();
        assert_eq!(c.tier, Tier::Cold);
        assert_eq!(c.batch, BatchMode::Single);
    }

    #[test]
    fn percentiles_are_reported_for_a_sample_set() {
        // 100 samples, 1..=100 µs.
        let samples: Vec<f64> = (1..=100).map(f64::from).collect();
        let result = BenchResult::from_samples(cell(), &samples).expect("samples exist");

        assert_eq!(result.n, 100);
        assert_eq!(result.p50_us, 50.0);
        assert_eq!(result.p99_us, 99.0);
    }

    #[test]
    fn no_samples_is_missing_data_not_a_fast_result() {
        assert!(
            BenchResult::from_samples(cell(), &[]).is_none(),
            "a percentile of nothing must not read as 0 us"
        );
    }

    /// A p99 over the budget fails even when the median is comfortable: a good
    /// median with a bad tail is what the budget exists to catch.
    ///
    /// 10% of the passes are slow, not 1%: nearest-rank p99 over 100 samples is
    /// the 99th value, so a single outlier among 100 sits *above* p99 and is
    /// invisible to it. That is correct behaviour — a p99 that ignored one bad
    /// pass in a hundred would be lying the other way — and it is why this test
    /// uses a distribution with a real tail.
    #[test]
    fn the_budget_is_judged_on_the_tail_not_the_median() {
        let mut samples: Vec<f64> = (1..=90).map(f64::from).collect();
        samples.extend(std::iter::repeat_n(200_000.0, 10)); // 10% slow, 200 ms

        let result = BenchResult::from_samples(cell(), &samples).expect("samples exist");
        assert_eq!(result.p50_us, 50.0, "the median is fine");
        assert_eq!(result.p99_us, 200_000.0, "the tail is not");
        assert!(!result.meets_budget_us(SCORER_P99_BUDGET_US));
    }

    /// A cell that takes real time reports real time.
    ///
    /// Regression test for the inverted subtraction: `start.micros_since(now)`
    /// is `start - now`, which saturates to zero, so every sample read 0 us and
    /// every "fast" claim was an artifact. Asserting only "p99 < budget" could
    /// not catch it, because 0 passes that test — which is how it shipped.
    #[test]
    fn a_cell_that_takes_time_reports_that_time() {
        // Burn roughly 2 ms per pass so the measurement cannot be confused with
        // clock resolution.
        let busy = |spin_us: u64| {
            let start = std::time::Instant::now();
            while start.elapsed().as_micros() < u128::from(spin_us) {}
        };

        let result = run_cell(cell(), 8, || {
            busy(2_000);
            Ok(())
        })
        .expect("a busy pass always succeeds");

        assert_eq!(result.n, 7, "one warm-up pass is discarded");
        // Both bounds, not just "not zero". A lower bound alone lets a unit error
        // through: scaling every sample by 1000 still reads as "large", and the
        // budget check would then be wrong by three orders of magnitude.
        assert!(
            result.p50_us > 500.0 && result.p50_us < 50_000.0,
            "a ~2 ms pass must read as roughly 2 ms, not 0 us and not 100x: p50 {:.1} us",
            result.p50_us
        );
        assert!(
            result.p99_us >= result.p50_us - 1.0,
            "p99 must not fall below p50"
        );
    }

    #[test]
    fn the_warm_up_pass_is_discarded_not_reported() {
        // Without the discard, the first pass would show up as an outlier in a
        // fast cell and inflate p99 above the budget.
        let result = run_cell(cell(), 20, || Ok(())).expect("an empty pass always succeeds");

        assert_eq!(result.n, 19, "one of the 20 passes is discarded as warm-up");
    }

    #[test]
    fn a_failing_backend_is_reported_as_a_failure() {
        let err = run_cell(cell(), 5, || Err("model failed to load".into()))
            .expect_err("a failing backend must not read as a fast result");
        assert!(err.contains("model failed to load"));
    }

    #[test]
    fn zero_iterations_is_refused() {
        assert!(run_cell(cell(), 0, || Ok(())).is_err());
        assert!(
            run_cell(cell(), 1, || Ok(())).is_err(),
            "one pass leaves nothing after warm-up"
        );
    }

    /// The table is sorted worst-first so the failing cells are at the top.
    #[test]
    fn the_table_is_sorted_worst_first() {
        let fast = BenchResult::from_samples(cell(), &[10.0; 10]).expect("samples");
        let slow = BenchResult::from_samples(cell().burst(), &[200_000.0; 10]).expect("samples");

        let table = render_table(&[fast, slow], SCORER_P99_BUDGET_US);

        let burst_row = table.find("burst").expect("the burst row renders");
        let single_row = table.find("batch-1").expect("the batch-1 row renders");
        assert!(
            burst_row < single_row,
            "the failing cell must lead, so it is the one that is read"
        );
        assert!(table.contains("FAIL"));
    }

    /// The harness floor must not distort the measurement of real work.
    ///
    /// This is the one real measurement available before D8 lands, and the claim
    /// that matters is not "the rig is fast" but "the rig is fast **relative to
    /// what it measures**". So the assertion compares the empty-pass floor
    /// against real work, rather than asserting an absolute number that means
    /// little on its own.
    ///
    /// An empty pass may read exactly 0 us: two `QPC` reads around a call the
    /// compiler can see does nothing can land on the same tick. That is the
    /// rig being cheaper than this platform's clock can resolve, which is the
    /// desired answer, not a broken clock.
    #[test]
    fn the_harness_floor_does_not_distort_real_work() {
        let floor = run_cell(
            BenchCell::new(
                "harness-floor",
                0.0,
                Quantization::None,
                ServingStack::InProcess,
                "test-host",
            ),
            200,
            || Ok(()),
        )
        .expect("timing always succeeds");

        // Real work: enough to be comfortably above the clock's resolution.
        let work = run_cell(
            BenchCell::new(
                "real-work",
                0.0,
                Quantization::None,
                ServingStack::InProcess,
                "test-host",
            ),
            200,
            || {
                let mut acc = 0u64;
                for i in 0..1_000 {
                    acc = acc.wrapping_add(i);
                }
                std::hint::black_box(acc);
                Ok(())
            },
        )
        .expect("real work always succeeds");

        assert_eq!(floor.n, 199);
        assert!(
            floor.p99_us < work.p50_us,
            "the rig must be negligible against the work it measures: floor p99 {:.3} us vs work p50 {:.3} us",
            floor.p99_us,
            work.p50_us
        );
    }
}
