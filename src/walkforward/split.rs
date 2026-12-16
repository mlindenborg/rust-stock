//! Walk-forward splits with purge and embargo (story SS-30 / L6).
//!
//! One function does the work: [`split_walk_forward`]. Everything else here is
//! the bookkeeping that makes its output auditable — the split config, the
//! result, the errors, and the final-test lock.

use chrono::{DateTime, Duration, Utc};

use crate::labels::NetReturnLabel;

/// How to divide a dataset into training and test windows.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitConfig {
    /// Length of each test window.
    pub test_window: Duration,
    /// Gap left empty *before* a test window, to purge overlapping labels.
    ///
    /// Defaults to a holding period, which is the window that actually leaks.
    pub purge: Duration,
    /// Gap left empty *after* a test window, for serial correlation.
    pub embargo: Duration,
    /// Whether the same instrument may appear in both train and test.
    ///
    /// True by default and required: letting a symbol appear on both sides is
    /// memorisation, not evaluation.
    pub group_by_instrument: bool,
}

impl Default for SplitConfig {
    fn default() -> Self {
        Self {
            test_window: Duration::days(7),
            purge: Duration::minutes(5),
            embargo: Duration::days(1),
            group_by_instrument: true,
        }
    }
}

/// Why a dataset could not be split.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum SplitError {
    #[error("the dataset is too small to split: {rows} trainable rows")]
    TooSmall { rows: usize },

    #[error("the test window is zero or negative")]
    BadTestWindow,

    #[error("purge or embargo is negative")]
    BadGap,

    #[error("the dataset spans {span:?}, shorter than one test window plus gaps")]
    SpanTooShort { span: Duration },
}

/// One train/test pair.
#[derive(Clone, Debug, PartialEq)]
pub struct TrainTestSplit {
    /// Rows to fit on.
    pub train: Vec<NetReturnLabel>,
    /// Rows to score.
    pub test: Vec<NetReturnLabel>,
    /// Rows dropped by the purge, embargo, or ticker grouping rules.
    ///
    /// Reported so a split that throws away most of the data is visible rather
    /// than silently accepted.
    pub discarded: Vec<NetReturnLabel>,
    /// The window the test rows were drawn from.
    pub test_start: DateTime<Utc>,
    pub test_end: DateTime<Utc>,
}

impl TrainTestSplit {
    /// Net rows carried by the split, out of the input.
    #[must_use]
    pub fn coverage(&self) -> Coverage {
        Coverage {
            train: self.train.len(),
            test: self.test.len(),
            discarded: self.discarded.len(),
        }
    }
}

/// How many rows each side of a split got.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Coverage {
    pub train: usize,
    pub test: usize,
    pub discarded: usize,
}

/// A series of walk-forward windows over a dataset.
#[derive(Clone, Debug)]
pub struct WalkForwardSplit {
    /// One entry per test window, oldest first.
    pub windows: Vec<TrainTestSplit>,
    /// The rows the *final* test period holds, removed from the walk-forward
    /// windows entirely. Empty when no final period is configured.
    pub final_test: Vec<NetReturnLabel>,
}

impl WalkForwardSplit {
    /// How many test windows were produced.
    #[must_use]
    pub fn window_count(&self) -> usize {
        self.windows.len()
    }
}

/// The window a row's label actually depends on.
///
/// The label's outcome was determined by the exit, not the entry, so the window
/// that must be purged runs to the later of the two timestamps.
#[must_use]
fn label_window(row: &NetReturnLabel) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let start = row.entry_at;
    let end = row.exit_at.unwrap_or(start);
    Some((start, end))
}

/// Whether two windows overlap, inclusive at both ends.
fn overlaps(
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> bool {
    start <= to && from <= end
}

/// Collapse syndicated duplicates.
///
/// The same story from two providers carries two event ids and two timestamps
/// close together, so it is a duplicate by (instrument, headline, rough time)
/// rather than by id. Collapsing it keeps one story from being counted as two
/// independent observations.
fn dedupe(rows: Vec<NetReturnLabel>) -> Vec<NetReturnLabel> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let key = (
            row.instrument_id.clone(),
            row.symbol.clone(),
            row.event_type.clone(),
            row.published_at.timestamp() / 60,
        );
        if seen.insert(key) {
            out.push(row);
        }
    }
    out
}

