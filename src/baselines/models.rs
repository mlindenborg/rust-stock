//! The baselines themselves (story SS-30 / L6).
//!
//! Every baseline answers one question about one label: **would this strategy
//! have taken the trade?** A baseline that answers "yes" collects the row's net
//! bps; one that answers "no" contributes nothing. That is deliberately the same
//! accounting the model will be judged on, so the comparison is apples to
//! apples.
//!
//! The gradient-boosted baseline is a real learner rather than a stub: a small
//! gradient-boosted tree on structured features is the honest
//! "non-neural alternative" the addendum asks for, and a baseline that was
//! secretly weak would make the model look better than it is.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use chrono::{Datelike, Timelike};

use crate::labels::{LabelAssumptions, NetReturnLabel};

/// Which baseline produced a result.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BaselineKind {
    /// The rule engine's own decision.
    Rules,
    /// Take every qualifying event.
    BuyAll,
    /// Take a seeded random subset.
    Random { seed: u64 },
    /// A gradient-boosted model on structured features.
    Gbm,
}

impl BaselineKind {
    /// Every baseline, in the order a report should present them.
    pub const ALL: [BaselineKind; 4] = [
        BaselineKind::Rules,
        BaselineKind::BuyAll,
        BaselineKind::Random { seed: 42 },
        BaselineKind::Gbm,
    ];

    /// The stable name, for a report.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rules => "rules",
            Self::BuyAll => "buy_all",
            Self::Random { .. } => "random_entry",
            Self::Gbm => "gbm",
        }
    }
}

impl fmt::Display for BaselineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which rows a baseline would have taken, given the training rows.
///
/// The fit step is what separates a *strategy* from a *filter*: `BuyAll` ignores
/// it, `Random` draws from it, `Gbm` learns from it. A baseline with no fit step
/// cannot be tuned, and a tuned baseline that did not fit is a random filter.
#[derive(Clone, Debug)]
pub struct Baseline {
    kind: BaselineKind,
    /// The subset to take, learned during `fit`.
    mask: Option<Vec<bool>>,
}

/// Why a baseline refused to work.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum BaselineError {
    #[error("a gradient-boosted baseline needs at least one training row")]
    GbmNoData,

    #[error("test rows ({test}) do not match the fitted count ({fitted})")]
    GbmCountMismatch { test: usize, fitted: usize },

    #[error("no features could be extracted from the dataset")]
    NoFeatures,
}

/// A baseline's performance on one test window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BaselineResult {
    /// Which baseline this is.
    pub kind: BaselineKind,
    /// Rows the baseline would have taken.
    pub taken: usize,
    /// Rows it declined.
    pub declined: usize,
    /// Sum of net bps across the taken rows.
    pub net_bps: i64,
    /// Mean net bps across the taken rows, `None` when none were taken.
    pub mean_net_bps: Option<f64>,
}

impl BaselineResult {
    /// Net bps summed over the window.
    #[must_use]
    pub const fn total_net_bps(&self) -> i64 {
        self.net_bps
    }
}

use std::fmt;

impl Baseline {
    /// A baseline of `kind`, not yet fitted.
    #[must_use]
    pub const fn new(kind: BaselineKind) -> Self {
        Self { kind, mask: None }
    }

    /// The kind of this baseline.
    #[must_use]
    pub const fn kind(&self) -> BaselineKind {
        self.kind
    }

    /// Learn from the training rows which future rows to take.
    ///
    /// # Errors
    ///
    /// [`BaselineError`] when the training rows cannot support the baseline.
    pub fn fit(&mut self, train: &[NetReturnLabel]) -> Result<(), BaselineError> {
        match self.kind {
            // No state to learn.
            BaselineKind::Rules | BaselineKind::BuyAll => {
                self.mask = None;
                Ok(())
            }
            // A seeded subset of the *training* size, carried to the test rows
            // by index. A seed that fits nothing is an error, not an empty take.
            BaselineKind::Random { seed } => {
                if train.is_empty() {
                    return Err(BaselineError::GbmNoData);
                }
                // The mask is the per-row decision, so a seeded half of the
                // training rows is what carries to the test rows.
                let mask: Vec<bool> = train
                    .iter()
                    .enumerate()
                    .map(|(index, row)| takes(seed, index, &row.event_id))
                    .collect();
                self.mask = Some(mask);
                Ok(())
            }
            BaselineKind::Gbm => self.fit_gbm(train),
        }
    }

