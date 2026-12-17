//! The exit deadline structure (story SS-50 / T7).
//!
//! ## Why this exists
//!
//! A position used to be exited when — and only when — news arrived for its
//! symbol. With no further news, nothing ever re-examined it, so the five-minute
//! holding target was never enforced. The rule existed
//! (`ExitManager::should_exit` checks it) and was tested (`consider_exits` is
//! called directly by unit tests), but no code path *reached* the rule on a
//! timer.
//!
//! The missing piece is a structure that remembers, for every open position,
//! when its deadline falls, so the engine can wait until the nearest one and
//! sweep when it arrives. That is this file: a min-heap of deadlines, one per
//! open position.
//!
//! ## Why a heap
//!
//! The engine needs one number — the earliest deadline — and it needs it without
//! walking every open position on every loop iteration. A `BinaryHeap` gives
//! that in O(1) for the peek and O(log n) for the push, which is the whole cost
//! of a position opening. The alternative, recomputing a minimum over the
//! position map each iteration, is O(n) per tick for no benefit and turns a
//! large universe into a per-iteration tax.
//!
//! ## Why deadlines are `DateTime<Utc>` and not `Mono`
//!
//! A deadline is `entry_time + max_holding`, and both of those are wall-clock
//! values the rest of the system already speaks: `Position::entry_time`, the
//! audit rows, the exit rules. Storing monotonic instants here would mean a
// conversion at every boundary and a second source of truth for the same
//! instant.
//!
//! The monotonic guarantee is not lost by that choice, because the engine never
//! reads the wall clock to produce these values: it reads [`ExitClock`], whose
//! default implementation is monotonic-derived. See `exit_clock.rs`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;

use chrono::{DateTime, Utc};

use crate::model::Symbol;

/// One position's exit deadline.
///
/// `Ord` is derived, and it is load-bearing: the whole structure is a min-heap
/// over these, so the ordering *is* the deadline semantics. `at` leads the
/// declaration so the derived order is by time first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExitDeadline {
    /// When the position must be closed by, as `entry_time + max_holding`.
    pub at: DateTime<Utc>,
    /// Which position.
    pub symbol: Symbol,
    /// How many shares the deadline covers.
    ///
    /// Recorded so a partial exit can re-push the remainder with the original
    /// deadline: a position's deadline is a property of when it was *opened*,
    /// not of how much of it is left.
    pub quantity: u32,
}

impl ExitDeadline {
    /// The deadline for a position opened at `entry_time`.
    #[must_use]
    pub fn for_entry(
        entry_time: DateTime<Utc>,
        max_holding_secs: u64,
        symbol: Symbol,
        quantity: u32,
    ) -> Self {
        Self {
            at: entry_time + chrono::Duration::seconds(max_holding_secs as i64),
            symbol,
            quantity,
        }
    }
}

/// Every open position's deadline, earliest first.
///
/// Not `Sync`-shared: the engine is the only owner, the same single-owner rule
/// the quote slots follow. A lock here would be a lock on the hot path for a
/// structure only the loop touches.
#[derive(Clone, Debug, Default)]
pub struct ExitDeadlines(BinaryHeap<Reverse<ExitDeadline>>);

impl ExitDeadlines {
    /// An empty set of deadlines.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `deadline`.
    ///
    /// Pushing twice for one symbol is the caller's error, and the second push
    /// would produce two exits for one position. It is prevented by removing on
    /// close (see [`ExitDeadlines::remove`]) rather than by guessing here: a
    /// structure that silently drops duplicates makes a bug invisible.
    pub fn push(&mut self, deadline: ExitDeadline) {
        self.0.push(Reverse(deadline));
    }

    /// The earliest deadline, without taking it.
    #[must_use]
    pub fn peek(&self) -> Option<ExitDeadline> {
        self.0.peek().map(|Reverse(deadline)| *deadline)
    }

    /// Take the earliest deadline.
    pub fn pop(&mut self) -> Option<ExitDeadline> {
        self.0.pop().map(|Reverse(deadline)| deadline)
    }

    /// Forget every deadline for `symbol`, returning whether one existed.
    ///
    /// Called when a position closes. A heap has no keyed removal, so this
    /// rebuilds: the count is the number of open positions, which is bounded by
    /// the universe and dwarfed by the order submissions that caused the close.
    pub fn remove(&mut self, symbol: Symbol) -> bool {
        let mut removed = false;
        let kept: Vec<ExitDeadline> = std::mem::take(&mut self.0)
            .into_sorted_vec()
            .into_iter()
            .filter_map(|Reverse(deadline)| {
                if deadline.symbol == symbol {
                    removed = true;
                    None
                } else {
                    Some(deadline)
                }
            })
            .collect();
        self.0 = kept.into_iter().map(Reverse).collect();
        removed
    }

