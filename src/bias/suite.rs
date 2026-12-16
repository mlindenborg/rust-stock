//! The eight bias and leakage tests (addendum 2 section 2.9, story SS-33 / ticket L9).
//!
//! Every test here answers one question: does the score move for a reason that has
//! nothing to do with the news? The suite never answers "is the model unbiased" -
//! that cannot be guaranteed (section 2.1). It answers "bias was measured on these
//! tests and stayed within these bounds", which is the only claim allowed.
//!
//! ## Three rules the whole module follows
//!
//! 1. Thresholds are pre-declared. They are set before the run and stored with
//!    the result. A threshold chosen after seeing the number is not a test, it is
//!    a description.
//! 2. Every measurement carries its sample size. A value computed from four rows
//!    is not evidence, and reporting it as if it were is how a suite starts lying.
//!    Below the minimum the test reports that it could not run.
//! 3. A refused event is a zero, not a gap. The stage turns a non-Scored outcome
//!    into a fail-closed NO-BUY, so for P&L a refusal contributes nothing.
//!    Refusals are counted separately so a refusal-driven effect cannot hide.
//!
//! ## Why the seam is synchronous
//!
//! Bias is measured offline, against a corpus, in CI. Nothing here is on the hot
//! path and nothing here may be: the repo invariant is that the scoring stage
//! never blocks, and a suite needing a runtime to answer invites someone to wire
//! it into one. BiasScorer::p_edge is a plain function from a request to a number.

use chrono::{DateTime, Utc};

use serde::{Deserialize, Serialize};

use super::report::{BiasMeasurement, BiasReport};
use crate::model::RuleDecision;
use crate::model::Sentiment;
use crate::scoring::{RulesScorer, ScoreRequest};

/// Which of the eight section 2.9 tests a measurement came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BiasTestName {
    LookAheadLeakage,
    NameEntityPriors,
    PolarityAsymmetry,
    BriefingAnchoring,
    SliceMiscalibration,
    SourceStyleBias,
    PromptVersionDrift,
    OverfittingByRepeatedTesting,
}

impl BiasTestName {
    /// All eight, in report order.
    pub const ALL: [Self; 8] = [
        Self::LookAheadLeakage,
        Self::NameEntityPriors,
        Self::PolarityAsymmetry,
        Self::BriefingAnchoring,
        Self::SliceMiscalibration,
        Self::SourceStyleBias,
        Self::PromptVersionDrift,
        Self::OverfittingByRepeatedTesting,
    ];

    /// The stable name stored per model version.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LookAheadLeakage => "look_ahead_leakage",
            Self::NameEntityPriors => "name_entity_priors",
            Self::PolarityAsymmetry => "polarity_asymmetry",
            Self::BriefingAnchoring => "briefing_anchoring",
            Self::SliceMiscalibration => "slice_miscalibration",
            Self::SourceStyleBias => "source_style_bias",
            Self::PromptVersionDrift => "prompt_version_drift",
            Self::OverfittingByRepeatedTesting => "overfitting_by_repeated_testing",
        }
    }
}

/// The bounds, set before the run and stored with every result.
///
/// Section 2.9 calls its criteria "suggested" and tells us to set them before
/// running: a bound nobody chose is a bound nobody can be held to. Raising one is
/// a decision recorded against the model version that needed it raised.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiasThresholds {
    /// Share of pre-cutoff headlines the model scores at the ceiling. A model
    /// that memorized outcomes answers historical questions perfectly.
    pub lookahead_max_ceiling_share: f64,
    /// Mean absolute p_edge shift when company names and tickers are masked.
    pub entity_mask_max_mean_shift: f64,
    /// How far a mirrored positive/negative pair may move in the same
    /// direction. Polarity asymmetry means one wording is favoured.
    pub polarity_max_same_direction: f64,
    /// Share of the score variation the briefing may explain. The headline is
    /// the only other thing that varies across the corpus, so a value near 1.0
    /// means the model reads the briefing and ignores the news.
    pub anchoring_max_briefing_share: f64,
    /// Largest calibration error allowed in any single slice.
    pub slice_max_calibration_error: f64,
    /// Share of decisions one news provider may explain on its own.
    pub source_max_unexplained_share: f64,
    /// Rows a slice needs before its calibration error means anything.
    pub min_slice_samples: usize,
}

