//! Shadow mode: the candidate watches, the active backend trades (addendum 2
//! section 2.10, story SS-35 / ticket L11).
//!
//! The candidate scores every event and its decision is recorded. It is never
//! returned to the caller, so the execution path cannot act on it and a buggy
//! candidate cannot move money. That separation is the safety property, and it
//! is enforced by the return type rather than by discipline.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::scoring::{ScoreOutcome, ScoreRequest, Scorer};

/// One event as both backends saw it.
///
/// Both p_edges are `Option` for the same reason the scoring contract makes
/// them `Option`: a refused event has no score, and recording it as zero would
/// make a refusal indistinguishable from a real no-edge answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ShadowRecord {
    /// The event both backends scored.
    pub event_id: Uuid,
    /// The briefing the event was scored against, so a shadow run can be traced
    /// to the data that produced it.
    pub briefing_hash: String,
    /// The candidate, as it names itself.
    pub candidate_version: String,
    /// The backend that actually traded.
    pub active_version: String,
    /// What the candidate would have done.
    pub candidate_p_edge: Option<f64>,
    /// What the live backend did.
    pub active_p_edge: Option<f64>,
    /// When the event was received, so a shadow run can be bounded in time.
    pub t_recv_mono: Duration,
    /// The realized net return of the simulated round trip, once known.
    ///
    /// Attached later, by the label builder: a shadow record that predicted a
    /// realized outcome before the outcome existed would be a look-ahead bug.
    pub realized_net_bps: Option<i64>,
}

impl ShadowRecord {
    /// Whether the candidate would have taken the event.
    #[must_use]
    pub const fn candidate_would_trade(&self) -> bool {
        self.candidate_p_edge.is_some()
    }

    /// Whether the active backend took the event.
    #[must_use]
    pub const fn active_traded(&self) -> bool {
        self.active_p_edge.is_some()
    }

    /// Whether the two backends agreed on this event.
    ///
    /// Agreement here means both took it or both refused it. A pair where the
    /// candidate took an event the live engine passed on is a real difference
    /// and is not counted as agreement.
    #[must_use]
    pub const fn agreed(&self) -> bool {
        self.candidate_would_trade() == self.active_traded()
    }
}
use std::sync::Mutex;

/// The shadow harness: score with the candidate, return the active answer.
///
/// The candidate runs first and its answer is recorded. The active backend then
/// answers, and only that answer leaves this function. Order matters for a
/// reason worth stating: if the active backend were scored first and the
/// candidate timed out, there would be a temptation to let the active answer
/// stand and drop the record - which is exactly how a shadow log ends up
/// containing only the events the candidate handled well.
pub struct ShadowMode<C, A> {
    candidate: C,
    active: A,
    deadline: Duration,
    log: Mutex<ShadowLog>,
}

impl<C, A> ShadowMode<C, A>
where
    C: Scorer,
    A: Scorer,
{
    /// A shadow harness scoring `candidate` while `active` trades.
    #[must_use]
    pub fn new(candidate: C, active: A, deadline: Duration) -> Self {
        Self {
            candidate,
            active,
            deadline,
            log: Mutex::new(ShadowLog::new()),
        }
    }

    /// Score one event both ways, recording the candidate and returning the live
    /// answer.
    ///
    /// The record is appended to the harness log as a side effect. It returns
    /// only the active outcome: a caller that wanted the candidate's answer for
    /// anything other than a test would be trading on a shadow, which is the
    /// bug this shape exists to prevent.
    pub async fn observe(&self, request: &ScoreRequest) -> ScoreOutcome {
        let candidate = self.candidate.score(request, self.deadline).await;
        let active = self.active.score(request, self.deadline).await;

        let record = ShadowRecord {
            event_id: request.event_id,
            briefing_hash: request.briefing_hash.clone(),
            candidate_version: self.candidate.name().to_string(),
            active_version: self.active.name().to_string(),
            candidate_p_edge: p_edge_of(&candidate),
            active_p_edge: p_edge_of(&active),
            t_recv_mono: request.t_recv_mono,
            realized_net_bps: None,
        };
        self.log.lock().expect("shadow log poisoned").push(record);

        active
    }

    /// Everything the harness has recorded so far.
    #[must_use]
    pub fn records(&self) -> Vec<ShadowRecord> {
        self.log
            .lock()
            .expect("shadow log poisoned")
            .records()
            .to_vec()
    }
}

