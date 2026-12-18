//! `ScoreRequest`, `Score` and `ScoreOutcome` — the scoring wire contract
//! (addendum 2 §2.3, story SS-26 / ticket L2).
//!
//! Three properties the contract enforces:
//!
//! 1. **A score is only ever numbers.** `p_edge`, `expected_net_bps` and
//!    `confidence` are the whole payload; there is no free-text field, because
//!    free text in the hot path is banned (§2.6) and because a sentence cannot
//!    be validated. Explanations are produced offline by SS-36 (L12).
//! 2. **A score is traceable.** Every `Score` names its `model_version` and the
//!    `briefing_hash` it was scored against, so a decision can be reproduced.
//! 3. **Not finishing is an outcome, not an exception.** [`ScoreOutcome`] has a
//!    `Timeout` and an `Error` variant, and the caller turns both into NO-BUY
//!    (§2.4). Nothing is retried and nothing is queued behind newer events.

use std::fmt;
use std::time::Duration;

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::briefing::EventType;
use crate::model::NewsCategory;
use crate::model::NewsEvent;
use crate::model::Sentiment;
use crate::model::Symbol;
use crate::model::instrument::InstrumentId;

/// One event to score.
///
/// `headline` and `lead_text` carry only what any model is allowed to read: the
/// headline and the first sentence. The rest of an article never enters the hot
/// path.
///
/// `sentiment`, `sentiment_score` and `confidence` are the provider's own
/// inputs, carried verbatim. They are what the deterministic gates consume
/// today, which makes [`crate::scoring::RulesScorer`] an exact baseline of
/// current behaviour. A learned backend (L7/L10) must not lean on them: that
/// dependency is the leakage the scoring epic exists to remove (addendum 2
/// §2.11).
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScoreRequest {
    pub event_id: Uuid,
    pub instrument_id: InstrumentId,
    /// The venue-qualified ticker the event is about (spec §2).
    pub symbol: Symbol,
    pub headline: String,
    /// First sentence only. May be empty when a provider ships headline-only.
    pub lead_text: String,
    /// The event class the provider assigned.
    pub category: NewsCategory,
    /// The direction the provider attached to this event.
    pub sentiment: Sentiment,
    /// The provider's signed sentiment strength, in `[-1.0, 1.0]`.
    pub sentiment_score: f64,
    /// The provider's confidence in its own classification, in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Monotonic receive stamp from the feed read (SS-5 wall/mono clock pair).
    pub t_recv_mono: Duration,
    /// Hash of the `CompanyBriefing` this request is scored against.
    pub briefing_hash: String,
}

impl ScoreRequest {
    /// The text the model reads: headline then first sentence.
    #[must_use]
    pub fn scoring_text(&self) -> String {
        if self.lead_text.trim().is_empty() {
            self.headline.clone()
        } else {
            format!("{}\n{}", self.headline, self.lead_text)
        }
    }

    /// The event as the news feed would have delivered it.
    ///
    /// The bridge from a score request back to the domain event the
    /// deterministic gates consume, so `RulesScorer` reports the evaluator's
    /// verdict instead of re-deriving it from the same inputs two ways.
    ///
    /// The provider values are passed straight through: the request carries
    /// them, and re-deriving a direction from the headline would be a second,
    /// disagreeing classifier.
    ///
    /// `category` stays the provider's coarse [`NewsCategory`]. The finer
    /// [`EventType`] vocabulary is deliberately **not** derived here: telling a
    /// guidance cut from a guidance raise is a classification problem, and
    /// guessing it from keywords would put a second, disagreeing classifier in
    /// the hot path. A backend that cannot classify reports
    /// [`EventType::Other`], which the briefing contract already treats as
    /// "no usable history" rather than as a real class.
    #[must_use]
    pub fn to_news_event(&self) -> NewsEvent {
        NewsEvent {
            id: self.event_id,
            symbol: self.symbol,
            // The feed's own `published_at` is not carried on the request: the
            // monotonic stamp is what the hot path has, and the gates that read
            // the wall clock are the engine's, not the scorer's.
            published_at: DateTime::UNIX_EPOCH
                + chrono::Duration::milliseconds(self.t_recv_mono.as_millis() as i64),
            source: "scoring".into(),
            headline: self.headline.clone(),
            body_summary: self.lead_text.clone(),
            sentiment: self.sentiment,
            sentiment_score: self.sentiment_score,
            category: self.category,
            confidence: self.confidence,
            // A scorer request is a re-shaping of an event that already
            // arrived through a feed, so the tag is false here. SS-40 reads
            // this flag to exclude synthetic rows from training, KPI and
            // promotion surfaces, and the default must be the honest one.
            synthetic: false,
        }
    }
}

