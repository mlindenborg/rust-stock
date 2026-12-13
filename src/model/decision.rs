//! The decision output of the rule engine (spec §7).
//!
//! Note the absence of `Eq`: `RuleDecision` carries `f64` slippage tolerances,
//! and `f64` is not `Eq`. Clippy is run with `-D warnings`, so an accidental
//! `Eq` here fails the build rather than silently mis-comparing floats.
//!
//! Every decision carries the `config_version` that was active when it was made,
//! enabling full replay reproducibility (spec §7).

use serde::{Deserialize, Serialize};

/// What the evaluator decided to do about a news event.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub enum RuleDecision {
    Buy {
        max_shares: u32,
        max_price_bump_pct: f64,
        reason: String,
        /// Configuration version that produced this decision (git describe --tags --dirty).
        config_version: String,
    },
    NoBuy {
        reason: String,
        /// Configuration version that produced this decision (git describe --tags --dirty).
        config_version: String,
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
            Self::Buy { reason, .. } | Self::NoBuy { reason, .. } => reason,
        }
    }

    /// Configuration version that produced this decision.
    #[inline]
    #[must_use]
    pub fn config_version(&self) -> &str {
        match self {
            Self::Buy { config_version, .. } | Self::NoBuy { config_version, .. } => config_version,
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
            config_version: "test-v1".into(),
        };
        assert!(buy.is_buy());
        assert_eq!(buy.reason(), "SIGNAL_OK");
        assert_eq!(buy.config_version(), "test-v1");

        let no_buy = RuleDecision::NoBuy {
            reason: "SENTIMENT_TOO_WEAK".into(),
            config_version: "test-v1".into(),
        };
        assert!(!no_buy.is_buy());
        assert_eq!(no_buy.reason(), "SENTIMENT_TOO_WEAK");
        assert_eq!(no_buy.config_version(), "test-v1");
    }
}
