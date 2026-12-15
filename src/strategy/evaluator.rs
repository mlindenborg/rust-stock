//! Deterministic BUY / NO-BUY evaluation (spec §7, §11 `strategy/evaluator.rs`).
//!
//! The rules are deliberately transparent: every gate is a named, readable
//! threshold and every outcome carries a [`ReasonCode`] plus detail. No ML, no
//! hidden weights, no lookahead — replaying the same inputs replays the same
//! decisions.

use crate::model::{NewsEvent, Position, Quote, RuleDecision};

use super::event_filter::EventFilter;
use super::reason_codes::ReasonCode;

/// Tunable thresholds. Kept as a struct so a calibration sweep (spec §13
/// Phase 2) can vary them without touching the gate logic.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EvaluatorThresholds {
    pub min_abs_sentiment: f64,
    pub max_price_bump_pct: f64,
    pub max_shares: u32,
}

impl Default for EvaluatorThresholds {
    fn default() -> Self {
        Self {
            min_abs_sentiment: 0.5,
            max_price_bump_pct: 3.0,
            max_shares: 100,
        }
    }
}

/// Applies the qualification filter and the scoring gates.
#[derive(Clone, Debug)]
pub struct Evaluator {
    filter: EventFilter,
    thresholds: EvaluatorThresholds,
    /// Configuration version (git describe --tags --dirty) for decision audit trail.
    config_version: String,
}

impl Evaluator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            filter: EventFilter::default(),
            thresholds: EvaluatorThresholds::default(),
            config_version: option_env!("POC_CONFIG_VERSION")
                .unwrap_or("dev")
                .to_string(),
        }
    }

    #[must_use]
    pub fn with_config_version(mut self, version: String) -> Self {
        self.config_version = version;
        self
    }

    #[must_use]
    pub fn with_filter(mut self, filter: EventFilter) -> Self {
        self.filter = filter;
        self
    }

    #[must_use]
    pub fn with_thresholds(mut self, thresholds: EvaluatorThresholds) -> Self {
        self.thresholds = thresholds;
        self
    }

    /// The thresholds this evaluator scores with.
    ///
    /// Exists so a test can assert the values actually reached the gates rather
    /// than trusting that `from_config` did the right thing (SS-52).
    #[must_use]
    pub const fn thresholds(&self) -> EvaluatorThresholds {
        self.thresholds
    }

    /// Build the evaluator from `AppConfig`, so `config/strategy.toml`'s
    /// `[strategy]` section actually reaches the gates (SS-52).
    ///
    /// Before this, `Evaluator::new()` hardcoded [`EvaluatorThresholds::default`]
    /// and [`EventFilter::default`] and nothing ever called `with_thresholds`
    /// with a configured value — the two call sites that do exist both pass
    /// `default()`, so `strategy.toml` had no effect at all and a calibration
    /// sweep meant a rebuild.
    ///
    /// ## The keyword gate is deliberately left off
    ///
    /// `[strategy].keywords` is empty by default, and an empty list means "any
    /// headline qualifies" — which is the behaviour `EventFilter::default()`
    /// already had. Wiring the *other* keyword list would be a behaviour change
    /// this story did not scope: the shipped fixtures' headlines
    /// (`data/fixtures/strategy_replay.jsonl`) do not contain the tokens in
    /// `news_keywords`, so turning that gate on changes which events qualify and
    /// invalidates the documented demo output. `news_keywords` is also
    /// mis-placed in the TOML (nested under `[latency_targets]`), so it never
    /// even deserialized. Both need their own story rather than a silent change
    /// here. The knob exists and works; setting it turns the gate on.
    ///
    /// The values are read once at construction, so a config change needs a new
    /// evaluator. That is deliberate: mid-session threshold changes would make
    /// the decisions of one session incomparable to another, and the
    /// `config_version` on every decision is what makes replay possible.
    #[must_use]
    pub fn from_config(config: &crate::config::AppConfig) -> Self {
        let strategy = &config.strategy;

        Self::new()
            .with_config_version(config.config_version.clone())
            .with_filter(EventFilter::new(
                strategy.min_confidence,
                strategy.min_abs_sentiment,
                strategy.allowed_categories(),
                strategy.keywords.clone(),
            ))
            .with_thresholds(EvaluatorThresholds {
                min_abs_sentiment: strategy.min_abs_sentiment,
                max_price_bump_pct: strategy.max_price_bump_pct,
                max_shares: strategy.max_shares,
            })
    }

    /// Evaluate one news event against current market state.
    ///
    /// Gates, in order:
    /// 1. qualification (see [`EventFilter`])
    /// 2. no add-on to an existing position
    /// 3. don't chase a symbol that already moved past tolerance
    /// 4. otherwise: buy
    #[must_use]
    pub fn evaluate(
        &self,
        news: &NewsEvent,
        quote: Option<&Quote>,
        existing_position: Option<&Position>,
    ) -> RuleDecision {
        if let Some(code) = self.filter.reject_reason(news) {
            let detail = match code {
                ReasonCode::SentimentTooWeak => format!(
                    "sentiment {} score {:.4} below {:.2}",
                    news.sentiment, news.sentiment_score, self.thresholds.min_abs_sentiment
                ),
                ReasonCode::LowConfidence => {
                    format!("confidence {:.2} below floor", news.confidence)
                }
                ReasonCode::CategoryNotTradable => {
                    format!("category {} not tradable during POC", news.category)
                }
                _ => String::new(),
            };
            return RuleDecision::NoBuy {
                reason: code.with_detail(detail),
                config_version: self.config_version.clone(),
            };
        }

        if let Some(pos) = existing_position {
            return RuleDecision::NoBuy {
                reason: ReasonCode::PositionAlreadyOpen.with_detail(format!(
                    "holding {} shares of {}; max 1 position per symbol in POC",
                    pos.quantity, pos.symbol
                )),
                config_version: self.config_version.clone(),
            };
        }

        if let Some(move_pct) = quote.and_then(Quote::ask_move_pct)
            && move_pct > self.thresholds.max_price_bump_pct
        {
            return RuleDecision::NoBuy {
                reason: ReasonCode::PriceSpike.with_detail(format!(
                    "ask already {move_pct:.2}% above previous close; skipping to avoid chase"
                )),
                config_version: self.config_version.clone(),
            };
        }

        RuleDecision::Buy {
            max_shares: self.thresholds.max_shares,
            max_price_bump_pct: self.thresholds.max_price_bump_pct,
            reason: ReasonCode::SignalOk.with_detail(format!(
                "sentiment {} {:.4} on {} for {}",
                news.sentiment, news.sentiment_score, news.category, news.symbol
            )),
            config_version: self.config_version.clone(),
        }
    }
}

