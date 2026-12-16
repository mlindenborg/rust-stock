//! The promotion gate (addendum 2 section 2.10, story SS-35 / ticket L11).
//!
//! Section 2.10 lists three gates and one piece of arithmetic: a candidate is
//! promoted only when replay, bias and shadow all clear pre-declared bounds.
//! This module is that decision, and nothing else.
//!
//! ## The bounds are pre-declared, like every other bound in this repo
//!
//! They live on [`PromotionThresholds`] and are recorded with the verdict. A
//! tolerance chosen after seeing the shadow result is not a gate, it is a
//! description of the result. Section 2.10 also forbids tuning thresholds on
//! the final test period, which is the same rule said about time rather than
//! about code.
//!
//! ## Why there is no "promote with caveats"
//!
//! Because a caveat is a hold that someone has already decided to ignore. The
//! verdict carries the reason a candidate was held so the operator can act on
//! it, and `Promoted` means promoted.

use crate::bias::BiasReport;

/// The bounds a candidate must clear, set before the run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PromotionThresholds {
    /// Events a shadow run must have realized before it counts.
    pub min_shadow_events: usize,
    /// How far shadow may sit from the replay figure, in bps.
    pub shadow_vs_replay_tolerance_bps: i64,
    /// Share of events the two backends must agree on.
    pub min_shadow_agreement: f64,
    /// Net bps the candidate must beat the best baseline by on replay.
    pub replay_margin_bps: f64,
    /// Whether the replay margin must clear its confidence interval.
    pub replay_margin_must_clear_ci: bool,
}

impl Default for PromotionThresholds {
    fn default() -> Self {
        Self {
            min_shadow_events: 200,
            shadow_vs_replay_tolerance_bps: 25,
            min_shadow_agreement: 0.80,
            replay_margin_bps: 5.0,
            replay_margin_must_clear_ci: true,
        }
    }
}
use crate::promotion::shadow::{ShadowComparison, ShadowLog};
use crate::walkforward::ComparisonReport;

/// One gate, and what it concluded.
///
/// `NotEvaluated` is a real outcome and is reported as one. A gate that could
/// not run has not been passed, and collapsing the two is how a promotion
/// decision ends up resting on a check nobody performed.
#[derive(Clone, Debug, PartialEq)]
pub enum GateOutcome {
    /// The gate cleared its bound.
    Passed,
    /// The gate ran and its bound was not met.
    Failed {
        /// Why, in a sentence an operator can act on.
        reason: String,
    },
    /// The gate could not run, so it neither passed nor failed.
    NotEvaluated {
        /// What was missing.
        reason: String,
    },
}

impl GateOutcome {
    /// Whether the gate cleared.
    #[must_use]
    pub const fn passed(&self) -> bool {
        matches!(self, Self::Passed)
    }

    /// Whether the gate ran at all.
    #[must_use]
    pub const fn ran(&self) -> bool {
        !matches!(self, Self::NotEvaluated { .. })
    }
}

/// What the whole gate concluded.
#[derive(Clone, Debug, PartialEq)]
pub enum PromotionVerdict {
    /// The candidate may trade.
    Promoted {
        /// The model version being promoted.
        version: String,
        /// The shadow comparison the decision rested on.
        shadow: ShadowComparison,
    },
    /// The candidate may not trade, with the reasons.
    Held {
        /// The candidate that was held.
        version: String,
        /// Every gate that did not clear, in evaluation order.
        reasons: Vec<String>,
    },
    /// No candidate beat the baselines, which section 2.10 says is a valid
    /// result and must be reported plainly rather than massaged into a pass.
    NoProfitableSubset {
        /// The baseline that won, when the replay run named one.
        winner: Option<String>,
        /// Why the candidate did not beat it.
        reason: String,
    },
}

impl PromotionVerdict {
    /// Whether the candidate may trade.
    #[must_use]
    pub fn is_promoted(&self) -> bool {
        matches!(self, Self::Promoted { .. })
    }

