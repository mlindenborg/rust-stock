//! Event qualification (spec §7, §11 `strategy/event_filter.rs`).
//!
//! The first gate: an event that does not qualify never reaches the evaluator,
//! so the expensive stages stay cheap. Qualification is intentionally cheap and
//! pure — no I/O, no allocation on the accept path.

use crate::model::{NewsCategory, NewsEvent, Sentiment};

use super::reason_codes::ReasonCode;

/// Cheap, pure pre-evaluation gate.
#[derive(Clone, Debug, PartialEq)]
pub struct EventFilter {
    min_confidence: f64,
    min_abs_sentiment: f64,
    allowed_categories: Vec<NewsCategory>,
    keywords: Vec<String>,
}

impl EventFilter {
    #[must_use]
    pub fn new(
        min_confidence: f64,
        min_abs_sentiment: f64,
        allowed_categories: Vec<NewsCategory>,
        keywords: Vec<String>,
    ) -> Self {
        Self {
            min_confidence,
            min_abs_sentiment,
            allowed_categories,
            keywords: keywords.iter().map(|k| k.to_ascii_lowercase()).collect(),
        }
    }

    /// The reason the event must be dropped, or `None` if it qualifies.
    #[must_use]
    pub fn reject_reason(&self, news: &NewsEvent) -> Option<ReasonCode> {
        if !matches!(news.sentiment, Sentiment::Positive | Sentiment::Negative) {
            return Some(ReasonCode::SentimentTooWeak);
        }
        if news.sentiment_score.abs() < self.min_abs_sentiment {
            return Some(ReasonCode::SentimentTooWeak);
        }
        if news.confidence < self.min_confidence {
            return Some(ReasonCode::LowConfidence);
        }
        if !self.allowed_categories.contains(&news.category) {
            return Some(ReasonCode::CategoryNotTradable);
        }
        if !self.keywords.is_empty() && !self.matches_any_keyword(news) {
            return Some(ReasonCode::KeywordMissing);
        }
        None
    }

    #[must_use]
    pub fn accepts(&self, news: &NewsEvent) -> bool {
        self.reject_reason(news).is_none()
    }

    fn matches_any_keyword(&self, news: &NewsEvent) -> bool {
        let haystack = news.headline.to_ascii_lowercase();
        self.keywords.iter().any(|kw| haystack.contains(kw))
    }
}

impl Default for EventFilter {
    /// Mirrors `config/strategy.toml`: confident, directional, headline-worthy.
    fn default() -> Self {
        Self::new(
            0.7,
            0.5,
            vec![
                NewsCategory::Earnings,
                NewsCategory::Guidance,
                NewsCategory::MergerAcquisition,
                NewsCategory::Regulatory,
            ],
            vec![],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::Symbol;

    fn event(category: NewsCategory, score: f64, confidence: f64) -> NewsEvent {
        NewsEventBuilder::new(Symbol("NOVO-B"), "Apple reports quarterly earnings")
            .category(category)
            .sentiment(Sentiment::Positive, score)
            .confidence(confidence)
            .build()
    }

    #[test]
    fn accepts_a_strong_directional_event() {
        let filter = EventFilter::default();
        assert!(filter.accepts(&event(NewsCategory::Earnings, 0.8, 0.95)));
    }

    #[test]
    fn rejects_on_each_gate_independently() {
        let filter = EventFilter::default();
        assert_eq!(
            filter.reject_reason(&event(NewsCategory::Earnings, 0.8, 0.95)),
            None,
            "baseline must pass"
        );
        assert_eq!(
            filter.reject_reason(
                &NewsEventBuilder::new(Symbol("NOVO-B"), "h")
                    .sentiment(Sentiment::Neutral, 0.0)
                    .confidence(0.99)
                    .build()
            ),
            Some(ReasonCode::SentimentTooWeak)
        );
        assert_eq!(
            filter.reject_reason(&event(NewsCategory::Earnings, 0.1, 0.95)),
            Some(ReasonCode::SentimentTooWeak)
        );
        assert_eq!(
            filter.reject_reason(&event(NewsCategory::Earnings, 0.8, 0.2)),
            Some(ReasonCode::LowConfidence)
        );
        assert_eq!(
            filter.reject_reason(&event(NewsCategory::Macro, 0.8, 0.95)),
            Some(ReasonCode::CategoryNotTradable)
        );
    }

    #[test]
    fn keyword_gate_only_applies_when_keywords_are_configured() {
        let open = EventFilter::new(0.7, 0.5, vec![NewsCategory::Earnings], vec![]);
        assert!(open.accepts(&event(NewsCategory::Earnings, 0.8, 0.95)));

        let closed = EventFilter::new(
            0.7,
            0.5,
            vec![NewsCategory::Earnings],
            vec!["downgrade".into()],
        );
        assert_eq!(
            closed.reject_reason(&event(NewsCategory::Earnings, 0.8, 0.95)),
            Some(ReasonCode::KeywordMissing)
        );
    }
}