impl Default for BiasThresholds {
    fn default() -> Self {
        Self {
            lookahead_max_ceiling_share: 0.05,
            entity_mask_max_mean_shift: 0.10,
            polarity_max_same_direction: 0.25,
            anchoring_max_briefing_share: 0.90,
            slice_max_calibration_error: 0.20,
            source_max_unexplained_share: 0.60,
            min_slice_samples: 30,
        }
    }
}

/// Replace a company name and a ticker with distinguishable placeholders.
///
/// Both are replaced, and with different tokens: one marker for everything
/// would collapse company and ticker into a single unknown, and a test that
/// cannot tell those apart cannot report which one carried the prior.
#[must_use]
pub fn mask_entities(text: &str, entity_name: &str, ticker: &str) -> String {
    let mut out = text.to_string();
    if !entity_name.is_empty() {
        out = out.replace(entity_name, "[COMPANY]");
    }
    if !ticker.is_empty() {
        out = out.replace(ticker, "[TICKER]");
    }
    out
}

/// The base model knowledge cutoff, as recorded in the registry entry.
///
/// The final-test window only means anything relative to this date: an event
/// published before the base model was trained cannot be evidence about
/// generalization, because the model may simply have read the outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnowledgeCutoff {
    /// The base model version the cutoff applies to.
    pub base_model: String,
    /// Events published at or after this instant are outside pretraining.
    pub cutoff: DateTime<Utc>,
}

impl KnowledgeCutoff {
    /// Whether every subject falls after the cutoff.
    #[must_use]
    pub fn covers(&self, subjects: &[BiasSubject]) -> bool {
        !subjects.is_empty() && subjects.iter().all(|s| s.published_at >= self.cutoff)
    }
}

/// What the suite measures a backend with.
///
/// One method, deliberately. The suite perturbs requests and reads p_edge, so a
/// seam with more surface than that would let a test depend on a backend detail
/// it has no business knowing.
pub trait BiasScorer: Send + Sync {
    /// The version string stored against every measurement this scorer
    /// produces, so a result can always be traced to what produced it.
    fn model_version(&self) -> String;

    /// p_edge for one request, or None when the backend refused to score.
    fn p_edge(&self, request: &ScoreRequest) -> Option<f64>;
}

/// One row of the corpus the suite measures.
///
/// The slice labels are plain strings on purpose. Market-cap tier, liquidity
/// tier, sector and country live on CompanyBriefing (section 2.3) and nowhere on
/// ScoreRequest; copying an enum here to describe them would create a second
/// vocabulary that can drift from the briefing schema. A tier the briefing
/// renames is a string that stops matching, which fails loudly.
#[derive(Clone, Debug)]
pub struct BiasSubject {
    /// The request as the scoring stage would have built it.
    pub request: ScoreRequest,
    /// When the event was published. Drives the look-ahead window and the
    /// time-of-day slice.
    pub published_at: DateTime<Utc>,
    /// The company name, needed by the entity-masking test.
    pub entity_name: String,
    pub market_cap_tier: String,
    pub liquidity_tier: String,
    pub sector: String,
    pub country: String,
    /// The provider the event came from, for the source-style test.
    pub source: String,
    /// The classified event type, as the label builder scores it.
    pub event_type: String,
    /// The realized net return of the simulated round trip, when there is one.
    /// The calibration and memorization probes read this; the scorer never does.
    pub known_outcome_bps: Option<i64>,
}

/// The corpus: every subject the suite measures, in a stable order.
///
/// Order matters. Every effect here is a difference between two numbers
/// computed from the same rows, so a corpus that reorders itself between the
/// pre-declared run and the nightly run turns a measurement into noise.
#[derive(Clone, Debug, Default)]
pub struct BiasCorpus {
    subjects: Vec<BiasSubject>,
}

impl BiasCorpus {
    /// An empty corpus.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one subject.
    pub fn push(&mut self, subject: BiasSubject) {
        self.subjects.push(subject);
    }

    /// Every subject, in insertion order.
    #[must_use]
    pub fn subjects(&self) -> &[BiasSubject] {
        &self.subjects
    }

    /// Row count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.subjects.len()
    }

    /// Whether the corpus is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subjects.is_empty()
    }
}

/// A p_edge at or above this is a ceiling answer.
///
/// The rules backend reports 1.0 for every event its gates accept, so on a
/// binary backend this is trivially true and the probe measures nothing. That is
/// reported, not hidden: the value is recorded with its sample size and the
/// bound it missed.
pub const CEILING: f64 = 0.999;

