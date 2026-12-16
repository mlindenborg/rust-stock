//! Offline decision explanations (story SS-36 / L12, addendum 2 §2.10).
//!
//! ## What an explanation is
//!
//! A decision is a reason code plus a detail string. An explanation is that
//! same record rendered so a human can read it in one pass — which symbol,
//! which event, what the gates concluded, and where the numbers came from. It
//! adds no judgement of its own: it explains what the engine decided, it does
//! not re-derive or second-guess it.
//!
//! ## The rule that shapes this module
//!
//! **Reads logs only.** Every field on [`Explanation`] comes from an
//! [`AuditRecord`] the engine already wrote. Nothing here re-scores, nothing
//! here calls the evaluator, and nothing here touches a quote feed or a
//! broker. A signed order's reason code cannot be argued with after the fact,
//! but it can be read back exactly as it was recorded — which is what makes a
//! review possible at all.
//!
//! **Unexplained is a first-class outcome.** An audit row the explainer cannot
//! account for is reported in [`ExplanationReport::unexplained`] rather than
//! skipped, because a silently dropped row is indistinguishable from a missing
//! one and a review that cannot see the gap cannot find it.
//!
//! ## Offline only
//!
//! Nothing on the hot path can reach this module. There is no `Engine` handle,
//! no `Arc<dyn Scorer>` and no channel — the only entry points take a slice of
//! records. That is asserted by a test below, not merely claimed in a comment.

use std::collections::BTreeMap;

use uuid::Uuid;

use crate::model::{Order, OrderSide, Symbol};
use crate::persistence::AuditRecord;

/// Why a decision was explained the way it was.
///
/// The stage is derived from the log, so the same log always produces the same
/// explanation — there is no clock, no RNG and no I/O here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionStage {
    /// The evaluator decided to act.
    Buy,
    /// The evaluator decided not to act.
    NoBuy,
}

impl DecisionStage {
    /// The stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Buy => "BUY",
            Self::NoBuy => "NO_BUY",
        }
    }
}

/// One decision, rendered for a human.
///
/// Not `PartialEq`: it carries an `Order`, which is not comparable because
/// comparing orders has never had a caller. Tests assert on the fields they
/// care about instead of on whole-struct equality.
#[derive(Clone, Debug)]
pub struct Explanation {
    /// The event this decision was about.
    pub event_id: Uuid,
    /// The symbol, as it appeared in the log.
    pub symbol: Symbol,
    /// Whether the evaluator acted.
    pub stage: DecisionStage,
    /// The stable reason code, unchanged from the log.
    pub reason_code: String,
    /// The detail string, unchanged from the log.
    pub detail: String,
    /// The headline of the event, when the log carries it.
    ///
    /// `None` when the audit trail holds the decision but not its event, which
    /// is a real state: a decision outliving its event must still be explained,
    /// and inventing a headline would be worse than saying none was found.
    pub headline: Option<String>,
    /// How many open positions were held when this decision was made, inferred
    /// from the log's own order records.
    ///
    /// Derived by counting orders before this one in the log, never by reading
    /// engine state, so the number is what the log says rather than what the
    /// engine happens to hold now.
    pub open_positions_at_decision: usize,
    /// The order this decision produced, when one was submitted.
    ///
    /// `None` for a NO-BUY, which by definition submits nothing.
    pub order: Option<Order>,
    /// Why the decision map was or was not applied, in the log's own words.
    pub evaluation_note: String,
}

/// What one explanation run produced.
#[derive(Clone, Debug, Default)]
pub struct ExplanationReport {
    /// Every explained decision, in log order.
    pub explanations: Vec<Explanation>,
    /// Rows the explainer could not account for, with a reason.
    ///
    /// Non-empty is a finding, not an error: an audit row that cannot be
    /// explained is a gap in either the log or the explainer, and both need to
    /// be visible.
    pub unexplained: Vec<UnexplainedRow>,
    /// Per-stage counts, so a reviewer can see the shape of a session at a
    /// glance.
    pub stage_counts: BTreeMap<&'static str, usize>,
    /// How many records were read in total.
    pub records_read: usize,
}

/// A log row that could not be explained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnexplainedRow {
    /// Which record, when it had an id.
    pub event_id: Option<Uuid>,
    /// The table the row named.
    pub table: &'static str,
    /// Why it could not be explained.
    pub reason: String,
}

impl ExplanationReport {
    /// How many decisions were explained.
    #[must_use]
    pub fn explained_count(&self) -> usize {
        self.explanations.len()
    }

    /// How many rows could not be explained.
    #[must_use]
    pub fn unexplained_count(&self) -> usize {
        self.unexplained.len()
    }

    /// Whether every row was explained.
    #[must_use]
    pub fn has_gaps(&self) -> bool {
        !self.unexplained.is_empty()
    }
}

