//! One-switch rollback (addendum 2 section 2.10 point 4, story SS-35 / ticket L11).
//!
//! Section 2.10 requires that one config switch returns to the rules backend,
//! and that the circuit breaker does it automatically on degradation. Both are
//! here, and both are enforced by the type rather than by a runbook.
//!
//! ## The invariant that makes the switch safe
//!
//! Rollback is always available and never gated. Promotion is always gated.
//! [`BackendSelection`] therefore cannot represent a state where a rollback is
//! pending, blocked or conditional: the only thing it can do is go back to
//! rules, and going forward again requires a fresh promotion record.
//!
//! That asymmetry is deliberate. A system where rollback needs the same
//! approval as promotion is a system where nobody rolls back during an
//! incident, because the person on call does not have time to convene a gate.

use serde::{Deserialize, Serialize};

/// Which backend is live.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiveBackend {
    /// The deterministic gates. Always available, and where rollback lands.
    Rules,
    /// A promoted candidate, named.
    Promoted {
        /// The model version that was promoted through the gate.
        version: String,
    },
}

impl LiveBackend {
    /// Whether the live backend is the rules fallback.
    #[must_use]
    pub fn is_rules(&self) -> bool {
        matches!(self, Self::Rules)
    }

    /// The version string to record in audit, for either variant.
    #[must_use]
    pub fn version(&self) -> String {
        match self {
            Self::Rules => "rules".to_string(),
            Self::Promoted { version } => version.clone(),
        }
    }
}

/// What a rollback did, so the action is auditable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackEntry {
    /// The version that was live before the rollback.
    pub from: String,
    /// The version that is live after it. Always `rules`.
    pub to: String,
    /// Why, when the rollback was not manual.
    pub reason: String,
    /// Whether a human asked for it or the breaker did.
    pub automatic: bool,
}
/// The live backend, and the switch that changes it.
///
/// Resolved from config plus a promotion record. `config_backend` is the single
/// switch an operator touches: naming `rules` rolls back immediately, and
/// naming a learned backend is only honoured when a promotion record exists for
/// it - so a config edit cannot promote anything on its own.
#[derive(Clone, Debug, PartialEq)]
pub struct BackendSelection {
    live: LiveBackend,
    /// What config asked for, kept so an ignored request can be reported.
    requested: String,
    history: Vec<RollbackEntry>,
}

impl BackendSelection {
    /// Resolve the live backend from config and the promotion record.
    ///
    /// A config naming a learned backend with no promotion record falls back to
    /// rules rather than starting on a backend nobody gated.
    #[must_use]
    pub fn resolve(config_backend: &str, promoted_version: Option<&str>) -> Self {
        let live = if config_backend == "rules" {
            LiveBackend::Rules
        } else {
            match promoted_version {
                Some(version) => LiveBackend::Promoted {
                    version: version.to_string(),
                },
                None => LiveBackend::Rules,
            }
        };

        Self {
            live,
            requested: config_backend.to_string(),
            history: Vec::new(),
        }
    }

    /// The live backend.
    #[must_use]
    pub const fn live(&self) -> &LiveBackend {
        &self.live
    }

    /// Why config asked for a learned backend and got rules, when it did.
    ///
    /// A config naming a backend that was never promoted must be reported at
    /// startup, not silently honoured as a promotion: the operator asked for
    /// something, and the answer they got is not it.
    #[must_use]
    pub fn fallback_reason(&self) -> Option<String> {
        if self.live.is_rules() && self.requested != "rules" {
            return Some(format!(
                "config asked for the '{}' backend but no promotion record exists; running on rules",
                self.requested
            ));
        }
        None
    }

    /// Roll back to rules. Always available; never gated.
    ///
    /// Returns the recorded entry, or `None` when already on rules - rolling
    /// back twice is not an event worth logging, and a log full of no-op
    /// rollbacks is a log that hides the real one.
    pub fn rollback(&mut self, reason: &str) -> Option<RollbackEntry> {
        self.rollback_inner(reason, false)
    }

    /// The breaker's rollback: the same switch, marked automatic.
    pub fn rollback_on_degradation(&mut self, reason: &str) -> Option<RollbackEntry> {
        self.rollback_inner(reason, true)
    }

    fn rollback_inner(&mut self, reason: &str, automatic: bool) -> Option<RollbackEntry> {
        if self.live.is_rules() {
            return None;
        }

        let entry = RollbackEntry {
            from: self.live.version(),
            to: LiveBackend::Rules.version(),
            reason: reason.to_string(),
            automatic,
        };
        self.live = LiveBackend::Rules;
        self.history.push(entry.clone());
        Some(entry)
    }

    /// Every rollback that has happened, in order.
    #[must_use]
    pub fn history(&self) -> &[RollbackEntry] {
        &self.history
    }
}