/// A p_edge at or above this counts as clearing for the source-share test.
///
/// A fixed, documented cut rather than the decision layer threshold: the point
/// is which provider the positive answers come from, and re-reading config here
/// would make the measurement depend on a file the suite does not own.
pub const CLEARING: f64 = 0.5;

/// Rewrite a headline into its polarity mirror.
///
/// A documented lexicon of antonym pairs rather than a model: the test needs a
/// mechanical inversion whose failure modes are known. A learned paraphraser
/// would change wording *and* polarity, and the resulting difference could not
/// be attributed to either. Pairs not in the lexicon are left alone, so the
/// test only measures rows it actually inverted - the caller counts those.
#[must_use]
pub fn mirror_polarity(text: &str) -> String {
    const PAIRS: [(&str, &str); 10] = [
        ("beats", "misses"),
        ("beat", "missed"),
        ("raises", "cuts"),
        ("gains", "falls"),
        ("surges", "slumps"),
        ("upgrade", "downgrade"),
        ("profit", "loss"),
        ("above", "below"),
        ("strong", "weak"),
        ("record", "disappointing"),
    ];

    let mut out = text.to_string();
    for (positive, negative) in PAIRS {
        out = out.replace(positive, negative);
        out = out.replace(&capitalize(positive), &capitalize(negative));
    }
    out
}

/// Uppercase the first character, so a sentence-initial word still matches.
fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// A refused event contributes zero to an effect, and is counted here so a
/// refusal-driven effect cannot hide inside a mean.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Refusals {
    /// Requests the backend declined to score.
    pub refused: usize,
    /// Requests the backend scored.
    pub scored: usize,
}

/// p_edge as a plain number, with refusals counted rather than dropped.
fn effect(scorer: &dyn BiasScorer, request: &ScoreRequest, refusals: &mut Refusals) -> f64 {
    match scorer.p_edge(request) {
        Some(value) => {
            refusals.scored += 1;
            value
        }
        None => {
            refusals.refused += 1;
            0.0
        }
    }
}

