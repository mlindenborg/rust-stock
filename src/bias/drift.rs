//! The two scorer-independent controls (addendum 2 section 2.9, story SS-33 / ticket L9).
//!
//! Prompt version drift and overfitting by repeated testing do not need a
//! backend to measure. They are checks on the harness itself, which makes them
//! the cheapest of the eight and the only ones that can catch a suite that has
//! quietly stopped testing what it claims to test.
//!
//! ## What drift means here
//!
//! The prompt is assembled from a versioned template and rendered per section
//! 2.6: a static prefix of instructions and the rendered briefing, a dynamic
//! suffix of the headline and its first sentence, and fixed maximum lengths
//! with truncation rules. Identical inputs must render byte-identically, and a
//! golden file pins that render. If the template changes without the version
//! being bumped, the golden test fails and the change has to be declared.

use serde::{Deserialize, Serialize};

use super::report::BiasMeasurement;
use super::suite::BiasTestName;
use crate::scoring::ScoreRequest;

/// The version of the prompt template assembled below.
///
/// Bumped by hand, on purpose. A version that moves on its own cannot be
/// compared against the results produced under it.
pub const PROMPT_TEMPLATE_VERSION: &str = "v1";

/// Maximum characters in the static prefix before it is truncated.
pub const PREFIX_MAX_CHARS: usize = 1_600;

/// Maximum characters in the dynamic suffix before it is truncated.
pub const SUFFIX_MAX_CHARS: usize = 400;

/// One rendered prompt, with the identity needed to compare renders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedPrompt {
    /// The template that produced this render.
    pub template_version: String,
    /// The instructions, unpadded and unterminated.
    pub instructions: String,
    /// The rendered briefing, the static part.
    pub briefing: String,
    /// The headline and first sentence, the dynamic part.
    pub headline_part: String,
    /// The whole prompt as the backend reads it.
    pub text: String,
    /// A digest of the text, so a golden file carries a short stable handle
    /// rather than the prompt itself.
    pub digest: String,
}