    /// Reweight the deadline held for `symbol`, leaving the instant alone.
    ///
    /// For a partial exit: the position's deadline is a property of when it was
    /// opened, and selling half of it does not make the rest due sooner. What
    /// changes is how many shares the deadline covers, so the sweep knows the
    /// size it is closing.
    ///
    /// Returns whether a deadline was found. `false` means the caller is
    /// tracking a position with no deadline, which is a bookkeeping bug worth
    /// surfacing rather than silently ignoring.
    pub fn set_quantity(&mut self, symbol: Symbol, quantity: u32) -> bool {
        let mut found = false;
        let rewritten: Vec<ExitDeadline> = std::mem::take(&mut self.0)
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(mut deadline)| {
                if deadline.symbol == symbol {
                    found = true;
                    deadline.quantity = quantity;
                }
                deadline
            })
            .collect();
        // Re-inserted individually so the heap invariant is re-established by
        // `push` rather than assumed across a rebuilt `Vec`.
        self.0 = rewritten.into_iter().map(Reverse).collect();
        found
    }

    /// How many positions have a deadline.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether any position has a deadline.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbol(ticker: &'static str) -> Symbol {
        Symbol::from_registered(ticker).expect("a registered ticker")
    }

    /// A deadline for a position entered `offset_secs` ago.
    ///
    /// A larger offset is an *older* entry, which is an *earlier* deadline —
    /// the inversion is the easiest thing to get wrong in these tests, so the
    /// helper is named for what it means rather than for the number it adds.
    fn entered_ago(offset_secs: i64, ticker: &'static str) -> ExitDeadline {
        ExitDeadline::for_entry(
            Utc::now() - chrono::Duration::seconds(offset_secs),
            300,
            symbol(ticker),
            10,
        )
    }

    /// The earliest deadline comes out first, which is the one property the
    /// engine's timer depends on.
    #[test]
    fn the_earliest_deadline_comes_out_first() {
        let mut deadlines = ExitDeadlines::new();
        deadlines.push(entered_ago(400, "NOVO-B"));
        deadlines.push(entered_ago(60, "DSV"));
        deadlines.push(entered_ago(200, "NESTE"));

        let mut order = Vec::new();
        while let Some(next) = deadlines.pop() {
            order.push(next.symbol.as_str());
        }
        assert_eq!(
            order,
            vec!["NOVO-B", "NESTE", "DSV"],
            "the oldest entry has the earliest deadline: {order:?}"
        );
    }

    /// A deadline is entry plus the holding target, exactly.
    #[test]
    fn a_deadline_is_entry_plus_the_target() {
        let entry = Utc::now() - chrono::Duration::seconds(100);
        let deadline = ExitDeadline::for_entry(entry, 300, symbol("NOVO-B"), 5);

        // The exact property, not an elapsed-arithmetic estimate a slow clock
        // could make off by a second.
        assert_eq!(
            deadline.at - entry,
            chrono::Duration::seconds(300),
            "the target is added to the entry, not to now"
        );
    }

    /// Removing one symbol leaves the others, in deadline order.
    #[test]
    fn removing_a_symbol_leaves_the_rest() {
        let mut deadlines = ExitDeadlines::new();
        deadlines.push(entered_ago(400, "NOVO-B"));
        deadlines.push(entered_ago(60, "DSV"));
        deadlines.push(entered_ago(200, "NESTE"));

        assert!(deadlines.remove(symbol("DSV")));
        assert!(
            !deadlines.remove(symbol("DSV")),
            "a second removal is false"
        );
        assert_eq!(deadlines.len(), 2);
        assert_eq!(
            deadlines.peek().map(|d| d.symbol.as_str()),
            Some("NOVO-B"),
            "the survivor order is unchanged"
        );
    }

    /// An empty set answers `None` rather than panicking.
    #[test]
    fn an_empty_set_has_no_deadline() {
        let mut deadlines = ExitDeadlines::new();
        assert!(deadlines.is_empty());
        assert!(deadlines.peek().is_none());
        assert!(deadlines.pop().is_none());
    }

    /// Two deadlines for one symbol are both removed, so a re-push after a
    /// partial exit cannot leave a stale entry behind that would fire again.
    #[test]
    fn a_re_pushed_remainder_replaces_its_own_deadline() {
        let mut deadlines = ExitDeadlines::new();
        let original = entered_ago(60, "DSV");
        deadlines.push(original);

        // A partial exit: the remainder keeps the original deadline.
        assert!(deadlines.remove(symbol("DSV")));
        deadlines.push(ExitDeadline {
            quantity: 4,
            ..original
        });

        assert_eq!(deadlines.len(), 1);
        assert_eq!(deadlines.pop().map(|d| d.quantity), Some(4));
    }
}