/// What the scorer produced, or failed to produce.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Score {
    pub event_id: Uuid,
    /// Probability the event has a tradable edge, 0.0–1.0.
    pub p_edge: f64,
    /// Expected net edge after spread, fees and slippage, in bps.
    pub expected_net_bps: f64,
    /// Model confidence in `p_edge`, 0.0–1.0. Not `p_edge` itself.
    pub confidence: f64,
    pub event_type: EventType,
    /// Whether the headline is actually about this instrument rather than
    /// merely mentioning its ticker.
    pub subject_is_ticker: bool,
    pub model_version: String,
    pub briefing_hash: String,
    /// Wall time the inference took, measured by the scoring stage.
    pub latency_us: u64,
}

impl Score {
    /// Apply every contract rule.
    ///
    /// # Errors
    ///
    /// The first rule that fails, in a stable order.
    pub fn validate(&self) -> Result<(), ScoreError> {
        if !self.p_edge.is_finite() || !(0.0..=1.0).contains(&self.p_edge) {
            return Err(ScoreError::PEdgeOutOfRange { value: self.p_edge });
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(ScoreError::ConfidenceOutOfRange {
                value: self.confidence,
            });
        }
        if !self.expected_net_bps.is_finite() {
            return Err(ScoreError::ExpectedNetBpsNotFinite);
        }
        if self.model_version.trim().is_empty() {
            return Err(ScoreError::MissingModelVersion);
        }
        if self.briefing_hash.trim().is_empty() {
            return Err(ScoreError::MissingBriefingHash);
        }
        Ok(())
    }

    /// Whether this score clears a minimum edge *and* confidence.
    ///
    /// The decision layer still applies the hard gates first (§2.1): this is a
    /// filter on the score itself, never a licence to override a gate.
    #[must_use]
    pub fn clears(&self, min_p_edge: f64, min_confidence: f64) -> bool {
        self.p_edge >= min_p_edge && self.confidence >= min_confidence
    }
}

/// The three ways a scoring attempt can end.
///
/// Converted to a decision by the scoring stage (SS-25 / L1): `Timeout` becomes
/// NO-BUY with `SCORER_TIMEOUT`, `Error` becomes NO-BUY with `SCORER_ERROR`.
/// Both reason codes live in [`crate::strategy::reason_codes`] and belong to that
/// story, which owns the decision path.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum ScoreOutcome {
    Scored(Score),
    Timeout,
    Error { reason: String },
}

impl ScoreOutcome {
    /// The score, when there is one.
    #[must_use]
    pub const fn score(&self) -> Option<&Score> {
        match self {
            Self::Scored(score) => Some(score),
            Self::Timeout | Self::Error { .. } => None,
        }
    }

    /// Whether the backend finished inside the deadline.
    #[must_use]
    pub const fn is_scored(&self) -> bool {
        matches!(self, Self::Scored(_))
    }

    /// Why scoring did not produce a score, for logs.
    #[must_use]
    pub fn failure_reason(&self) -> Option<String> {
        match self {
            Self::Scored(_) => None,
            Self::Timeout => Some("scorer deadline exceeded".to_string()),
            Self::Error { reason } => Some(reason.clone()),
        }
    }
}

impl fmt::Display for ScoreOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scored(score) => write!(
                f,
                "scored p_edge={:.4} expected_net_bps={:.2} confidence={:.4}",
                score.p_edge, score.expected_net_bps, score.confidence
            ),
            Self::Timeout => f.write_str("timeout"),
            Self::Error { reason } => write!(f, "error: {reason}"),
        }
    }
}

/// Why a score was rejected by [`Score::validate`].
#[derive(Debug, Error, PartialEq)]
pub enum ScoreError {
    #[error("p_edge {value} is outside 0.0..=1.0")]
    PEdgeOutOfRange { value: f64 },

    #[error("confidence {value} is outside 0.0..=1.0")]
    ConfidenceOutOfRange { value: f64 },

    #[error("expected_net_bps is not finite")]
    ExpectedNetBpsNotFinite,

    #[error("score carries no model version")]
    MissingModelVersion,

    #[error("score carries no briefing hash")]
    MissingBriefingHash,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::instrument::InstrumentId;
    use crate::venues::VenueMic;
    use uuid::Uuid;

    fn identity() -> InstrumentId {
        InstrumentId {
            venue_mic: "XCSE".parse::<VenueMic>().expect("valid MIC"),
            ticker: "NOVO-B".to_string(),
        }
    }

    fn event_id() -> Uuid {
        Uuid::parse_str("11111111-1111-1111-1111-111111111111").expect("valid uuid")
    }

