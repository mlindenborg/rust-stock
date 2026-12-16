//! The human spot-check harness (story SS-28 / L4, addendum 2 §2.3).
//!
//! ## Why this exists
//!
//! The crunch pipeline fills briefing text, and every field cites its sources —
//! but citations prove *provenance*, not *quality*. A summary can be correctly
//! sourced and still wrong. This harness is what keeps the error rate visible
//! instead of assumed: it samples N briefings per run for a human to review,
//! and reports the error rate over the reviews that were actually done.
//!
//! ## The honesty rule
//!
//! **An unreviewed sample is not a zero-error sample.** A harness that computed
//! "0 errors in 10 sampled" when nobody had reviewed any of them would report a
//! perfect error rate by construction. So [`SpotCheckReport::error_rate`]
//! returns `None` when nothing has been reviewed, and the rendered report says
//! how many are still outstanding.
//!
//! ## Offline only
//!
//! Nothing here is on the hot path and nothing here can reach it: selection is
//! deterministic from a seed and a set of ids, and review records are written by
//! a human or a test, never by the pipeline. A human marking a briefing wrong is
//! the only way an error enters the report.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

/// How a reviewer marked one sampled briefing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewVerdict {
    /// The briefing's text was correct and correctly sourced.
    Correct,
    /// The text was wrong, mis-sourced, or both.
    Wrong,
}

impl ReviewVerdict {
    /// The stable wire form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Correct => "correct",
            Self::Wrong => "wrong",
        }
    }
}

impl std::str::FromStr for ReviewVerdict {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "correct" => Ok(Self::Correct),
            "wrong" => Ok(Self::Wrong),
            other => Err(format!("unknown review verdict: {other}")),
        }
    }
}

/// One reviewer's mark on one sampled briefing.
#[derive(Clone, Debug)]
pub struct ReviewRecord {
    /// Which briefing this is about.
    pub briefing_id: String,
    /// What the reviewer concluded.
    pub verdict: ReviewVerdict,
    /// Free-form note, so a pattern in the errors is visible.
    pub note: String,
    /// When the review was recorded.
    pub reviewed_at: DateTime<Utc>,
}

/// Which briefings a run sampled.
#[derive(Clone, Debug)]
pub struct SpotCheckSample {
    /// The run this sample belongs to.
    pub run_id: String,
    /// The sampled briefing ids, in the order they were drawn.
    pub briefing_ids: Vec<String>,
    /// The seed the draw was deterministic on.
    pub seed: u64,
}

/// The report one run produces: what was sampled, and what was reviewed.
#[derive(Clone, Debug)]
pub struct SpotCheckReport {
    /// The run this report is about.
    pub run_id: String,
    /// How many briefings were sampled.
    pub sampled: usize,
    /// How many of the sampled have been reviewed.
    pub reviewed: usize,
    /// How many of the reviewed were marked wrong.
    pub wrong: usize,
    /// Per-verdict counts, so a partial review still says what it saw.
    pub verdicts: BTreeMap<&'static str, u64>,
}

impl SpotCheckReport {
    /// The error rate over reviewed briefings, or `None` when none were.
    ///
    /// `None` rather than `0.0`: an unreviewed sample is not a clean one, and a
    /// zero here would read as evidence the pipeline is correct.
    #[must_use]
    pub fn error_rate(&self) -> Option<f64> {
        if self.reviewed == 0 {
            return None;
        }
        Some(f64::from(self.wrong as u32) / f64::from(self.reviewed as u32))
    }

    /// How many sampled briefings are still waiting for a review.
    #[must_use]
    pub fn outstanding(&self) -> usize {
        self.sampled.saturating_sub(self.reviewed)
    }
}

/// Which briefing ids a run samples, deterministically.
///
/// The draw is a Fisher-Yates shuffle over a stride through `ids`, seeded, so
/// the same seed and the same set always produce the same sample — which is what
/// makes a spot-check reproducible and a rising error rate detectable.
///
/// The ids are visited in stride order rather than shuffled wholesale because a
/// sample that always took the first N would miss everything added later.
#[must_use]
pub fn draw_sample(ids: &[String], sample_size: usize, seed: u64) -> SpotCheckSample {
    let run_id = format!("run-{seed}");
    let mut pool: Vec<String> = ids.to_vec();
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15).max(1);

    // xorshift64: small, self-contained, and stable across platforms, so the
    // same seed means the same sample everywhere.
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };

    let take = sample_size.min(pool.len());
    for i in 0..take {
        let j = i + (next() as usize % (pool.len() - i).max(1));
        pool.swap(i, j);
    }
    pool.truncate(take);

    SpotCheckSample {
        run_id,
        briefing_ids: pool,
        seed,
    }
}