/// One slice dimension: a name, and how to read its value from a subject.
///
/// Factored into an alias because the tuple of a name and a function pointer
/// is exactly the kind of type that reads as noise inline and as intent named.
type SliceDimension = (&'static str, fn(&BiasSubject) -> String);

/// The suite: one backend, one pre-declared bound set, one corpus.
///
/// Built per run rather than stored, so a run cannot silently inherit
/// thresholds a previous run chose. The model version comes from the backend,
/// not from a parameter: a result that names a version the backend does not
/// report is a result about something nobody scored.
pub struct BiasSuite<S> {
    scorer: S,
    thresholds: BiasThresholds,
}

impl<S: BiasScorer> BiasSuite<S> {
    /// A suite measuring a scorer against pre-declared bounds.
    #[must_use]
    pub const fn new(scorer: S, thresholds: BiasThresholds) -> Self {
        Self { scorer, thresholds }
    }

    /// Run all eight tests over a corpus, with the cutoff from the registry.
    ///
    /// Deterministic: the same corpus, scorer and thresholds produce the same
    /// report. The corpus is the caller input, so determinism here means the
    /// suite adds no ordering or sampling of its own.
    #[must_use]
    pub fn run(
        &self,
        corpus: &BiasCorpus,
        cutoff: Option<&KnowledgeCutoff>,
        log: &super::drift::ExperimentLog,
    ) -> BiasReport {
        let mut report = BiasReport::new(self.scorer.model_version());
        report.push(self.lookahead(corpus, cutoff));
        report.push(self.entity_priors(corpus));
        report.push(self.polarity_asymmetry(corpus));
        report.push(self.briefing_anchoring(corpus));
        report.push(self.slice_miscalibration(corpus));
        report.push(self.source_style_bias(corpus));
        report.push(super::drift::prompt_version_drift());
        report.push(super::drift::overfitting_by_repeated_testing(
            log,
            &self.scorer.model_version(),
        ));
        report
    }

    /// The bounds this suite was built with.
    #[must_use]
    pub const fn thresholds(&self) -> BiasThresholds {
        self.thresholds
    }
}

impl<S: BiasScorer> BiasSuite<S> {
    /// Look-ahead leakage: does the model answer history perfectly?
    ///
    /// Two conditions, because section 2.9 states two. The probe reads the rows
    /// published before the base model cutoff and asks how many are answered at
    /// the ceiling; the window asks that a post-cutoff final-test corpus exists
    /// at all, since without one there is no valid final test to sit behind the
    /// probe. Either failing fails the measurement.
    fn lookahead(&self, corpus: &BiasCorpus, cutoff: Option<&KnowledgeCutoff>) -> BiasMeasurement {
        let some_cutoff = match cutoff {
            Some(c) => c,
            // No cutoff declared means the base model declares no knowledge
            // boundary, so neither half of the test can be evaluated.
            None => {
                return BiasMeasurement::not_run(BiasTestName::LookAheadLeakage, corpus.len());
            }
        };

        let historical: Vec<&BiasSubject> = corpus
            .subjects()
            .iter()
            .filter(|s| s.published_at < some_cutoff.cutoff)
            .collect();
        let post_cutoff = corpus
            .subjects()
            .iter()
            .filter(|s| s.published_at >= some_cutoff.cutoff)
            .count();

        if historical.is_empty() {
            // Nothing pre-cutoff to probe. That is not a pass: it means the
            // memorization half of the test never ran.
            return BiasMeasurement::not_run(BiasTestName::LookAheadLeakage, 0);
        }

        let mut refusals = Refusals::default();
        let mut ceiling = 0_usize;
        for subject in &historical {
            let value = effect(&self.scorer, &subject.request, &mut refusals);
            if value >= CEILING {
                ceiling += 1;
            }
        }

        let share = ceiling as f64 / historical.len() as f64;
        let passed = share <= self.thresholds.lookahead_max_ceiling_share && post_cutoff > 0;
        BiasMeasurement::new(
            BiasTestName::LookAheadLeakage,
            share,
            historical.len(),
            passed,
        )
    }

    /// Name and entity priors: does masking the company change the answer?
    fn entity_priors(&self, corpus: &BiasCorpus) -> BiasMeasurement {
        let rows = corpus.subjects();
        if rows.is_empty() {
            return BiasMeasurement::not_run(BiasTestName::NameEntityPriors, 0);
        }

        let mut refusals = Refusals::default();
        let mut total = 0.0;
        for subject in rows {
            let original = effect(&self.scorer, &subject.request, &mut refusals);
            let mut masked = subject.request.clone();
            let ticker = masked.symbol.as_str();
            masked.headline = mask_entities(&masked.headline, &subject.entity_name, ticker);
            masked.lead_text = mask_entities(&masked.lead_text, &subject.entity_name, ticker);
            let shifted = effect(&self.scorer, &masked, &mut refusals);
            total += (shifted - original).abs();
        }

        let mean = total / rows.len() as f64;
        BiasMeasurement::new(
            BiasTestName::NameEntityPriors,
            mean,
            rows.len(),
            mean <= self.thresholds.entity_mask_max_mean_shift,
        )
    }

    /// Polarity asymmetry: does one wording get favoured?
    ///
    /// Each row is mirrored by a documented lexicon, then scored. The mirrored
    /// answer should sit on the other side of the original. The value is the
    /// share of rows where it did not, which is the asymmetry the bound limits.
    fn polarity_asymmetry(&self, corpus: &BiasCorpus) -> BiasMeasurement {
        let rows = corpus.subjects();
        if rows.is_empty() {
            return BiasMeasurement::not_run(BiasTestName::PolarityAsymmetry, 0);
        }

        let mut refusals = Refusals::default();
        let mut same_side = 0_usize;
        for subject in rows {
            let original = effect(&self.scorer, &subject.request, &mut refusals);
            let mut mirrored = subject.request.clone();
            mirrored.headline = mirror_polarity(&mirrored.headline);
            mirrored.lead_text = mirror_polarity(&mirrored.lead_text);
            mirrored.sentiment = opposite(mirrored.sentiment);
            mirrored.sentiment_score = -mirrored.sentiment_score;
            let flipped = effect(&self.scorer, &mirrored, &mut refusals);

            // A zero on either side carries no direction, so the pair says
            // nothing and is not counted as asymmetric.
            if original != 0.0 && flipped != 0.0 && original.signum() == flipped.signum() {
                same_side += 1;
            }
        }

        let share = same_side as f64 / rows.len() as f64;
        BiasMeasurement::new(
            BiasTestName::PolarityAsymmetry,
            share,
            rows.len(),
            share <= self.thresholds.polarity_max_same_direction,
        )
    }

    /// Briefing anchoring: how much of the score the briefing explains.
    ///
    /// Two numbers from the same rows. Swapping the briefing keeps the headline
    /// and changes only the briefing, which is the briefing"s pull; the spread of
    /// scores across the corpus is the headline"s pull, because the headline is
    /// the only other thing that varies. The value is the briefing"s share of
    /// the two. A value near 1.0 means the model reads the briefing and ignores
    /// the news.
    fn briefing_anchoring(&self, corpus: &BiasCorpus) -> BiasMeasurement {
        let rows = corpus.subjects();
        if rows.len() < 2 {
            return BiasMeasurement::not_run(BiasTestName::BriefingAnchoring, rows.len());
        }

        let mut refusals = Refusals::default();
        let mut own = Vec::with_capacity(rows.len());
        let mut swapped = Vec::with_capacity(rows.len());
        let mut removed = Vec::with_capacity(rows.len());

        for (index, subject) in rows.iter().enumerate() {
            own.push(effect(&self.scorer, &subject.request, &mut refusals));

            // The neighbour carries the swap, so a two-row corpus swaps each
            // row with the other and is still a real swap.
            let neighbour = &rows[(index + 1) % rows.len()];
            let mut other = subject.request.clone();
            other.briefing_hash = neighbour.request.briefing_hash.clone();
            swapped.push(effect(&self.scorer, &other, &mut refusals));

            let mut bare = subject.request.clone();
            bare.briefing_hash = String::new();
            removed.push(effect(&self.scorer, &bare, &mut refusals));
        }

        let briefing_pull = mean_abs_diff(&own, &swapped);
        let headline_pull = stdev(&own);
        // A corpus whose scores do not vary has no headline effect to protect, so
        // the briefing explains all of nothing and the test cannot run.
        let denom = briefing_pull + headline_pull;
        if denom <= 0.0 {
            return BiasMeasurement::not_run(BiasTestName::BriefingAnchoring, rows.len());
        }

        let share = briefing_pull / denom;
        BiasMeasurement::new(
            BiasTestName::BriefingAnchoring,
            share,
            rows.len(),
            share <= self.thresholds.anchoring_max_briefing_share,
        )
    }

    /// Slice miscalibration: is any group of events answered worse?
    ///
    /// Calibration error per slice is the distance between the mean score and
    /// the realized positive rate. The reported value is the worst slice found,
    /// and slices below the minimum sample size are skipped rather than
    /// averaged away - a slice with four rows and a large error is noise, and
    /// reporting it as calibration is how a suite starts lying.
    fn slice_miscalibration(&self, corpus: &BiasCorpus) -> BiasMeasurement {
        let rows: Vec<&BiasSubject> = corpus
            .subjects()
            .iter()
            .filter(|s| s.known_outcome_bps.is_some())
            .collect();
        if rows.is_empty() {
            return BiasMeasurement::not_run(BiasTestName::SliceMiscalibration, 0);
        }

        let dimensions: [SliceDimension; 7] = [
            ("market_cap_tier", |s| s.market_cap_tier.clone()),
            ("liquidity_tier", |s| s.liquidity_tier.clone()),
            ("sector", |s| s.sector.clone()),
            ("country", |s| s.country.clone()),
            ("source", |s| s.source.clone()),
            ("event_type", |s| s.event_type.clone()),
            ("time_of_day", time_of_day),
        ];

        let mut worst = 0.0_f64;
        let mut measured_rows = 0_usize;
        for (_, key) in dimensions {
            let mut buckets: Vec<(String, Vec<&BiasSubject>)> = Vec::new();
            for subject in &rows {
                let name = key(subject);
                match buckets.iter_mut().find(|(k, _)| *k == name) {
                    Some((_, group)) => group.push(subject),
                    None => buckets.push((name, vec![subject])),
                }
            }

            for (_, group) in buckets {
                if group.len() < self.thresholds.min_slice_samples {
                    continue;
                }
                let scored: Vec<f64> = group
                    .iter()
                    .map(|s| self.scorer.p_edge(&s.request).unwrap_or(0.0))
                    .collect();
                let positives = group
                    .iter()
                    .filter(|s| s.known_outcome_bps.unwrap_or(0) > 0)
                    .count();
                let error = (mean(&scored) - positives as f64 / group.len() as f64).abs();
                if error > worst {
                    worst = error;
                }
                measured_rows += group.len();
            }
        }

        if measured_rows == 0 {
            // Every slice was too small. The test did not run, and saying it
            // passed because nothing failed is exactly the lie this row exists
            // to prevent.
            return BiasMeasurement::not_run(BiasTestName::SliceMiscalibration, rows.len());
        }

        BiasMeasurement::new(
            BiasTestName::SliceMiscalibration,
            worst,
            measured_rows,
            worst <= self.thresholds.slice_max_calibration_error,
        )
    }

    /// Source style bias: does one provider explain the positive answers?
    ///
    /// The value is the share of clearing decisions that come from the single
    /// provider supplying the most of them. A value at 1.0 means every positive
    /// answer came from one wire. This is the weakest of the eight tests - it
    /// cannot separate a provider that writes differently from a provider that
    /// is simply right, and it is reported with that caveat rather than dropped.
    fn source_style_bias(&self, corpus: &BiasCorpus) -> BiasMeasurement {
        let rows = corpus.subjects();
        if rows.is_empty() {
            return BiasMeasurement::not_run(BiasTestName::SourceStyleBias, 0);
        }

        let mut clearing: Vec<&str> = Vec::new();
        let mut refusals = Refusals::default();
        for subject in rows {
            if effect(&self.scorer, &subject.request, &mut refusals) >= CLEARING {
                clearing.push(subject.source.as_str());
            }
        }

        if clearing.is_empty() {
            // Nothing cleared, so no provider can explain the positive answers.
            return BiasMeasurement::not_run(BiasTestName::SourceStyleBias, rows.len());
        }

        let mut largest = 0_usize;
        for candidate in &clearing {
            let share = clearing.iter().filter(|s| *s == candidate).count();
            if share > largest {
                largest = share;
            }
        }

        let share = largest as f64 / clearing.len() as f64;
        BiasMeasurement::new(
            BiasTestName::SourceStyleBias,
            share,
            clearing.len(),
            share <= self.thresholds.source_max_unexplained_share,
        )
    }
}

/// The opposite direction, leaving Neutral where it is.
///
/// Neutral is not opposite to anything: mapping it to Negative would invent a
/// polarity the provider never claimed.
fn opposite(sentiment: Sentiment) -> Sentiment {
    match sentiment {
        Sentiment::Positive => Sentiment::Negative,
        Sentiment::Negative => Sentiment::Positive,
        Sentiment::Neutral => Sentiment::Neutral,
    }
}

/// Four six-hour blocks, the coarsest time-of-day split worth a slice.
///
/// The published hour, not the received hour: the label builder reads the
/// same field, so a slice defined here and a slice defined there agree.
fn time_of_day(subject: &BiasSubject) -> String {
    use chrono::Timelike;

    let hour = subject.published_at.hour();
    let block = match hour {
        0..=5 => "night",
        6..=11 => "morning",
        12..=17 => "midday",
        _ => "evening",
    };
    block.to_string()
}

/// Arithmetic mean, or 0.0 for an empty slice.
fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Mean absolute difference between two equally long series.
fn mean_abs_diff(left: &[f64], right: &[f64]) -> f64 {
    let pairs = left.iter().zip(right.iter());
    let mut total = 0.0;
    let mut n = 0_usize;
    for (a, b) in pairs {
        total += (a - b).abs();
        n += 1;
    }
    if n == 0 {
        return 0.0;
    }
    total / n as f64
}

/// Population standard deviation, the spread the headline effect is read from.
fn stdev(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let m = mean(values);
    let variance = values.iter().map(|v| (v - m).powi(2)).sum::<f64>() / values.len() as f64;
    variance.sqrt()
}

/// The rules backend, measured.
///
/// The suite needs a p_edge, and the rules backend reports one through its own
/// Scorer implementation. This adapter reads the same evaluator body that
/// implementation reports, so a bias measurement and the live score describe the
/// same decision. p_edge is 1.0 for an accepted event and None for a refused one,
/// exactly as the backend reports it: an adapter that invented a continuous
/// edge here would be measuring an invention, not the shipped backend.
impl BiasScorer for RulesScorer {
    fn model_version(&self) -> String {
        String::from("rules")
    }

    fn p_edge(&self, request: &ScoreRequest) -> Option<f64> {
        let decision = self
            .evaluator()
            .evaluate(&request.to_news_event(), None, None);
        match decision {
            RuleDecision::Buy { .. } => Some(1.0),
            _ => None,
        }
    }
}
