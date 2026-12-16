//! The training head (addendum 2 section 2.8, story SS-32 / L8).
//!
//! A ridge-regression head over structured features.

use chrono::{Datelike, Timelike};
use serde::{Deserialize, Serialize};

use crate::labels::NetReturnLabel;
/// The structured features one label exposes to the head.
///
/// Numbers only, and only numbers the live engine also has at decision time.
/// A feature that exists in training but not at inference time is a leak; a
/// feature that exists at inference but not in training is a dead column.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Features {
    /// Hour of day the event was published, 0-23.
    pub hour_of_day: f64,
    /// Day of week the event was published, 0-6.
    pub day_of_week: f64,
    /// How far the exit sat from the entry, in percent.
    pub entry_move_pct: f64,
    /// Net percent return of the simulated round trip.
    pub gross_pct: f64,
    /// Whether the order filled at all.
    pub filled: f64,
}
impl Features {
    pub const LEN: usize = 5;

    #[must_use]
    pub fn to_vec(self) -> Vec<f64> {
        vec![
            self.hour_of_day,
            self.day_of_week,
            self.entry_move_pct,
            self.gross_pct,
            self.filled,
        ]
    }

    #[must_use]
    pub fn of(label: &NetReturnLabel) -> Self {
        let entry = label.entry_price.unwrap_or(0.0);
        let entry_move_pct = if entry > 0.0 {
            (label.exit_price.unwrap_or(entry) - entry) / entry * 100.0
        } else {
            0.0
        };
        Self {
            hour_of_day: f64::from(label.published_at.time().hour()),
            day_of_week: f64::from(label.published_at.weekday().num_days_from_monday()),
            entry_move_pct,
            gross_pct: label.net_bps.unwrap_or(0) as f64 / 100.0,
            filled: f64::from(u8::from(label.is_trainable())),
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub struct TrainingConfig {
    pub ridge_lambda: f64,
    pub split_seed: u64,
    pub trainer_version: String,
}

impl Default for TrainingConfig {
    fn default() -> Self {
        Self {
            ridge_lambda: 1.0,
            split_seed: 42,
            trainer_version: "ss-32".to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrainedHead {
    pub means: Vec<f64>,
    pub stdevs: Vec<f64>,
    pub weights: Vec<f64>,
    pub intercept: f64,
}

impl TrainedHead {
    #[must_use]
    pub fn predict(&self, features: &[f64]) -> Option<f64> {
        if features.len() != self.weights.len() {
            return None;
        }
        let mut acc = self.intercept;
        for (index, raw) in features.iter().enumerate() {
            let mean = self.means.get(index).copied().unwrap_or(0.0);
            let stdev = self.stdevs.get(index).copied().unwrap_or(1.0);
            acc += self.weights.get(index).copied().unwrap_or(0.0) * ((raw - mean) / stdev);
        }
        acc.is_finite().then_some(acc)
    }
    #[must_use]
    pub fn predict_label(&self, label: &NetReturnLabel) -> Option<f64> {
        self.predict(&Features::of(label).to_vec())
    }
}

/// The trainer.
#[derive(Debug)]
pub struct LinearHead {
    config: TrainingConfig,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum TrainingError {
    #[error("the dataset is too small to split: {rows} rows")]
    TooSmall { rows: usize },

    #[error("ridge lambda {value} must be finite and non-negative")]
    BadLambda { value: f64 },

    #[error("a feature column has zero variance and cannot be standardized")]
    NoVariance,
}
impl LinearHead {
    #[must_use]
    pub const fn new(config: TrainingConfig) -> Self {
        Self { config }
    }

    pub fn train(&self, labels: &[NetReturnLabel]) -> Result<TrainedHead, TrainingError> {
        if !self.config.ridge_lambda.is_finite() || self.config.ridge_lambda < 0.0 {
            return Err(TrainingError::BadLambda {
                value: self.config.ridge_lambda,
            });
        }
        let usable: Vec<&NetReturnLabel> = labels.iter().filter(|l| l.is_trainable()).collect();
        if usable.len() < 4 {
            return Err(TrainingError::TooSmall { rows: usable.len() });
        }
        let mut train_rows: Vec<&NetReturnLabel> = Vec::new();
        let mut holdout_rows: Vec<&NetReturnLabel> = Vec::new();
        for (index, label) in usable.iter().enumerate() {
            if seeded_choice(self.config.split_seed, index) {
                holdout_rows.push(label);
            } else {
                train_rows.push(label);
            }
        }
        if train_rows.is_empty() || holdout_rows.is_empty() {
            return Err(TrainingError::TooSmall { rows: usable.len() });
        }
        let train_features: Vec<Vec<f64>> = train_rows
            .iter()
            .map(|l| Features::of(l).to_vec())
            .collect();
        let targets: Vec<f64> = train_rows
            .iter()
            .map(|l| l.net_bps.unwrap_or(0) as f64)
            .collect();
        let (means, stdevs) = standardize_params(&train_features);
        if stdevs.iter().any(|s| !s.is_finite() || *s <= 0.0) {
            return Err(TrainingError::NoVariance);
        }
        let (weights, intercept) = ridge_fit(
            &train_features,
            &targets,
            &means,
            &stdevs,
            self.config.ridge_lambda,
        );
        Ok(TrainedHead {
            means,
            stdevs,
            weights,
            intercept,
        })
    }
}
fn seeded_choice(seed: u64, index: usize) -> bool {
    let mut state = seed ^ (index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    state ^= state >> 30;
    state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    state ^= state >> 27;
    state.wrapping_mul(0x94D0_49BB_1331_11EB) % 100 < 25
}

fn standardize_params(features: &[Vec<f64>]) -> (Vec<f64>, Vec<f64>) {
    let columns = Features::LEN;
    let n = features.len() as f64;
    let mut means = vec![0.0; columns];
    let mut stdevs = vec![0.0; columns];
    for column in 0..columns {
        let sum: f64 = features.iter().map(|f| f[column]).sum();
        let mean = sum / n;
        means[column] = mean;
        let variance: f64 = features
            .iter()
            .map(|f| (f[column] - mean).powi(2))
            .sum::<f64>()
            / n;
        stdevs[column] = variance.max(f64::MIN_POSITIVE).sqrt();
    }
    (means, stdevs)
}
fn ridge_fit(
    features: &[Vec<f64>],
    targets: &[f64],
    means: &[f64],
    stdevs: &[f64],
    lambda: f64,
) -> (Vec<f64>, f64) {
    let columns = Features::LEN;
    let standardized: Vec<Vec<f64>> = features
        .iter()
        .map(|f| {
            (0..columns)
                .map(|c| (f[c] - means[c]) / stdevs[c])
                .collect()
        })
        .collect();
    let width = columns + 1;
    let mut a = vec![vec![0.0; width]; width];
    let mut b = vec![0.0; width];
    for column in 0..width {
        for row in 0..width {
            let lhs: f64 = if row == columns && column == columns {
                1.0
            } else if row == columns || column == columns {
                0.0
            } else {
                standardized.iter().map(|f| f[column] * f[row]).sum()
            };
            a[column][row] = lhs;
        }
        let rhs: f64 = if column == columns {
            targets.iter().sum()
        } else {
            standardized
                .iter()
                .enumerate()
                .map(|(i, f)| f[column] * targets[i])
                .sum()
        };
        b[column] = rhs;
    }
    for (column, diagonal) in a.iter_mut().enumerate().take(columns) {
        diagonal[column] += lambda;
    }
    let solution = solve_linear(&a, &b);
    let intercept = solution.last().copied().unwrap_or(0.0);
    let weights = solution[..columns].to_vec();
    (weights, intercept)
}
fn solve_linear(a: &[Vec<f64>], b: &[f64]) -> Vec<f64> {
    let n = b.len();
    let mut m = a.to_vec();
    let mut v = b.to_vec();
    for column in 0..n {
        let mut pivot = column;
        for row in (column + 1)..n {
            if m[row][column].abs() > m[pivot][column].abs() {
                pivot = row;
            }
        }
        if m[pivot][column].abs() < 1e-12 {
            return vec![0.0; n];
        }
        m.swap(column, pivot);
        v.swap(column, pivot);
        for row in (column + 1)..n {
            let factor = m[row][column] / m[column][column];
            if factor == 0.0 {
                continue;
            }
            for col in column..n {
                m[row][col] -= factor * m[column][col];
            }
            v[row] -= factor * v[column];
        }
    }
    let mut x = vec![0.0; n];
    for row in (0..n).rev() {
        let mut acc = v[row];
        for col in (row + 1)..n {
            acc -= m[row][col] * x[col];
        }
        x[row] = acc / m[row][row];
    }
    x
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::labels::LabelAssumptions;
    use chrono::TimeZone;
    use uuid::Uuid;

    fn label(index: usize, net_bps: i64) -> NetReturnLabel {
        let hour = u32::try_from(index % 24).unwrap();
        let ts = chrono::Utc
            .with_ymd_and_hms(2026, 12, 15, hour, 0, 0)
            .unwrap();
        NetReturnLabel {
            event_id: Uuid::from_u128(u128::from(index as u64) << 8 | 0x1),
            instrument_id: String::from("XCSE.NOVO-B"),
            symbol: String::from("NOVO-B"),
            event_type: String::from("EARNINGS"),
            source: String::from("test"),
            published_at: ts,
            entry_at: ts,
            entry_price: Some(100.0),
            exit_at: Some(ts + chrono::Duration::minutes(5)),
            exit_price: Some(100.0 + net_bps as f64 / 100.0),
            quantity: 100,
            exit_reason: Some(String::from("MAX_HOLDING_TIME")),
            net_bps: Some(net_bps),
            positive: Some(net_bps > 0),
            would_not_have_filled: false,
            label_gap: None,
            assumptions: LabelAssumptions::default(),
        }
    }

    fn dataset() -> Vec<NetReturnLabel> {
        (0..40).map(|i| label(i, 2 * i as i64 - 10)).collect()
    }
    #[test]
    fn training_is_deterministic() {
        let rows = dataset();
        let a = LinearHead::new(TrainingConfig::default())
            .train(&rows)
            .expect("train");
        let b = LinearHead::new(TrainingConfig::default())
            .train(&rows)
            .expect("train");
        assert_eq!(a, b, "training must be deterministic");
    }
}