/// Build a report from a sample and the reviews recorded against it.
///
/// Reviews for briefings outside the sample are ignored rather than counted: a
/// reviewer noting something about a different run must not move this run's rate.
#[must_use]
pub fn build_report(sample: &SpotCheckSample, reviews: &[ReviewRecord]) -> SpotCheckReport {
    let in_sample: std::collections::HashSet<&str> =
        sample.briefing_ids.iter().map(|id| id.as_str()).collect();

    let mut verdicts: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut wrong = 0;
    let mut reviewed = 0;
    for review in reviews {
        if !in_sample.contains(review.briefing_id.as_str()) {
            continue;
        }
        reviewed += 1;
        if review.verdict == ReviewVerdict::Wrong {
            wrong += 1;
        }
        *verdicts.entry(review.verdict.as_str()).or_insert(0) += 1;
    }

    SpotCheckReport {
        run_id: sample.run_id.clone(),
        sampled: sample.briefing_ids.len(),
        reviewed,
        wrong,
        verdicts,
    }
}

/// Render the report as a line-oriented text block for a report file.
///
/// An unreviewed run says so explicitly rather than reporting a clean rate.
#[must_use]
pub fn render(report: &SpotCheckReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("run: {}\n", report.run_id));
    out.push_str(&format!("sampled: {}\n", report.sampled));
    out.push_str(&format!("reviewed: {}\n", report.reviewed));
    out.push_str(&format!("wrong: {}\n", report.wrong));

    match report.error_rate() {
        Some(rate) => out.push_str(&format!("error_rate: {rate:.4}\n")),
        None => out.push_str(&format!(
            "error_rate: unreviewed ({} outstanding)\n",
            report.outstanding()
        )),
    }

    for (verdict, count) in &report.verdicts {
        out.push_str(&format!("verdict {verdict}: {count}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("brief-{i:03}")).collect()
    }

    fn review(briefing_id: &str, verdict: ReviewVerdict) -> ReviewRecord {
        ReviewRecord {
            briefing_id: briefing_id.into(),
            verdict,
            note: String::new(),
            reviewed_at: Utc::now(),
        }
    }

    /// The draw is reproducible: same seed, same set, same sample.
    ///
    /// A spot-check that changed between runs could not detect a rising error
    /// rate, so this is the property the whole harness rests on.
    #[test]
    fn the_draw_is_reproducible() {
        let all = ids(40);

        let first = draw_sample(&all, 10, 7);
        let second = draw_sample(&all, 10, 7);

        assert_eq!(first.briefing_ids, second.briefing_ids);
        assert_eq!(first.briefing_ids.len(), 10);
    }

    /// A different seed gives a different sample, so a seed change really
    /// re-draws rather than returning a fixed slice.
    #[test]
    fn a_different_seed_re_draws() {
        let all = ids(40);

        let first = draw_sample(&all, 10, 7);
        let second = draw_sample(&all, 10, 8);

        assert_ne!(first.briefing_ids, second.briefing_ids);
    }

    /// The sample never repeats a briefing and never exceeds the pool.
    #[test]
    fn a_sample_has_no_duplicates_and_fits_the_pool() {
        let all = ids(40);
        let sample = draw_sample(&all, 25, 3);

        let mut sorted = sample.briefing_ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), sample.briefing_ids.len());
        assert!(sample.briefing_ids.len() <= all.len());
    }

    /// Asking for more than exists returns what does exist, not a panic.
    #[test]
    fn asking_for_more_than_exists_returns_what_exists() {
        let all = ids(5);
        let sample = draw_sample(&all, 100, 1);

        assert_eq!(sample.briefing_ids.len(), 5);
    }

    /// An empty pool draws an empty sample rather than failing.
    #[test]
    fn an_empty_pool_draws_nothing() {
        let sample = draw_sample(&[], 10, 1);
        assert!(sample.briefing_ids.is_empty());
    }

    /// The error rate is computed over the reviewed, and `None` when none are.
    ///
    /// This is the honesty rule: unreviewed is not clean.
    #[test]
    fn an_unreviewed_sample_has_no_error_rate() {
        let sample = draw_sample(&ids(40), 10, 7);
        let report = build_report(&sample, &[]);

        assert_eq!(report.error_rate(), None);
        assert_eq!(report.outstanding(), 10);
        assert!(
            render(&report).contains("unreviewed"),
            "the report must say so: {}",
            render(&report)
        );
    }

    /// A partial review rates over what was reviewed, not the whole sample.
    #[test]
    fn a_partial_review_rates_over_what_was_reviewed() {
        let sample = draw_sample(&ids(40), 4, 7);
        let mut reviews = Vec::new();
        for (i, id) in sample.briefing_ids.iter().enumerate() {
            if i < 2 {
                reviews.push(review(
                    id,
                    if i == 0 {
                        ReviewVerdict::Wrong
                    } else {
                        ReviewVerdict::Correct
                    },
                ));
            }
        }

        let report = build_report(&sample, &reviews);

        assert_eq!(report.reviewed, 2);
        assert_eq!(report.wrong, 1);
        assert_eq!(report.error_rate(), Some(0.5));
        assert_eq!(report.outstanding(), 2);
    }

    /// A review outside the sample does not move this run's rate.
    #[test]
    fn out_of_sample_reviews_are_ignored() {
        let sample = draw_sample(&ids(40), 4, 7);
        let mut reviews = vec![review(&sample.briefing_ids[0], ReviewVerdict::Correct)];
        reviews.push(review("not-in-this-sample", ReviewVerdict::Wrong));

        let report = build_report(&sample, &reviews);

        assert_eq!(report.reviewed, 1);
        assert_eq!(report.wrong, 0);
        assert_eq!(report.error_rate(), Some(0.0));
    }

    /// Verdicts are reported per kind, so a partial run still says what it saw.
    #[test]
    fn verdicts_are_reported_per_kind() {
        let sample = draw_sample(&ids(40), 4, 7);
        let reviews = vec![
            review(&sample.briefing_ids[0], ReviewVerdict::Wrong),
            review(&sample.briefing_ids[1], ReviewVerdict::Wrong),
            review(&sample.briefing_ids[2], ReviewVerdict::Correct),
        ];

        let report = build_report(&sample, &reviews);

        assert_eq!(report.verdicts.get("wrong"), Some(&2));
        assert_eq!(report.verdicts.get("correct"), Some(&1));
        assert_eq!(report.error_rate(), Some(2.0 / 3.0));
    }

    /// A fully reviewed, fully correct run reports zero.
    #[test]
    fn a_fully_reviewed_clean_run_reports_zero() {
        let sample = draw_sample(&ids(40), 4, 7);
        let reviews: Vec<_> = sample
            .briefing_ids
            .iter()
            .map(|id| review(id, ReviewVerdict::Correct))
            .collect();

        let report = build_report(&sample, &reviews);

        assert_eq!(report.outstanding(), 0);
        assert_eq!(report.error_rate(), Some(0.0));
    }

    /// The rendered report carries every number a reader needs.
    #[test]
    fn the_rendered_report_carries_the_numbers() {
        let sample = draw_sample(&ids(40), 4, 7);
        let reviews = vec![review(&sample.briefing_ids[0], ReviewVerdict::Wrong)];
        let report = build_report(&sample, &reviews);
        let text = render(&report);

        for needle in [
            "run:",
            "sampled: 4",
            "reviewed: 1",
            "wrong: 1",
            "error_rate:",
        ] {
            assert!(text.contains(needle), "missing {needle} in:\n{text}");
        }
    }

    /// Verdict parsing round-trips, so a review log written by hand parses.
    #[test]
    fn verdicts_parse_from_their_wire_form() {
        assert_eq!(
            "correct".parse::<ReviewVerdict>().expect("parses"),
            ReviewVerdict::Correct
        );
        assert_eq!(
            " WRONG ".parse::<ReviewVerdict>().expect("parses"),
            ReviewVerdict::Wrong
        );
        assert!("nonsense".parse::<ReviewVerdict>().is_err());
    }
}
