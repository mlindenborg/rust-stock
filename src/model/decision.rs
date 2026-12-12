//! The decision output of the rule engine (spec §7).
//!
//! Note the absence of `Eq`: `RuleDecision` carries `f64` slippage tolerances,
//! and `f64` is not `Eq`. Clippy is run with `-D warnings`, so an accidental
//! `Eq` here fails the build rather than silently mis-comparing floats.

use serde::{Deserialize, Serialize};

/// What the evaluator decided to do about a news event.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum RuleDecision {
    Buy {
        max_shares: u32,
        max_price_bump_pct: f64,
        reason: String,
    },
    NoBuy {
        reason: String,
    },
}

impl RuleDecision {
    #[inline]
    #[must_use]
    pub fn is_buy(&self) -> bool {
        matches!(self, Self::Buy { .. })
    }

    /// Stable machine-readable reason text for the audit log (migrations/001).
    #[inline]
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Buy { reason, .. } | Self::NoBuy { reason } => reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buy_and_no_buy_expose_their_reason() {
        let buy = RuleDecision::Buy {
            max_shares: 10,
            max_price_bump_pct: 0.5,
            reason: "SIGNAL_OK".into(),
        };
        assert!(buy.is_buy());
        assert_eq!(buy.reason(), "SIGNAL_OK");

        let no_buy = RuleDecision::NoBuy {
            reason: "SENTIMENT_TOO_WEAK".into(),
        };
        assert!(!no_buy.is_buy());
        assert_eq!(no_buy.reason(), "SENTIMENT_TOO_WEAK");
    }
}
