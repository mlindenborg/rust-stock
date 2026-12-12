//! Position tracking and lifecycle (spec §8, §11 `positions/state_machine.rs`).

use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::model::{OrderStatus, Position, Symbol};

/// Statuses an order may occupy, and the transitions that are legal between
/// them. Transitions that would go backwards are rejected: a filled order cannot
/// become pending again, which is what makes the audit log trustworthy.
#[derive(Clone, Copy, Debug)]
pub struct OrderLifecycle;

impl OrderLifecycle {
    /// Legal next statuses from `current`, or `None` when it is terminal.
    #[must_use]
    pub fn next(current: OrderStatus) -> Option<&'static [OrderStatus]> {
        use OrderStatus::*;
        match current {
            PendingNew => Some(&[Acknowledged, Rejected]),
            Acknowledged => Some(&[PartiallyFilled, Filled, Cancelled, Rejected]),
            PartiallyFilled => Some(&[PartiallyFilled, Filled, Cancelled, Rejected]),
            Filled | Cancelled | Rejected => None,
        }
    }

    /// Whether `current -> next` is a permitted transition.
    #[must_use]
    pub fn can_transition(current: OrderStatus, next: OrderStatus) -> bool {
        if current == next {
            return current.is_active();
        }
        Self::next(current).is_some_and(|allowed| allowed.contains(&next))
    }
}

/// Open positions keyed by symbol.
///
/// The POC allows at most one position per symbol, so a `HashMap` is the whole
/// data structure; the spec's event-sourced state machine replaces it in a later
/// story.
#[derive(Debug, Default)]
pub struct PositionTracker {
    positions: HashMap<Symbol, Position>,
}

impl PositionTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn get(&self, symbol: Symbol) -> Option<&Position> {
        self.positions.get(&symbol)
    }

    /// Open a position, returning any position it replaced.
    pub fn open(&mut self, position: Position) -> Option<Position> {
        self.positions.insert(position.symbol, position)
    }

    /// Close a position, returning it so the caller can record the exit.
    pub fn close(&mut self, symbol: Symbol) -> Option<Position> {
        self.positions.remove(&symbol)
    }

    /// Close a position only if it is past its holding target at `now`.
    pub fn close_if_expired(
        &mut self,
        symbol: Symbol,
        now: &DateTime<Utc>,
        max_secs: u64,
    ) -> Option<Position> {
        let expired = self
            .positions
            .get(&symbol)?
            .is_over_holding_target(now, max_secs);
        if expired {
            self.positions.remove(&symbol)
        } else {
            None
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.positions.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
    }

    /// Symbols with an open position, sorted for stable logs.
    #[must_use]
    pub fn symbols(&self) -> Vec<Symbol> {
        let mut syms: Vec<Symbol> = self.positions.keys().copied().collect();
        syms.sort_by_key(|s| s.as_str());
        syms
    }
}
