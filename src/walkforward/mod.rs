//! Walk-forward evaluation (addendum 2 §2.8, story SS-30 / L6).
//!
//! If the local model cannot beat a cheap baseline, it is not worth its latency.
//! That claim is only honest if the comparison is statistically honest, which
//! means walk-forward splits with purge and embargo, confidence intervals, and a
//! final test period that is used exactly once.
//!
//! ## Why purge and embargo are not optional
//!
//! Labels in this dataset are drawn from *overlapping windows*: two events on
//! the same instrument on the same day can have overlapping five-minute holding
//! periods, and a model can see the outcome of one event through the label of
//! another. A random split therefore leaks. The guards are:
//!
//! - **Purge** — drop the training rows whose holding window overlaps the test
//!   window, not merely the rows inside it.
//! - **Embargo** — drop the training rows immediately *after* the test window,
//!   because serial correlation in the same instrument means the rows that
//!   follow a test window are not independent of it.
//! - **Ticker grouping** — the same instrument never appears on both sides, so a
//!   model cannot memorise a symbol.
//! - **Duplicate removal** — syndicated announcements, the same story carried by
//!   two providers, are collapsed so a duplicated story cannot appear twice.

pub mod report;
pub mod split;

pub use report::{ComparisonReport, mean_with_ci95, report as report_walk_forward};
pub use split::{
    Coverage, FinalTestLock, SplitConfig, SplitError, TrainTestSplit, WalkForwardSplit,
    hold_out_final_test, split_walk_forward,
};
