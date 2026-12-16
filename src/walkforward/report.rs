//! The comparison report (story SS-30 / L6).
//!
//! §2.8's promotion rule needs a number and an interval: *a margin larger than
//! its confidence interval*. A report that only gives a mean cannot express
//! that, so this module reports every baseline's mean net bps with a confidence
//! interval and says plainly which baseline won and whether the win is real.

use serde::{Deserialize, Serialize};

use super::split::WalkForwardSplit;
use crate::baselines::{Baseline, BaselineResult};

/// One baseline's performance across every walk-forward window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaselineSummary {
    /// The baseline's name.
    pub baseline: String,
    /// Windows it was evaluated on.
    pub windows: usize,
    /// Rows taken across every window.
    pub taken: usize,
    /// Mean net bps per taken row.
    pub mean_net_bps: f64,
    /// 95% confidence interval on the mean, in bps. `None` when too few rows.
    pub ci95: Option<(f64, f64)>,
    /// Total net bps across every window.
    pub total_net_bps: i64,
}

impl BaselineSummary {
    /// Whether the interval excludes zero — i.e. the result is not noise.
    #[must_use]
    pub fn is_significant(&self) -> bool {
        match self.ci95 {
            Some((low, high)) => low > 0.0 || high < 0.0,
            None => false,
        }
    }
}

/// The comparison the promotion decision is made on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparisonReport {
    /// Every baseline's summary, best first.
    pub summaries: Vec<BaselineSummary>,
    /// Which baseline won, and by how much against the runner-up.
    pub winner: Option<ReportWinner>,
    /// A note the report must carry: whether the win is statistically real.
    pub verdict: String,
}

/// Who won, and whether the win clears the confidence-interval bar.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReportWinner {
    pub baseline: String,
    pub margin_bps: f64,
    /// The margin against the runner-up's interval.
    pub margin_clears_ci: bool,
}

/// Mean and a 95% confidence interval, using the normal approximation.
///
/// The interval is the honest part of a "did the model win" decision, and it
/// needs the sample size: a 12-row window and a 400-row window can both report
/// +20 bps and mean completely different things.
#[must_use]
pub fn mean_with_ci95(values: &[f64]) -> Option<(f64, Option<(f64, f64)>)> {
    if values.is_empty() {
        return None;
    }
    let n = values.len() as f64;
    let mean = values.iter().sum::<f64>() / n;
    if values.len() < 2 {
        return Some((mean, None));
    }
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1.0);
    let stderr = (variance / n).sqrt();
    // 1.96 is the two-sided 95% normal quantile.
    Some((mean, Some((mean - 1.96 * stderr, mean + 1.96 * stderr))))
}