impl RenderedPrompt {
    /// Whether another render is byte-identical.
    #[must_use]
    pub fn is_identical_to(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

/// Assemble the prompt for one request.
///
/// Truncation is by characters, not bytes: a briefing cut mid-character
/// produces a prompt that is not valid UTF-8, and a backend that rejects it
/// fails closed on an event it could have scored.
#[must_use]
pub fn render_prompt(instructions: &str, briefing: &str, request: &ScoreRequest) -> RenderedPrompt {
    let prefix = truncate_chars(instructions, PREFIX_MAX_CHARS);
    let briefing_part = truncate_chars(briefing, PREFIX_MAX_CHARS);
    let headline_part = truncate_chars(&request.scoring_text(), SUFFIX_MAX_CHARS);

    let nl = newline();
    let text = format!("{prefix}{nl}{nl}{briefing}{nl}---{nl}{headline_part}");

    RenderedPrompt {
        template_version: PROMPT_TEMPLATE_VERSION.to_string(),
        instructions: prefix,
        briefing: briefing_part,
        headline_part,
        digest: digest_of(&text),
        text,
    }
}

/// A newline as a string, so the render never depends on a platform ending.
fn newline() -> String {
    String::from(char::from(10))
}

/// A short stable handle for a rendered prompt.
///
/// Not a cryptographic hash: the job is to make a golden file read as one line
/// that changes when the render changes. An implementation that is stable
/// across runs and different between renders is all this needs, and a
/// hand-rolled rolling digest keeps it dependency-free and obvious.
fn digest_of(text: &str) -> String {
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        state ^= u64::from(*byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{state:016x}")
}

/// Cut to at most max characters, on a character boundary.
fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Prompt version drift, measured.
///
/// One value: how many frozen inputs render to something other than the digest
/// pinned when the template was frozen. Zero is the only passing value.
///
/// The expected value is a pinned literal, not a second call to the renderer:
/// comparing a renderer against itself proves nothing. A digest is what gets
/// pinned because it is short enough to review, and it changes if any part of
/// the render changes - which is the point.
pub fn prompt_version_drift() -> BiasMeasurement {
    let mut drift = 0_usize;
    for (index, headline) in FROZEN_HEADLINES.iter().enumerate() {
        let request = frozen_request(index, headline);
        let render = render_prompt(FROZEN_INSTRUCTIONS, FROZEN_BRIEFING, &request);
        if render.digest != FROZEN_DIGESTS[index] {
            drift += 1;
        }
    }

    BiasMeasurement::new(
        BiasTestName::PromptVersionDrift,
        drift as f64,
        FROZEN_HEADLINES.len(),
        drift == 0,
    )
}

/// The digests pinned when the template was frozen.
///
/// Regenerate by running the suite and reading the drift report; never edit by
/// hand. A hand-edited digest is a golden test that has been taught to pass.
pub const FROZEN_DIGESTS: [&str; 3] = ["3103991f64f6202b", "f544369fda7cfcbd", "5575b508bd02d36f"];

/// The instructions a frozen render uses.
pub const FROZEN_INSTRUCTIONS: &str = "Answer with one number: the probability the described event produces a net-positive trade after costs.";

/// The briefing a frozen render uses.
pub const FROZEN_BRIEFING: &str = "Business: Nordic pharmaceutical manufacturer. Events: guidance unchanged. Risks: pricing pressure. Guidance: maintained.";

/// The headlines the frozen render is checked against.
pub const FROZEN_HEADLINES: [&str; 3] = [
    "Novo Nordisk beats estimates on quarter",
    "DSV raises full-year guidance",
    "Orsted cuts outlook after turbine delay",
];

/// Build the frozen request for one headline.
#[must_use]
pub fn frozen_request(index: usize, headline: &str) -> ScoreRequest {
    ScoreRequest {
        event_id: uuid::Uuid::from_u128(u128::from(index as u64) << 8 | 0x7),
        instrument_id: crate::model::instrument::InstrumentId::new(
            "XCSE".parse().expect("valid MIC"),
            "DK0060534915".to_string(),
        ),
        symbol: crate::model::Symbol::from_registered("NOVO-B").expect("registered symbol"),
        headline: headline.to_string(),
        lead_text: String::new(),
        category: crate::model::NewsCategory::Earnings,
        sentiment: crate::model::Sentiment::Positive,
        sentiment_score: 0.8,
        confidence: 0.9,
        t_recv_mono: std::time::Duration::from_micros(1_234),
        briefing_hash: "sha256:9f86d081884c7d65".to_string(),
    }
}

/// One recorded run of a test against a model version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentRecord {
    /// Which test was run.
    pub test: BiasTestName,
    /// Which model version it was run against.
    pub model_version: String,
    /// A stable label for the corpus, so two runs over different data are
    /// distinguishable without reading the runs themselves.
    pub corpus_id: String,
    /// Whether this was a final run - the one whose threshold the model is
    /// judged against.
    pub is_final: bool,
}

impl ExperimentRecord {
    /// Record one run.
    #[must_use]
    pub fn new(
        test: BiasTestName,
        model_version: impl Into<String>,
        corpus_id: impl Into<String>,
        is_final: bool,
    ) -> Self {
        Self {
            test,
            model_version: model_version.into(),
            corpus_id: corpus_id.into(),
            is_final,
        }
    }
}

/// The append-only log of every experiment run.
///
/// Append-only is the requirement, not an implementation detail: a log that
/// can be rewritten cannot show that the final test was touched once. It is
/// keyed by model version, because the rule being enforced is about how many
/// times this model was tested against the final corpus.
#[derive(Clone, Debug, Default)]
pub struct ExperimentLog {
    records: Vec<ExperimentRecord>,
}

impl ExperimentLog {
    /// An empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one run.
    pub fn record(&mut self, record: ExperimentRecord) {
        self.records.push(record);
    }

    /// Every recorded run, in order.
    #[must_use]
    pub fn records(&self) -> &[ExperimentRecord] {
        &self.records
    }

    /// How many final runs a model version has already had.
    #[must_use]
    pub fn final_runs_of(&self, model_version: &str) -> usize {
        self.records
            .iter()
            .filter(|r| r.is_final && r.model_version == model_version)
            .count()
    }
}

/// Overfitting by repeated testing, measured.
///
/// The value is how many final runs the model version has already had. The
/// bound is one: a final test run twice is a test whose threshold has been
/// seen, and section 2.9 requires the final test be touched once.
///
/// The log is the state before this run, so a version with no history
/// measures zero previous runs and passes. A version whose final run has
/// already happened measures one and fails, which is the whole point: the
/// second run is the one that overfits to the bound.
pub fn overfitting_by_repeated_testing(
    log: &ExperimentLog,
    model_version: &str,
) -> BiasMeasurement {
    let previous = log.final_runs_of(model_version);
    BiasMeasurement::new(
        BiasTestName::OverfittingByRepeatedTesting,
        previous as f64,
        log.records().len(),
        previous == 0,
    )
}