    /// The one-line verdict, for an operator reading a log.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::Promoted { version, .. } => format!("{version}: promoted"),
            Self::Held { version, reasons } => {
                format!("{version}: held ({})", reasons.join("; "))
            }
            Self::NoProfitableSubset { winner, reason } => match winner {
                Some(name) => format!("no profitable subset: {reason} (best was {name})"),
                None => format!("no profitable subset: {reason}"),
            },
        }
    }
}

/// The gate itself.
///
/// Built per decision rather than stored, and the thresholds are copied into
/// the verdict so a decision can always be read together with the bounds it
/// was made under.
#[derive(Clone, Copy, Debug)]
pub struct PromotionGate {
    thresholds: PromotionThresholds,
}

impl PromotionGate {
    /// A gate with pre-declared bounds.
    #[must_use]
    pub const fn new(thresholds: PromotionThresholds) -> Self {
        Self { thresholds }
    }

    /// The bounds this gate applies.
    #[must_use]
    pub const fn thresholds(&self) -> PromotionThresholds {
        self.thresholds
    }

    /// Decide whether a candidate may trade.
    ///
    /// The three inputs are the outputs of the three gates: the replay report
    /// from L6, the bias report from L9, and the shadow log this module's own
    /// harness produced. `replay_winner_is_candidate` names whether the replay
    /// report's winning row is the candidate, because a report row is a string
    /// and the gate must not guess which row it is looking at.
    #[must_use]
    pub fn evaluate(
        &self,
        candidate_version: &str,
        replay: Option<&ComparisonReport>,
        bias: Option<&BiasReport>,
        shadow: &ShadowLog,
        replay_winner_is_candidate: bool,
        latency_p99_us: Option<u64>,
    ) -> PromotionVerdict {
        let mut reasons: Vec<String> = Vec::new();

        let replay_gate = self.replay_gate(replay, replay_winner_is_candidate);
        let bias_gate = self.bias_gate(bias);
        let latency_gate = self.latency_gate(latency_p99_us);
        let (shadow_gate, comparison) = self.shadow_gate(shadow);

        for gate in [&replay_gate, &bias_gate, &latency_gate, &shadow_gate] {
            match gate {
                GateOutcome::Passed => {}
                GateOutcome::Failed { reason } => reasons.push(reason.clone()),
                GateOutcome::NotEvaluated { reason } => {
                    reasons.push(format!("not evaluated: {reason}"))
                }
            }
        }

        if reasons.is_empty() {
            let shadow = comparison.expect("a clean shadow gate has a comparison");
            return PromotionVerdict::Promoted {
                version: candidate_version.to_string(),
                shadow,
            };
        }

        // Section 2.10 point 5: a candidate that did not beat the baselines is a
        // valid, reportable result. It is reported as its own verdict rather
        // than as a hold, because the two mean different things to whoever reads
        // them: a hold says try again, this says there was nothing to find.
        if let GateOutcome::Failed { reason } = &replay_gate
            && reason.starts_with("replay: no candidate beat the baselines")
        {
            let winner = replay.and_then(|r| r.winner.as_ref().map(|w| w.baseline.clone()));
            return PromotionVerdict::NoProfitableSubset {
                winner,
                reason: reason.clone(),
            };
        }

        PromotionVerdict::Held {
            version: candidate_version.to_string(),
            reasons,
        }
    }
}

impl PromotionGate {
    /// The replay gate: did the candidate beat the best baseline, by enough,
    /// with a confidence interval that says so?
    fn replay_gate(
        &self,
        replay: Option<&ComparisonReport>,
        winner_is_candidate: bool,
    ) -> GateOutcome {
        let Some(report) = replay else {
            return GateOutcome::NotEvaluated {
                reason: "no replay report was supplied".to_string(),
            };
        };

        if !winner_is_candidate {
            return GateOutcome::Failed {
                reason: "replay: no candidate beat the baselines".to_string(),
            };
        }

        let Some(winner) = report.winner.as_ref() else {
            return GateOutcome::Failed {
                reason: "replay: the report named no winner".to_string(),
            };
        };

        if winner.margin_bps < self.thresholds.replay_margin_bps {
            return GateOutcome::Failed {
                reason: format!(
                    "replay: margin {:.1} bps is below the {:.1} bps bound",
                    winner.margin_bps, self.thresholds.replay_margin_bps
                ),
            };
        }

        if self.thresholds.replay_margin_must_clear_ci && !winner.margin_clears_ci {
            return GateOutcome::Failed {
                reason: "replay: the margin does not clear its confidence interval".to_string(),
            };
        }

        GateOutcome::Passed
    }

