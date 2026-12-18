//! News events flowing from the feeds into the strategy (spec §7).

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Symbol;

/// Direction of the sentiment signal attached to a news event.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Sentiment {
    Positive,
    Negative,
    Neutral,
}

impl Sentiment {
    /// Signed score in `[-1.0, 1.0]` implied by the direction alone.
    #[inline]
    #[must_use]
    pub fn sign(self) -> f64 {
        match self {
            Self::Positive => 1.0,
            Self::Negative => -1.0,
            Self::Neutral => 0.0,
        }
    }
}

impl fmt::Display for Sentiment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Positive => "POSITIVE",
            Self::Negative => "NEGATIVE",
            Self::Neutral => "NEUTRAL",
        };
        f.write_str(s)
    }
}

/// News category, used for event qualification (spec §7).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum NewsCategory {
    Earnings,
    Guidance,
    MergerAcquisition,
    ProductLaunch,
    Regulatory,
    Macro,
    AnalystRating,
    Other,
}

impl fmt::Display for NewsCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Earnings => "EARNINGS",
            Self::Guidance => "GUIDANCE",
            Self::MergerAcquisition => "MERGER_ACQUISITION",
            Self::ProductLaunch => "PRODUCT_LAUNCH",
            Self::Regulatory => "REGULATORY",
            Self::Macro => "MACRO",
            Self::AnalystRating => "ANALYST_RATING",
            Self::Other => "OTHER",
        };
        f.write_str(s)
    }
}

/// A single parsed news event captured from a feed.
///
/// `sentiment_score` is the signed strength (`-1.0 .. 1.0`); `confidence` is how
/// much we trust the extraction (`0.0 .. 1.0`). Both are provider-supplied and
/// are treated as inputs, never recomputed, so the POC stays deterministic.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewsEvent {
    pub id: Uuid,
    pub symbol: Symbol,
    pub published_at: DateTime<Utc>,
    pub source: String,
    pub headline: String,
    pub body_summary: String,
    pub sentiment: Sentiment,
    pub sentiment_score: f64,
    pub category: NewsCategory,
    pub confidence: f64,
    /// Whether this event was injected through the sandbox (SS-40).
    ///
    /// **The default is `false`, and that default is the safety property.** Every
    /// surface that consumes training data, KPI numbers or promotion evidence
    /// reads this to exclude synthetic rows, so an event that does not carry the
    /// tag — including every fixture and every real feed payload — is real by
    /// default. A tag that defaulted to true would exclude the training corpus.
    ///
    /// `#[serde(default)]` so a JSON fixture written before SS-40 still loads:
    /// an older file has no such field, and the only honest reading of an
    /// absent field is "not synthetic".
    #[serde(default)]
    pub synthetic: bool,
}

impl NewsEvent {
    /// Whether the event is worth spending rule-evaluation time on.
    ///
    /// Deliberately conservative: only directional, reasonably confident events
    /// pass, so the evaluator never runs on noise.
    #[inline]
    #[must_use]
    pub fn is_high_signal(&self) -> bool {
        matches!(self.sentiment, Sentiment::Positive | Sentiment::Negative)
            && self.confidence >= 0.7
            && self.sentiment_score.abs() >= 0.1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sentiment: Sentiment, score: f64, confidence: f64) -> NewsEvent {
        NewsEvent {
            id: Uuid::nil(),
            symbol: Symbol("NOVO-B"),
            published_at: Utc::now(),
            source: "replay".into(),
            headline: "h".into(),
            body_summary: String::new(),
            sentiment,
            sentiment_score: score,
            category: NewsCategory::Earnings,
            confidence,
            synthetic: false,
        }
    }

    #[test]
    fn high_signal_requires_direction_confidence_and_score() {
        assert!(event(Sentiment::Positive, 0.8, 0.9).is_high_signal());
        assert!(!event(Sentiment::Neutral, 0.0, 0.99).is_high_signal());
        assert!(!event(Sentiment::Positive, 0.8, 0.4).is_high_signal());
        assert!(!event(Sentiment::Positive, 0.05, 0.9).is_high_signal());
    }

    #[test]
    fn categories_and_sentiment_render_stably_for_audit_logs() {
        assert_eq!(Sentiment::Negative.to_string(), "NEGATIVE");
        assert_eq!(
            NewsCategory::MergerAcquisition.to_string(),
            "MERGER_ACQUISITION"
        );
        assert_eq!(Sentiment::Negative.sign(), -1.0);
    }
}