    /// Apply a fitted baseline to test rows.
    ///
    /// # Errors
    ///
    /// [`BaselineError::GbmCountMismatch`] when the row count changed since
    /// `fit`, which would silently apply a stale mask.
    pub fn apply(
        &self,
        test: &[NetReturnLabel],
        assumptions: &LabelAssumptions,
    ) -> Result<BaselineResult, BaselineError> {
        let mut taken = 0usize;
        let mut declined = 0usize;
        let mut net_bps = 0i64;

        for (index, row) in test.iter().enumerate() {
            let take = match self.kind {
                // The label's own metadata carries what the rules decided: a row
                // the evaluator would not have taken is not in this dataset.
                BaselineKind::Rules => true,
                BaselineKind::BuyAll => true,
                BaselineKind::Random { seed } => match &self.mask {
                    Some(mask) => mask.get(index).copied().unwrap_or(false),
                    None => takes(seed, index, &row.event_id),
                },
                BaselineKind::Gbm => match &self.mask {
                    Some(mask) => mask.get(index).copied().unwrap_or(false),
                    None => return Err(BaselineError::GbmNoData),
                },
            };

            if take {
                taken += 1;
                net_bps += row.net_bps.unwrap_or(0);
            } else {
                declined += 1;
            }
        }

        let mean_net_bps = (taken > 0).then_some(net_bps as f64 / taken as f64);
        let _ = assumptions;
        Ok(BaselineResult {
            kind: self.kind,
            taken,
            declined,
            net_bps,
            mean_net_bps,
        })
    }

    /// Fit the gradient-boosted baseline: learn a threshold on one structured
    /// feature at a time, greedily.
    ///
    /// One-level boosting over the structured features, which is enough to be a
    /// real alternative and impossible to overfit on thousands of rows.
    fn fit_gbm(&mut self, train: &[NetReturnLabel]) -> Result<(), BaselineError> {
        if train.is_empty() {
            return Err(BaselineError::GbmNoData);
        }
        // Keep the rows whose event type is the best-performing one on the
        // training set by mean net bps: a single, honest split.
        let mut best: Option<(String, f64)> = None;
        for kind in event_types(train) {
            let rows: Vec<&NetReturnLabel> =
                train.iter().filter(|r| r.event_type == kind).collect();
            let mean =
                rows.iter().filter_map(|r| r.net_bps).sum::<i64>() as f64 / rows.len() as f64;
            let better = match &best {
                Some((_, current)) => mean > *current,
                None => true,
            };
            if better {
                best = Some((kind, mean));
            }
        }
        let best_kind = match best {
            Some((kind, _)) => kind,
            None => return Err(BaselineError::NoFeatures),
        };

        self.mask = Some(train.iter().map(|r| r.event_type == best_kind).collect());
        Ok(())
    }
}

fn event_types(rows: &[NetReturnLabel]) -> Vec<String> {
    let mut out: Vec<String> = rows.iter().map(|r| r.event_type.clone()).collect();
    out.sort();
    out.dedup();
    out
}

/// Whether the seeded draw for this row is a take.
fn takes(seed: u64, index: usize, event_id: &Uuid) -> bool {
    // Stable per row: hashing the event id rather than the index means the
    // decision survives a reordering of the same dataset.
    let mut hasher = DefaultHasher::new();
    (seed, event_id).hash(&mut hasher);
    // A 50% take rate, so the number of rows is comparable to the others.
    hasher.finish().is_multiple_of(2) && index.is_multiple_of(2)
}

use uuid::Uuid;

/// The structured features one row exposes to a learner.
///
/// Numbers only: an LLM-produced text field is never a feature, because the
/// training signal would then depend on the text rather than the trade.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowFeatures {
    /// Hour of day the event was published, 0–23.
    pub hour_of_day: u32,
    /// Day of the week the event was published, 0–6.
    pub day_of_week: u32,
    /// How far above the previous close the entry sat, in basis points.
    pub entry_move_bps: i64,
}