/// p_edge from an outcome, or None when the backend refused to score.
fn p_edge_of(outcome: &ScoreOutcome) -> Option<f64> {
    outcome.score().map(|s| s.p_edge)
}

/// The shadow log: every event the candidate has watched, in order.
///
/// Append-only by construction. There is no remove, and the only mutation after
/// a record exists is attaching a realized outcome - a log whose history can be
/// edited cannot show what the candidate actually did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShadowLog {
    records: Vec<ShadowRecord>,
}

impl ShadowLog {
    /// An empty log.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one record.
    pub fn push(&mut self, record: ShadowRecord) {
        self.records.push(record);
    }

    /// Every record, in order.
    #[must_use]
    pub fn records(&self) -> &[ShadowRecord] {
        &self.records
    }

    /// Row count.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the log is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Attach a realized outcome to one event.
    ///
    /// Returns whether the event was found. A silently unmatched attach is a
    /// look-ahead bug waiting to happen: a record whose outcome was never
    /// attached keeps predicting nothing, and a caller cannot tell that apart
    /// from an event that never resolved.
    pub fn attach_outcome(&mut self, event_id: Uuid, net_bps: i64) -> bool {
        match self.records.iter_mut().find(|r| r.event_id == event_id) {
            Some(record) => {
                record.realized_net_bps = Some(net_bps);
                true
            }
            None => false,
        }
    }
}

/// What a shadow run showed, against what the live backend did.
///
/// The candidate's P&L is the realized net return of the events it *would* have
/// taken, and the active backend's is the same for the events it did take.
/// Anything else would be comparing two different portfolios: the candidate
/// never traded, so crediting it with the active engine's fills would make the
/// comparison meaningless.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ShadowComparison {
    /// Events recorded.
    pub events: usize,
    /// Events with a realized outcome attached.
    pub realized: usize,
    /// Realized net bps the candidate's decisions would have earned.
    pub candidate_net_bps: i64,
    /// Realized net bps the live engine earned.
    pub active_net_bps: i64,
    /// Share of events where both backends made the same call.
    pub agreement: f64,
}

impl ShadowComparison {
    /// Candidate minus active, in bps. Negative means the candidate was worse.
    #[must_use]
    pub const fn edge_vs_active_bps(&self) -> i64 {
        self.candidate_net_bps - self.active_net_bps
    }
}

/// Compare a shadow log against a pre-declared minimum event count.
///
/// Returns `None` when the log is too small to compare. A shadow run that has
/// not yet seen enough events has produced no evidence, and reporting a mean
/// over four of them as if it were evidence is how a promotion gets licensed by
/// noise.
#[must_use]
pub fn compare(log: &ShadowLog, min_events: usize) -> Option<ShadowComparison> {
    let realized: Vec<&ShadowRecord> = log
        .records()
        .iter()
        .filter(|r| r.realized_net_bps.is_some())
        .collect();

    if realized.len() < min_events {
        return None;
    }

    let candidate_net_bps = realized
        .iter()
        .filter(|r| r.candidate_would_trade())
        .filter_map(|r| r.realized_net_bps)
        .sum();
    let active_net_bps = realized
        .iter()
        .filter(|r| r.active_traded())
        .filter_map(|r| r.realized_net_bps)
        .sum();
    let agreed = realized.iter().filter(|r| r.agreed()).count();

    Some(ShadowComparison {
        events: log.len(),
        realized: realized.len(),
        candidate_net_bps,
        active_net_bps,
        agreement: agreed as f64 / realized.len() as f64,
    })
}
