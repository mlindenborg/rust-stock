//! Stable reason codes (spec §11 `strategy/reason_codes.rs`).
//!
//! Every BUY and NO-BUY decision is written to the audit store with one of these
//! codes plus free-form detail. The codes are part of the wire/storage contract:
//! renaming one means a migration, so they are intentionally coarse and the
//! detail string carries the nuance.

use std::fmt;

/// Why the evaluator did or did not act on an event.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReasonCode {
    SignalOk,
    SentimentTooWeak,
    LowConfidence,
    CategoryNotTradable,
    KeywordMissing,
    PositionAlreadyOpen,
    PriceSpike,
    SpreadTooWide,
    QuoteStale,
    QuoteMissing,
    RiskLimitExceeded,
    CircuitOpen,
    BrokerRejected,
    UnknownSymbol,
    InstrumentExcluded,
    /// The scoring stage could not answer within the event's deadline (SS-25).
    ScorerTimeout,
    /// The scoring backend returned an error rather than a score (SS-25).
    ScorerError,
    /// The briefing for this instrument is older than `max_briefing_age_hours`
    /// (SS-69 / D4). Trading on stale data is fail-closed.
    BriefingStale,
    /// No briefing exists for this instrument at all (SS-69 / D4).
    BriefingMissing,
    /// The event is older than the configured age budget (SS-69 / SS-34).
    /// Trading on stale data is fail-closed.
    ScorerStale,
}

impl ReasonCode {
    /// The stable machine-readable code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SignalOk => "SIGNAL_OK",
            Self::SentimentTooWeak => "SENTIMENT_TOO_WEAK",
            Self::LowConfidence => "LOW_CONFIDENCE",
            Self::CategoryNotTradable => "CATEGORY_NOT_TRADABLE",
            Self::KeywordMissing => "KEYWORD_MISSING",
            Self::PositionAlreadyOpen => "POSITION_ALREADY_OPEN",
            Self::PriceSpike => "PRICE_SPIKE",
            Self::SpreadTooWide => "SPREAD_TOO_WIDE",
            Self::QuoteStale => "QUOTE_STALE",
            Self::QuoteMissing => "QUOTE_MISSING",
            Self::RiskLimitExceeded => "RISK_LIMIT_EXCEEDED",
            Self::CircuitOpen => "CIRCUIT_OPEN",
            Self::BrokerRejected => "BROKER_REJECTED",
            Self::UnknownSymbol => "UNKNOWN_SYMBOL",
            Self::InstrumentExcluded => "INSTRUMENT_EXCLUDED",
            Self::ScorerTimeout => "SCORER_TIMEOUT",
            Self::ScorerError => "SCORER_ERROR",
            Self::BriefingStale => "BRIEFING_STALE",
            Self::BriefingMissing => "BRIEFING_MISSING",
            Self::ScorerStale => "SCORER_STALE",
        }
    }

    /// Audit-string form: `CODE: detail`.
    #[must_use]
    pub fn with_detail(self, detail: impl fmt::Display) -> String {
        format!("{}: {detail}", self.as_str())
    }
}

impl fmt::Display for ReasonCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable_and_prefixed() {
        assert_eq!(
            ReasonCode::PositionAlreadyOpen.as_str(),
            "POSITION_ALREADY_OPEN"
        );
        assert_eq!(
            ReasonCode::PriceSpike.with_detail("ask 3.1% above close"),
            "PRICE_SPIKE: ask 3.1% above close"
        );
    }

    #[test]
    fn display_matches_as_str() {
        for code in [
            ReasonCode::SignalOk,
            ReasonCode::SentimentTooWeak,
            ReasonCode::LowConfidence,
            ReasonCode::CategoryNotTradable,
            ReasonCode::KeywordMissing,
            ReasonCode::PositionAlreadyOpen,
            ReasonCode::PriceSpike,
            ReasonCode::SpreadTooWide,
            ReasonCode::QuoteStale,
            ReasonCode::QuoteMissing,
            ReasonCode::RiskLimitExceeded,
            ReasonCode::CircuitOpen,
            ReasonCode::BrokerRejected,
            ReasonCode::UnknownSymbol,
            ReasonCode::InstrumentExcluded,
            ReasonCode::ScorerTimeout,
            ReasonCode::ScorerError,
            ReasonCode::BriefingStale,
            ReasonCode::BriefingMissing,
            ReasonCode::ScorerStale,
        ] {
            assert_eq!(code.to_string(), code.as_str());
        }
    }
}