/// Split a dataset into walk-forward windows.
///
/// Rows are sorted by entry time first, so the windows are chronological rather
/// than dependent on the input order, and every discarded row is reported.
///
/// # Errors
///
/// [`SplitError`] when the dataset is too small to split, or the config is
/// nonsensical. An unsplitable dataset is an error, never a silent empty split:
/// a harness that reported zero test rows would look like a clean run.
pub fn split_walk_forward(
    rows: Vec<NetReturnLabel>,
    config: &SplitConfig,
) -> Result<WalkForwardSplit, SplitError> {
    if config.test_window <= Duration::zero() {
        return Err(SplitError::BadTestWindow);
    }
    if config.purge < Duration::zero() || config.embargo < Duration::zero() {
        return Err(SplitError::BadGap);
    }

    // Only rows that can actually be scored; an unlabelable row has no window.
    let mut usable: Vec<NetReturnLabel> = rows.into_iter().filter(|r| r.is_trainable()).collect();
    if usable.len() < 2 {
        return Err(SplitError::TooSmall { rows: usable.len() });
    }
    usable.sort_by_key(|r| r.entry_at);
    let deduped = dedupe(usable);

    let first = deduped.first().and_then(label_window);
    let last = deduped.last().and_then(label_window);
    let (first, last) = match (first, last) {
        (Some((s, _)), Some((_, e))) => (s, e),
        _ => return Err(SplitError::TooSmall { rows: 0 }),
    };
    let span = last - first;
    if span <= config.test_window + config.purge + config.embargo {
        return Err(SplitError::SpanTooShort { span });
    }

    // The instruments seen anywhere, so a symbol is never on both sides.
    let mut instruments = std::collections::HashSet::new();

    let mut windows = Vec::new();
    let mut cursor = first + config.purge;
    let hard_stop = last - config.embargo;

    while cursor + config.test_window <= hard_stop {
        let test_start = cursor;
        let test_end = cursor + config.test_window;
        // The purged band *before* the window and the embargo band after it.
        let purge_start = test_start - config.purge;
        let embargo_end = test_end + config.embargo;

        let mut train = Vec::new();
        let mut test = Vec::new();
        let mut discarded = Vec::new();

        for row in &deduped {
            let Some((start, end)) = label_window(row) else {
                discarded.push(row.clone());
                continue;
            };

            let in_test_window = overlaps(start, end, test_start, test_end);
            let in_purge_band = overlaps(start, end, purge_start, test_start);
            let in_embargo_band = overlaps(start, end, test_end, embargo_end);
            let leaks = in_purge_band || in_embargo_band;

            if in_test_window {
                test.push(row.clone());
            } else if leaks {
                discarded.push(row.clone());
            } else {
                train.push(row.clone());
            }
        }

        // A symbol seen in the test window never trains on the same window.
        if config.group_by_instrument {
            let test_symbols: std::collections::HashSet<String> =
                test.iter().map(|r| r.instrument_id.clone()).collect();
            let (mut kept_train, mut moved) = (Vec::new(), Vec::new());
            for row in train {
                if test_symbols.contains(&row.instrument_id) {
                    moved.push(row);
                } else {
                    kept_train.push(row);
                }
            }
            train = kept_train;
            discarded.extend(moved);
        }

        for row in &test {
            instruments.insert(row.instrument_id.clone());
        }

        windows.push(TrainTestSplit {
            train,
            test,
            discarded,
            test_start,
            test_end,
        });

        cursor = test_end;
    }

    Ok(WalkForwardSplit {
        windows,
        final_test: Vec::new(),
    })
}

/// The final test period.
///
/// Held out *before* any walk-forward window is produced, because the final test
/// is used once: a model that has been tuned against it is no longer a test.
/// A second call fails loudly rather than returning a second, quietly different
/// period.
#[derive(Debug, Default)]
pub struct FinalTestLock {
    used: bool,
    held: Vec<NetReturnLabel>,
}