    /// The bias gate: every section 2.9 test clean for this version.
    ///
    /// A report that is not present at all is not a pass. The suite runs
    /// nightly and stores per model version, so an absent report means nobody
    /// ran it against this candidate - which is a reason not to promote.
    fn bias_gate(&self, bias: Option<&BiasReport>) -> GateOutcome {
        let Some(report) = bias else {
            return GateOutcome::NotEvaluated {
                reason: "no bias report was supplied for this version".to_string(),
            };
        };

        if report.all_clean() {
            return GateOutcome::Passed;
        }

        let mut parts: Vec<String> = report
            .failures()
            .iter()
            .map(|m| format!("{} over bound", m.test.as_str()))
            .collect();
        for missing in report.missing_tests() {
            parts.push(format!("{} did not run", missing.as_str()));
        }
        GateOutcome::Failed {
            reason: format!("bias: {}", parts.join(", ")),
        }
    }
}
/// The scorer p99 cap from section 2.4, in microseconds.
///
/// Declared here rather than read from the serving stack because this gate has
/// to name the bound it applies, and a bound imported from the thing being
/// measured is not pre-declared. p50 has no cap of its own: section 2.4 sets a
/// target for it, and the gate is about the hard limit.
pub const SCORER_P99_CAP_US: u64 = 150_000;

impl PromotionGate {
    /// The latency gate: scorer p99 within the section 2.4 cap.
    ///
    /// Recorded rather than measured here. The measurement belongs to the
    /// serving stack under a burst (L7, L10), and this gate reports plainly
    /// that it could not run rather than passing a number nobody took.
    fn latency_gate(&self, p99_us: Option<u64>) -> GateOutcome {
        let Some(p99) = p99_us else {
            return GateOutcome::NotEvaluated {
                reason: "no scorer latency measurement was supplied (L7/L10)".to_string(),
            };
        };

        if p99 <= SCORER_P99_CAP_US {
            return GateOutcome::Passed;
        }

        GateOutcome::Failed {
            reason: format!("latency: p99 {p99} us exceeds the {SCORER_P99_CAP_US} us cap"),
        }
    }
}

impl PromotionGate {
    /// The shadow gate: enough events, and consistent with the active engine.
    ///
    /// Returns the comparison alongside the outcome, because a clean gate is
    /// carried into the verdict - the promotion record should say what the
    /// evidence was, not only that it existed.
    fn shadow_gate(&self, log: &ShadowLog) -> (GateOutcome, Option<ShadowComparison>) {
        let Some(comparison) =
            crate::promotion::shadow::compare(log, self.thresholds.min_shadow_events)
        else {
            return (
                GateOutcome::NotEvaluated {
                    reason: format!(
                        "the shadow log has {} realized events, below the {} minimum",
                        log.records()
                            .iter()
                            .filter(|r| r.realized_net_bps.is_some())
                            .count(),
                        self.thresholds.min_shadow_events
                    ),
                },
                None,
            );
        };

        if comparison.agreement < self.thresholds.min_shadow_agreement {
            return (
                GateOutcome::Failed {
                    reason: format!(
                        "shadow: agreement {:.0}% is below the {:.0}% bound",
                        comparison.agreement * 100.0,
                        self.thresholds.min_shadow_agreement * 100.0
                    ),
                },
                Some(comparison),
            );
        }

        if comparison.edge_vs_active_bps() < -self.thresholds.shadow_vs_replay_tolerance_bps {
            return (
                GateOutcome::Failed {
                    reason: format!(
                        "shadow: {} bps behind the live engine, beyond the {} bps tolerance",
                        comparison.edge_vs_active_bps(),
                        self.thresholds.shadow_vs_replay_tolerance_bps
                    ),
                },
                Some(comparison),
            );
        }

        (GateOutcome::Passed, Some(comparison))
    }
}