    fn request() -> ScoreRequest {
        ScoreRequest {
            event_id: event_id(),
            instrument_id: identity(),
            symbol: crate::model::Symbol::from_registered("NOVO-B").expect("registered symbol"),
            headline: "Novo Nordisk beats on insulin volumes in Q3".to_string(),
            lead_text: "Adjusted EPS rose 12% year on year.".to_string(),
            category: crate::model::NewsCategory::Earnings,
            sentiment: Sentiment::Positive,
            sentiment_score: 0.8,
            confidence: 0.9,
            t_recv_mono: Duration::from_micros(1_234),
            briefing_hash: "sha256:9f86d081884c7d65".to_string(),
        }
    }

    fn score() -> Score {
        Score {
            event_id: event_id(),
            p_edge: 0.62,
            expected_net_bps: 24.5,
            confidence: 0.71,
            event_type: EventType::EarningsBeat,
            subject_is_ticker: true,
            model_version: "rules-baseline@1.0.0".to_string(),
            briefing_hash: "sha256:9f86d081884c7d65".to_string(),
            latency_us: 812,
        }
    }

    #[test]
    fn a_well_formed_score_validates() {
        assert_eq!(score().validate(), Ok(()));
    }

    #[test]
    fn probabilities_outside_zero_to_one_are_rejected() {
        // `NaN != NaN`, so these errors cannot be compared with `==` (their
        // derived PartialEq fails on a NaN payload). Assert on the variant and
        // check the payload through its class instead.
        for value in [-0.01, 1.01, f64::NAN] {
            let mut s = score();
            s.p_edge = value;
            assert!(
                matches!(s.validate(), Err(ScoreError::PEdgeOutOfRange { .. })),
                "p_edge {value} must be rejected"
            );

            let mut s = score();
            s.confidence = value;
            assert!(
                matches!(s.validate(), Err(ScoreError::ConfidenceOutOfRange { .. })),
                "confidence {value} must be rejected"
            );
        }

        // And the boundary values are accepted.
        let mut s = score();
        s.p_edge = 0.0;
        s.confidence = 1.0;
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn a_score_without_versions_is_not_traceable_and_is_rejected() {
        let mut s = score();
        s.model_version = "  ".to_string();
        assert_eq!(s.validate(), Err(ScoreError::MissingModelVersion));

        let mut s = score();
        s.briefing_hash = String::new();
        assert_eq!(s.validate(), Err(ScoreError::MissingBriefingHash));
    }

    #[test]
    fn scoring_text_joins_headline_and_first_sentence() {
        assert_eq!(
            request().scoring_text(),
            "Novo Nordisk beats on insulin volumes in Q3\nAdjusted EPS rose 12% year on year."
        );

        let mut r = request();
        r.lead_text = "   ".to_string();
        assert_eq!(
            r.scoring_text(),
            "Novo Nordisk beats on insulin volumes in Q3"
        );
    }

    #[test]
    fn only_a_finished_score_is_a_score() {
        assert!(ScoreOutcome::Scored(score()).is_scored());
        assert!(!ScoreOutcome::Timeout.is_scored());
        assert!(
            !ScoreOutcome::Error {
                reason: "model unavailable".to_string()
            }
            .is_scored()
        );

        assert!(ScoreOutcome::Timeout.score().is_none());
        assert_eq!(
            ScoreOutcome::Timeout.failure_reason(),
            Some("scorer deadline exceeded".to_string())
        );
        assert_eq!(
            ScoreOutcome::Scored(score()).failure_reason(),
            None,
            "a scored outcome has no failure reason"
        );
    }

    #[test]
    fn round_trip_reproduces_the_request() {
        let once = serde_json::to_string(&request()).expect("serialize");
        assert_eq!(
            serde_json::from_str::<ScoreRequest>(&once).expect("parse"),
            request()
        );
    }

    #[test]
    fn score_round_trips_including_its_outcome() {
        let outcome = ScoreOutcome::Scored(score());
        let raw = serde_json::to_string(&outcome).expect("serialize");
        assert_eq!(
            serde_json::from_str::<ScoreOutcome>(&raw).expect("parse"),
            outcome
        );

        let raw = serde_json::to_string(&ScoreOutcome::Timeout).expect("serialize");
        assert_eq!(
            serde_json::from_str::<ScoreOutcome>(&raw).expect("parse"),
            ScoreOutcome::Timeout
        );
    }

    #[test]
    fn clears_needs_both_edge_and_confidence() {
        let s = score();
        assert!(s.clears(0.5, 0.7));
        assert!(!s.clears(0.5, 0.9), "confidence bar is not met");
        assert!(!s.clears(0.9, 0.7), "edge bar is not met");
    }
}