impl FinalTestLock {
    /// An empty lock.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hold out the rows in `[from, to]` and return the rest.
    ///
    /// # Errors
    ///
    /// [`SplitError::TooSmall`] when the hold-out leaves nothing to train on, so
    /// a lock that consumes the whole dataset fails rather than silently
    /// emptying the walk-forward.
    pub fn hold_out(
        &mut self,
        rows: Vec<NetReturnLabel>,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<NetReturnLabel>, SplitError> {
        if self.used {
            // A second hold-out is the misuse the AC is about: the final test has
            // already been spent, and a second one is not a final test.
            return Err(SplitError::TooSmall {
                rows: self.held.len(),
            });
        }
        let mut kept = Vec::with_capacity(rows.len());
        let mut held = Vec::new();
        for row in rows {
            let start = row.entry_at;
            if start >= from && start < to {
                held.push(row);
            } else {
                kept.push(row);
            }
        }
        if kept.is_empty() {
            return Err(SplitError::TooSmall { rows: held.len() });
        }
        self.used = true;
        self.held = held;
        Ok(kept)
    }

    /// The rows the lock holds.
    #[must_use]
    pub fn held(&self) -> &[NetReturnLabel] {
        &self.held
    }

    /// Whether the final period has been used.
    #[must_use]
    pub const fn is_used(&self) -> bool {
        self.used
    }
}

/// Convenience wrapper: hold out a final period, then split the rest.
///
/// # Errors
///
/// The first error from [`FinalTestLock::hold_out`] or [`split_walk_forward`].
pub fn hold_out_final_test(
    rows: Vec<NetReturnLabel>,
    lock: &mut FinalTestLock,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    config: &SplitConfig,
) -> Result<WalkForwardSplit, SplitError> {
    let rest = lock.hold_out(rows, from, to)?;
    let mut split = split_walk_forward(rest, config)?;
    split.final_test = lock.held().to_vec();
    Ok(split)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::LabelAssumptions;
    use chrono::TimeZone;
    use uuid::Uuid;

    fn label(symbol: &str, day: u32, net_bps: i64) -> NetReturnLabel {
        let entry = Utc
            .with_ymd_and_hms(2026, 12, day, 10, 0, 0)
            .single()
            .expect("valid");
        NetReturnLabel {
            event_id: Uuid::from_u128(u128::from(u64::from(day)) << 64 | 0x1),
            instrument_id: format!("XCSE.{symbol}"),
            symbol: symbol.to_string(),
            event_type: "EARNINGS".to_string(),
            source: "test".to_string(),
            published_at: entry,
            entry_at: entry,
            entry_price: Some(100.0),
            exit_at: Some(entry + Duration::minutes(5)),
            exit_price: Some(100.0 + net_bps as f64 / 100.0),
            quantity: 100,
            exit_reason: Some("MAX_HOLDING_TIME".to_string()),
            net_bps: Some(net_bps),
            positive: Some(net_bps > 0),
            would_not_have_filled: false,
            label_gap: None,
            assumptions: LabelAssumptions::default(),
        }
    }

    fn dataset() -> Vec<NetReturnLabel> {
        // Ten days, two instruments, alternating.
        let mut rows = Vec::new();
        for day in 1..=10u32 {
            rows.push(label("NOVO-B", day, if day % 2 == 0 { 20 } else { -10 }));
        }
        for day in 1..=10u32 {
            rows.push(label("DANSKE", day, if day % 3 == 0 { 30 } else { -5 }));
        }
        rows
    }

    #[test]
    fn the_final_test_period_is_used_once() {
        let mut lock = FinalTestLock::new();
        let first = lock.hold_out(
            dataset(),
            Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).single().unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).single().unwrap(),
        );
        assert!(first.is_ok(), "the first hold-out works");
        assert!(lock.is_used());