impl Default for Evaluator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feeds::market_data::InMemoryQuoteProvider;
    use crate::feeds::news::NewsEventBuilder;
    use crate::model::{NewsCategory, Position};
    use chrono::Utc;

    fn buyable_event() -> NewsEvent {
        NewsEventBuilder::new(
            crate::model::Symbol("NOVO-B"),
            "Apple beats on services revenue",
        )
        .category(NewsCategory::Earnings)
        .sentiment(crate::model::Sentiment::Positive, 0.82)
        .confidence(0.95)
        .build()
    }

    fn held_position() -> Position {
        Position {
            symbol: crate::model::Symbol("NOVO-B"),
            side: crate::model::OrderSide::Buy,
            quantity: 10,
            avg_entry_price: 100.0,
            entry_time: Utc::now(),
            triggered_by: "test".into(),
        }
    }

    #[test]
    fn strong_signal_with_room_to_run_is_a_buy() {
        let decision = Evaluator::new().evaluate(&buyable_event(), None, None);
        assert!(decision.is_buy());
        assert!(decision.reason().starts_with("SIGNAL_OK"));
    }

    #[test]
    fn neutral_event_is_rejected_before_pricing() {
        let flat = NewsEventBuilder::new(crate::model::Symbol("NOVO-B"), "Apple trades flat")
            .category(NewsCategory::Macro)
            .sentiment(crate::model::Sentiment::Neutral, 0.0)
            .confidence(0.9)
            .build();
        let decision = Evaluator::new().evaluate(&flat, None, None);
        assert!(!decision.is_buy());
        assert!(decision.reason().starts_with("SENTIMENT_TOO_WEAK"));
    }

    #[test]
    fn existing_position_blocks_add_ons() {
        let decision = Evaluator::new().evaluate(&buyable_event(), None, Some(&held_position()));
        assert!(!decision.is_buy());
        assert!(decision.reason().starts_with("POSITION_ALREADY_OPEN"));
    }

    #[test]
    fn a_spiked_symbol_is_not_chased() {
        let mut quote = InMemoryQuoteProvider::mock_quote(crate::model::Symbol("NOVO-B"), 200.0);
        quote.previous_close = Some(100.0); // ask is already ~100% higher
        let decision = Evaluator::new().evaluate(&buyable_event(), Some(&quote), None);
        assert!(!decision.is_buy());
        assert!(decision.reason().starts_with("PRICE_SPIKE"));
    }

    #[test]
    fn a_quoted_but_not_spiked_symbol_is_a_buy() {
        let quote = InMemoryQuoteProvider::mock_quote(crate::model::Symbol("NOVO-B"), 200.0);
        let decision = Evaluator::new().evaluate(&buyable_event(), Some(&quote), None);
        assert!(decision.is_buy());
    }
}