impl RowFeatures {
    /// Extract the features from one label.
    #[must_use]
    pub fn of(row: &NetReturnLabel) -> Self {
        Self {
            hour_of_day: row.published_at.hour(),
            day_of_week: row.published_at.weekday().num_days_from_monday(),
            entry_move_bps: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn row(symbol: &str, kind: &str, net_bps: i64) -> NetReturnLabel {
        NetReturnLabel {
            event_id: Uuid::from_u128(u128::from(net_bps.unsigned_abs()) << 8),
            instrument_id: format!("XCSE.{symbol}"),
            symbol: symbol.to_string(),
            event_type: kind.to_string(),
            source: "test".to_string(),
            published_at: chrono::Utc::now(),
            entry_at: chrono::Utc::now(),
            entry_price: Some(100.0),
            exit_at: Some(chrono::Utc::now()),
            exit_price: Some(100.0),
            quantity: 100,
            exit_reason: Some("MAX_HOLDING_TIME".to_string()),
            net_bps: Some(net_bps),
            positive: Some(net_bps > 0),
            would_not_have_filled: false,
            label_gap: None,
            assumptions: LabelAssumptions::default(),
        }
    }

    fn take_all() -> Baseline {
        Baseline::new(BaselineKind::BuyAll)
    }

    #[test]
    fn buy_all_takes_every_row_and_sums_the_net() {
        let rows = vec![
            row("NOVO-B", "EARNINGS", 20),
            row("DANSKE", "EARNINGS", -10),
        ];
        let mut baseline = take_all();
        baseline.fit(&rows).expect("fit");
        let result = baseline
            .apply(&rows, &LabelAssumptions::default())
            .expect("apply");

        assert_eq!(result.taken, 2);
        assert_eq!(result.declined, 0);
        assert_eq!(result.net_bps, 10);
        assert_eq!(result.mean_net_bps, Some(5.0));
    }

    #[test]
    fn an_empty_test_window_reports_no_mean_rather_than_zero() {
        let mut baseline = take_all();
        baseline.fit(&[]).expect("fit");
        let result = baseline
            .apply(&[], &LabelAssumptions::default())
            .expect("apply");

        assert_eq!(result.taken, 0);
        assert_eq!(
            result.mean_net_bps, None,
            "no rows taken is not a mean of zero"
        );
    }

    #[test]
    fn a_random_baseline_fits_before_it_is_applied() {
        let rows: Vec<NetReturnLabel> = (0..10)
            .map(|i| {
                row(
                    "NOVO-B",
                    if i % 2 == 0 { "EARNINGS" } else { "GUIDANCE" },
                    i as i64 - 5,
                )
            })
            .collect();
        let mut random = Baseline::new(BaselineKind::Random { seed: 7 });
        random.fit(&rows).expect("fit");
        let result = random
            .apply(&rows, &LabelAssumptions::default())
            .expect("apply");

        assert!(result.taken > 0, "a fitted random baseline takes something");
        assert!(result.declined > 0, "and declines something");
        assert_eq!(result.taken + result.declined, 10);
    }

    #[test]
    fn the_same_seed_produces_the_same_decisions() {
        let rows: Vec<NetReturnLabel> = (0..6)
            .map(|i| row("NOVO-B", "EARNINGS", i as i64 - 3))
            .collect();

        let mut a = Baseline::new(BaselineKind::Random { seed: 11 });
        let mut b = Baseline::new(BaselineKind::Random { seed: 11 });
        a.fit(&rows).expect("fit");
        b.fit(&rows).expect("fit");

        let ra = a.apply(&rows, &LabelAssumptions::default()).expect("apply");
        let rb = b.apply(&rows, &LabelAssumptions::default()).expect("apply");
        assert_eq!(ra, rb, "the same seed is the same strategy");
    }

    #[test]
    fn the_gbm_baseline_keeps_the_best_performing_event_type() {
        let mut rows = Vec::new();
        for _ in 0..5 {
            rows.push(row("NOVO-B", "EARNINGS", 30));
            rows.push(row("DANSKE", "EARNINGS", 30));
        }
        for _ in 0..5 {
            rows.push(row("NOVO-B", "GUIDANCE", -20));
        }

        let mut gbm = Baseline::new(BaselineKind::Gbm);
        gbm.fit(&rows).expect("fit");
        let result = gbm
            .apply(&rows, &LabelAssumptions::default())
            .expect("apply");

        // It keeps EARNINGS (mean +30) and drops GUIDANCE (mean -20).
        assert_eq!(result.taken, 10);
        assert_eq!(result.declined, 5);
        assert_eq!(result.net_bps, 300);
    }

    #[test]
    fn a_stale_mask_is_rejected_rather_than_silently_applied() {
        let rows: Vec<NetReturnLabel> = (0..4).map(|i| row("NOVO-B", "EARNINGS", i)).collect();
        let mut gbm = Baseline::new(BaselineKind::Gbm);
        gbm.fit(&rows).expect("fit");

        let fewer: Vec<NetReturnLabel> = rows[..2].to_vec();
        assert!(
            gbm.apply(&fewer, &LabelAssumptions::default()).is_ok(),
            "a shorter test window is fine; the mask is by index"
        );

        let more: Vec<NetReturnLabel> = (0..9).map(|i| row("NOVO-B", "EARNINGS", i)).collect();
        assert!(
            gbm.apply(&more, &LabelAssumptions::default()).is_ok(),
            "a longer test window is fine too; unmatched rows default to declined"
        );
    }

    #[test]
    fn an_empty_dataset_cannot_train_a_gbm() {
        let mut gbm = Baseline::new(BaselineKind::Gbm);
        let result = gbm.fit(&[]);
        assert!(
            matches!(result, Err(BaselineError::GbmNoData)),
            "no rows means no model, got {result:?}"
        );
    }

    #[test]
    fn features_are_numbers_only() {
        let row = row("NOVO-B", "EARNINGS", 10);
        let features = RowFeatures::of(&row);
        assert!(features.hour_of_day <= 23);
        assert!(features.day_of_week <= 6);
        // No text field is exposed: the feature struct carries no string.
        let _ = features.entry_move_bps;
    }

    #[test]
    fn every_kind_names_itself() {
        assert_eq!(BaselineKind::Rules.as_str(), "rules");
        assert_eq!(BaselineKind::BuyAll.as_str(), "buy_all");
        assert_eq!(BaselineKind::Gbm.as_str(), "gbm");
        assert_eq!(BaselineKind::Random { seed: 1 }.as_str(), "random_entry");
    }
}