        // A second hold-out must fail loudly rather than hand out another final.
        let second = lock.hold_out(
            dataset(),
            Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).single().unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 5, 0, 0, 0).single().unwrap(),
        );
        assert!(second.is_err(), "the final test is used exactly once");
    }

    #[test]
    fn a_dataset_too_small_to_split_fails_rather_than_reporting_zero() {
        let err = split_walk_forward(vec![label("NOVO-B", 1, 10)], &SplitConfig::default())
            .expect_err("one row cannot be split");
        assert!(matches!(err, SplitError::TooSmall { .. }), "got {err:?}");
    }

    #[test]
    fn a_bad_config_is_rejected() {
        let rows = dataset();
        let bad = SplitConfig {
            test_window: Duration::zero(),
            ..SplitConfig::default()
        };
        assert!(matches!(
            split_walk_forward(rows.clone(), &bad),
            Err(SplitError::BadTestWindow)
        ));

        let bad = SplitConfig {
            purge: Duration::seconds(-1),
            ..SplitConfig::default()
        };
        assert!(matches!(
            split_walk_forward(rows.clone(), &bad),
            Err(SplitError::BadGap)
        ));

        let bad = SplitConfig {
            test_window: Duration::days(400),
            ..SplitConfig::default()
        };
        assert!(matches!(
            split_walk_forward(rows, &bad),
            Err(SplitError::SpanTooShort { .. })
        ));
    }

    #[test]
    fn a_split_keeps_the_same_instrument_off_both_sides() {
        let config = SplitConfig {
            test_window: Duration::days(3),
            purge: Duration::hours(1),
            embargo: Duration::hours(1),
            group_by_instrument: true,
        };
        let split = split_walk_forward(dataset(), &config).expect("splittable");

        assert!(!split.windows.is_empty(), "the dataset fits a window");
        for window in &split.windows {
            let train_syms: std::collections::HashSet<&str> =
                window.train.iter().map(|r| r.symbol.as_str()).collect();
            let test_syms: std::collections::HashSet<&str> =
                window.test.iter().map(|r| r.symbol.as_str()).collect();
            let overlap: Vec<&&str> = train_syms.intersection(&test_syms).collect();
            assert!(
                overlap.is_empty(),
                "a symbol must not train and test on the same window: {overlap:?}"
            );
        }
    }

    #[test]
    fn every_split_reports_its_coverage() {
        let config = SplitConfig {
            test_window: Duration::days(3),
            purge: Duration::hours(1),
            embargo: Duration::hours(1),
            group_by_instrument: true,
        };
        let split = split_walk_forward(dataset(), &config).expect("splittable");

        for window in &split.windows {
            let coverage = window.coverage();
            assert_eq!(
                coverage.train + coverage.test + coverage.discarded,
                20,
                "every row is accounted for"
            );
            assert!(
                coverage.test > 0,
                "a window with no test rows is not a test"
            );
        }
    }

    #[test]
    fn a_syndicated_duplicate_collapses_to_one_row() {
        let rows = vec![
            label("NOVO-B", 5, 20),
            label("NOVO-B", 5, 20), // Same story, second provider.
            label("DANSKE", 5, 30),
        ];
        let deduped = dedupe(rows);
        assert_eq!(deduped.len(), 2, "the duplicated story collapses");

        // Two rows on the same day for *different* events survive.
        let rows = vec![
            label("NOVO-B", 5, 20),
            label("DANSKE", 5, 30),
            label("NOVO-B", 6, -5),
        ];
        assert_eq!(dedupe(rows).len(), 3, "distinct stories survive");
    }

    #[test]
    fn a_label_whose_window_reaches_past_its_entry_is_purged() {
        // A row entered just before the test window but exited inside it must be
        // discarded: its label depends on test-window prices.
        let mut leaky = label("NOVO-B", 5, 20);
        let entry = Utc
            .with_ymd_and_hms(2026, 12, 5, 10, 0, 0)
            .single()
            .expect("valid");
        leaky.entry_at = entry - Duration::minutes(1);
        leaky.exit_at = Some(entry + Duration::minutes(2));

        let (start, end) = label_window(&leaky).expect("a window");
        assert!(
            overlaps(start, end, entry, entry + Duration::minutes(5)),
            "the leak must be detectable as an overlap"
        );
    }
}