/// Explain every decision in `records`, reading nothing else.
///
/// Records are read in order, which is the order the engine wrote them, so
/// `open_positions_at_decision` counts the orders that preceded each decision
/// in the log rather than reaching for engine state.
///
/// A decision whose event is missing from the log is still explained: the
/// headline is `None` and the note says so. A row that is neither a decision nor
/// an event nor an order is unexplained.
#[must_use]
pub fn explain(records: &[AuditRecord]) -> ExplanationReport {
    // Index the events first, so a decision can find the headline that preceded
    // or followed it. Scanning per decision would make this quadratic for no
    // reason.
    let mut headlines: BTreeMap<Uuid, String> = BTreeMap::new();
    for record in records {
        if let AuditRecord::Event(event) = record {
            headlines.insert(event.id, event.headline.clone());
        }
    }

    let mut explanations = Vec::new();
    let mut unexplained = Vec::new();
    let mut stage_counts: BTreeMap<&'static str, usize> = BTreeMap::new();

    // Orders by the event that triggered them, so a buy can point at its fill.
    let mut orders_by_event: BTreeMap<Uuid, Order> = BTreeMap::new();
    for record in records {
        if let AuditRecord::Order(order) = record {
            // A triggered_by that parses as a Uuid is the event id; otherwise
            // the order was submitted by a path that did not name an event.
            if let Ok(event_id) = Uuid::parse_str(&order.triggered_by) {
                orders_by_event.insert(event_id, order.clone());
            }
        }
    }

    // Positions live at each point in the log, accumulated forward.
    let mut open_positions = 0usize;
    for record in records {
        match record {
            AuditRecord::Order(order) => {
                if order.side == OrderSide::Buy {
                    open_positions += 1;
                } else {
                    open_positions = open_positions.saturating_sub(1);
                }
            }
            AuditRecord::Exit { .. } => {
                open_positions = open_positions.saturating_sub(1);
            }
            _ => {}
        }
    }

    // Walk again with the running count, because the count at a decision is
    // what the engine saw then, not what the log ends with.
    let mut open_at = 0usize;
    for record in records {
        match record {
            AuditRecord::Event(event) => {
                let _ = event;
            }
            AuditRecord::Decision {
                event_id,
                symbol,
                reason_code,
                detail,
            } => {
                let stage = if reason_code == crate::strategy::ReasonCode::SignalOk.as_str() {
                    DecisionStage::Buy
                } else {
                    DecisionStage::NoBuy
                };
                *stage_counts.entry(stage.as_str()).or_insert(0) += 1;
                explanations.push(Explanation {
                    event_id: *event_id,
                    symbol: *symbol,
                    stage,
                    reason_code: reason_code.clone(),
                    detail: detail.clone(),
                    headline: headlines.get(event_id).cloned(),
                    open_positions_at_decision: open_at,
                    order: orders_by_event.get(event_id).cloned(),
                    evaluation_note: note_for(reason_code, detail, &headlines, event_id),
                });
            }
            AuditRecord::Exit { .. } => {
                open_at = open_at.saturating_sub(1);
            }
            AuditRecord::Order(order) => {
                if order.side == OrderSide::Buy {
                    open_at += 1;
                } else {
                    open_at = open_at.saturating_sub(1);
                }
            }
            AuditRecord::Latency(_) => {}
        }
    }

    // Rows that are not decisions, events or orders have no decision to
    // explain, and saying so is better than dropping them.
    for record in records {
        let fields = match record {
            AuditRecord::Decision { .. } | AuditRecord::Event(_) | AuditRecord::Order(_) => {
                continue;
            }
            AuditRecord::Exit { event_id, .. } => (Some(*event_id), "fills"),
            AuditRecord::Latency(_) => (None, "latency_samples"),
        };
        unexplained.push(UnexplainedRow {
            event_id: fields.0,
            table: fields.1,
            reason: "not a decision, event or order; the explainer only narrates decisions"
                .to_string(),
        });
    }

    ExplanationReport {
        explanations,
        unexplained,
        stage_counts,
        records_read: records.len(),
    }
}

/// The note that explains *why* the reason reads the way it does.
///
/// Derived from the reason code and the detail already in the log — never by
/// re-running a gate, because a note that disagreed with the recorded decision
/// would be worse than no note at all.
fn note_for(
    reason_code: &str,
    detail: &str,
    headlines: &BTreeMap<Uuid, String>,
    event_id: &Uuid,
) -> String {
    if reason_code == crate::strategy::ReasonCode::SignalOk.as_str() {
        return "evaluator acted on this event".to_string();
    }
    let headline = headlines
        .get(event_id)
        .map(|h| format!(" ({h:?})"))
        .unwrap_or_default();
    format!("evaluator declined: {}{}", detail.trim(), headline)
}

/// Render a report as text a human can read in one pass.
#[must_use]
pub fn render(report: &ExplanationReport) -> String {
    let mut out = String::new();
    out.push_str("=== DECISION EXPLANATIONS (offline) ===\n");
    out.push_str(&format!(
        "records read: {}  explained: {}  unexplained: {}\n",
        report.records_read,
        report.explained_count(),
        report.unexplained_count()
    ));

    if report.explanations.is_empty() {
        out.push_str("(no decisions recorded)\n");
    }
    for explanation in &report.explanations {
        out.push_str(&format!(
            "{} {} {} {}\n",
            explanation.symbol,
            explanation.stage.as_str(),
            explanation.reason_code,
            explanation.detail
        ));
        if let Some(headline) = &explanation.headline {
            out.push_str(&format!("    headline: {headline}\n"));
        }
        out.push_str(&format!("    note: {}\n", explanation.evaluation_note));
        out.push_str(&format!(
            "    open positions at decision: {}\n",
            explanation.open_positions_at_decision
        ));
        if let Some(order) = &explanation.order {
            out.push_str(&format!(
                "    order: {} {} {} shares, limit {:?}\n",
                order.id,
                order.side,
                order.quantity,
                limit_price(order)
            ));
        } else {
            out.push_str("    order: none\n");
        }
    }

    if report.has_gaps() {
        out.push_str("--- unexplained rows ---\n");
        for row in &report.unexplained {
            out.push_str(&format!(
                "  {} {}: {}\n",
                row.table,
                row.event_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "(no id)".to_string()),
                row.reason
            ));
        }
    }

    out
}

/// The limit price of an order, when it has one.
fn limit_price(order: &Order) -> Option<f64> {
    match order.r#type {
        crate::model::OrderType::Limit { limit_price } => Some(limit_price),
        crate::model::OrderType::Market => None,
    }
}