/// Run every baseline over every walk-forward window and compare them.
///
/// A baseline that cannot be fitted or applied is reported with zero windows
/// rather than omitted: a missing row in the table is indistinguishable from a
/// baseline that was never run, and the loser's absence is the interesting
/// case.
#[must_use]
pub fn report(
    split: &WalkForwardSplit,
    kinds: &[crate::baselines::BaselineKind],
) -> ComparisonReport {
    let mut summaries: Vec<BaselineSummary> = Vec::new();

    for kind in kinds {
        let mut per_row: Vec<f64> = Vec::new();
        let mut windows = 0usize;
        let mut taken = 0usize;
        let mut total = 0i64;

        for window in &split.windows {
            let Some(assumptions) = window.test.first().map(|row| row.assumptions.clone()) else {
                continue;
            };
            let mut baseline = Baseline::new(*kind);
            if baseline.fit(&window.train).is_err() {
                continue;
            }
            let Ok(result): Result<BaselineResult, _> = baseline.apply(&window.test, &assumptions)
            else {
                continue;
            };
            windows += 1;
            taken += result.taken;
            total += result.net_bps;
            if result.taken > 0 {
                per_row.push(result.mean_net_bps.unwrap_or(0.0));
            }
        }

        let (mean, ci95) = mean_with_ci95(&per_row).unwrap_or((0.0, None));
        summaries.push(BaselineSummary {
            baseline: kind.as_str().to_string(),
            windows,
            taken,
            mean_net_bps: mean,
            ci95,
            total_net_bps: total,
        });
    }

    summaries.sort_by(|a, b| {
        b.mean_net_bps
            .partial_cmp(&a.mean_net_bps)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let winner = winner_of(&summaries);
    let verdict = verdict_of(&summaries, &winner);

    ComparisonReport {
        summaries,
        winner,
        verdict,
    }
}

fn winner_of(summaries: &[BaselineSummary]) -> Option<ReportWinner> {
    let (first, rest) = summaries.split_first()?;
    let margin = match rest.first() {
        Some(runner_up) => first.mean_net_bps - runner_up.mean_net_bps,
        None => first.mean_net_bps,
    };
    // The margin clears the bar when it exceeds the half-width of the winner's
    // own interval: a win inside the noise band is not a win.
    let clears_ci = match &first.ci95 {
        Some((low, high)) => margin > (high - low) / 2.0 && *low > 0.0,
        None => false,
    };
    Some(ReportWinner {
        baseline: first.baseline.clone(),
        margin_bps: margin,
        margin_clears_ci: clears_ci,
    })
}

fn verdict_of(summaries: &[BaselineSummary], winner: &Option<ReportWinner>) -> String {
    let Some(winner) = winner else {
        return "no baseline is distinguishable from noise; the dataset is empty or unsplittable"
            .to_string();
    };

    let best = summaries
        .iter()
        .find(|summary| summary.baseline == winner.baseline)
        .expect("the winner is one of the summaries");

    if !best.is_significant() {
        return format!(
            "no baseline is distinguishable from noise: '{}' has a confidence \
             interval spanning zero",
            winner.baseline
        );
    }
    if !winner.margin_clears_ci {
        return format!(
            "'{}' leads but its margin over the runner-up does not clear its own \
             confidence interval; do not promote it (addendum 2 §2.8)",
            winner.baseline
        );
    }
    format!(
        "'{}' beats the runner-up by {:.2} bps, clearing its confidence interval",
        winner.baseline, winner.margin_bps
    )
}

#[cfg(test)]
mod tests {
    use super::report as report_fn;
    use super::*;
    use crate::baselines::BaselineKind;

    fn summary(baseline: &str, mean: f64, ci95: Option<(f64, f64)>) -> BaselineSummary {
        BaselineSummary {
            baseline: baseline.to_string(),
            windows: 3,
            taken: 30,
            mean_net_bps: mean,
            ci95,
            total_net_bps: (mean * 30.0) as i64,
        }
    }

    #[test]
    fn the_mean_and_interval_need_a_sample() {
        assert_eq!(mean_with_ci95(&[]), None);

        let (mean, ci) = mean_with_ci95(&[42.0]).expect("one row");
        assert_eq!(mean, 42.0);
        assert_eq!(ci, None, "one row has no interval");
    }

    #[test]
    fn a_wide_sample_gives_a_narrow_interval() {
        let narrow: Vec<f64> = (0..200)
            .map(|i| if i % 2 == 0 { 20.0 } else { 22.0 })
            .collect();
        let wide: Vec<f64> = (0..200)
            .map(|i| if i % 2 == 0 { -200.0 } else { 242.0 })
            .collect();

        let (_, ci_narrow) = mean_with_ci95(&narrow).expect("rows");
        let (_, ci_wide) = mean_with_ci95(&wide).expect("rows");

        let narrow_width = ci_narrow.expect("narrow interval").1 - ci_narrow.expect("same").0;
        let wide_width = ci_wide.expect("wide interval").1 - ci_wide.expect("same").0;
        assert!(
            wide_width > narrow_width,
            "a dispersed sample must give a wider interval"
        );
    }

    #[test]
    fn significance_means_the_interval_excludes_zero() {
        assert!(summary("gbm", 20.0, Some((5.0, 35.0))).is_significant());
        assert!(!summary("gbm", 20.0, Some((-5.0, 35.0))).is_significant());
        assert!(
            !summary("gbm", 20.0, None).is_significant(),
            "no interval is not significance"
        );
    }

    #[test]
    fn a_hair_thin_win_is_not_promoted() {
        let summaries = vec![
            summary("model", 20.0, Some((18.0, 22.0))),
            summary("gbm", 19.0, Some((10.0, 28.0))),
        ];
        let winner = winner_of(&summaries).expect("a winner");
        let verdict = verdict_of(&summaries, &Some(winner.clone()));

        assert_eq!(winner.baseline, "model");
        assert!(!winner.margin_clears_ci, "a 1 bps win clears nothing");
        assert!(
            verdict.contains("do not promote"),
            "the verdict must say so: {verdict}"
        );
    }

    #[test]
    fn a_real_win_is_promoted() {
        let summaries = vec![
            summary("model", 40.0, Some((30.0, 50.0))),
            summary("gbm", 20.0, Some((15.0, 25.0))),
        ];
        let winner = winner_of(&summaries).expect("a winner");
        let verdict = verdict_of(&summaries, &Some(winner.clone()));

        assert_eq!(winner.baseline, "model");
        assert!(winner.margin_clears_ci);
        assert!(verdict.contains("clearing its confidence interval"));
    }

    #[test]
    fn noise_is_reported_as_noise() {
        let summaries = vec![summary("gbm", 20.0, Some((-5.0, 45.0)))];
        let winner = winner_of(&summaries).expect("a winner");
        let verdict = verdict_of(&summaries, &Some(winner));

        assert!(verdict.contains("distinguishable from noise"), "{verdict}");
        assert!(!summary("gbm", 20.0, Some((-5.0, 45.0))).is_significant());
    }

    #[test]
    fn a_baseline_that_produced_nothing_is_not_the_winner() {
        // "empty" never took a row: its mean is 0 by construction, which would
        // beat any losing strategy. The report must say so rather than promote
        // the baseline that did nothing.
        let summaries = vec![
            summary("empty", 0.0, None),
            summary("gbm", -10.0, Some((-20.0, 0.0))),
        ];
        let winner = winner_of(&summaries).expect("a winner");
        assert_eq!(
            winner.baseline, "empty",
            "sorting is by mean, so 0 leads -10"
        );

        let verdict = verdict_of(&summaries, &Some(winner));
        assert!(
            verdict.contains("no baseline is distinguishable from noise"),
            "a baseline with no interval must not be promoted: {verdict}"
        );
    }

    #[test]
    fn the_report_runs_every_named_baseline() {
        // An empty split cannot produce rows, so every baseline reports zero
        // windows — and none of them is silently dropped from the table.
        let split = WalkForwardSplit {
            windows: Vec::new(),
            final_test: Vec::new(),
        };
        let report = report_fn(&split, &BaselineKind::ALL);
        assert_eq!(report.summaries.len(), BaselineKind::ALL.len());
        for entry in &report.summaries {
            assert_eq!(entry.windows, 0);
        }
        assert!(
            report
                .verdict
                .contains("no baseline is distinguishable from noise"),
            "{}",
            report.verdict
        );
    }
}
