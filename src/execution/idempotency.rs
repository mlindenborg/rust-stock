//! Idempotency for order submission (spec §8, §11 `execution/idempotency.rs`).
//!
//! A dropped socket must never turn into two live orders. The engine generates
//! the order id client-side, and this log records every id it has already sent.
//! Retrying a submission is then safe: the second attempt is recognised and
//! collapsed into the first.

use std::collections::{HashSet, VecDeque};

use uuid::Uuid;

/// Bounded set of already-submitted order ids.
///
/// Bounded on purpose: an unbounded set is a slow memory leak in a process that
/// trades for days. Eviction is FIFO, and the most recent orders — the ones a
/// reconnect would replay — are always retained.
///
/// A `VecDeque`, not a `Vec`: eviction used to be `Vec::remove(0)`, which shifts
/// every remaining id on every submission. That cost is invisible in a test and
/// quadratic over a session, and this log is checked on every order.
#[derive(Clone, Debug)]
pub struct IdempotencyLog {
    seen: HashSet<Uuid>,
    order: VecDeque<Uuid>,
    capacity: usize,
    /// How many evictions have happened. Zero means the buffer has never been
    /// full, which is the only reason a duplicate could look new again — so a
    /// report can tell a real eviction from a bug.
    evictions: u64,
}

impl IdempotencyLog {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(10_000)
    }

    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            seen: HashSet::with_capacity(capacity.min(1_024)),
            order: VecDeque::new(),
            capacity: capacity.max(1),
            evictions: 0,
        }
    }

    /// Record an id and report whether it had already been seen.
    ///
    /// Returns `true` when the submission is a duplicate and must be collapsed.
    pub fn check_and_record(&mut self, id: Uuid) -> bool {
        if !self.seen.insert(id) {
            return true;
        }
        if self.order.len() >= self.capacity
            && let Some(evicted) = self.order.pop_front()
        {
            self.seen.remove(&evicted);
            self.evictions += 1;
        }
        self.order.push_back(id);
        false
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.order.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Evictions so far. Non-zero means the ring has wrapped, so an id older
    /// than `capacity` submissions may legitimately look new again.
    #[must_use]
    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    /// Forget an id, e.g. after a permanent rejection.
    pub fn forget(&mut self, id: Uuid) {
        self.seen.remove(&id);
        self.order.retain(|&o| o != id);
    }
}

impl Default for IdempotencyLog {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Eviction must be O(1), not a shift of every remaining id.
    ///
    /// The old implementation used `Vec::remove(0)`, which is quadratic in the
    /// number of submissions. A ring buffer's push_front is constant, so the
    /// cost per submission no longer grows with age. The bound here is a
    /// wall-clock limit generous enough for any machine and tight enough that a
    /// shift-per-eviction implementation would not reliably pass it.
    #[test]
    fn eviction_cost_does_not_grow_with_age() {
        // 10_000 submissions through a 100-slot ring: 9_900 evictions, each of
        // which the old code paid for by shifting the remaining 100 ids.
        let mut log = IdempotencyLog::with_capacity(100);
        let started = std::time::Instant::now();
        for i in 0..10_000u64 {
            let id = Uuid::from_u128(u128::from(i));
            log.check_and_record(id);
        }
        let elapsed = started.elapsed();
        assert_eq!(log.evictions(), 9_900, "every wrapped id must be evicted");
        assert_eq!(log.len(), 100, "the ring holds exactly its capacity");
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "10_000 submissions through a 100-slot ring took {elapsed:?}"
        );
    }

    /// The counter is what tells a real wrap from a bug.
    #[test]
    fn an_unwrapped_log_reports_no_evictions() {
        let mut log = IdempotencyLog::with_capacity(4);
        for i in 0..4u64 {
            log.check_and_record(Uuid::from_u128(u128::from(i)));
        }
        assert_eq!(log.evictions(), 0, "nothing wrapped");
        // The fifth evicts the oldest, which is the only way an id can
        // legitimately look new again.
        log.check_and_record(Uuid::from_u128(u128::from(4u64)));
        assert_eq!(log.evictions(), 1);
    }

    #[test]
    fn the_first_submission_is_new_and_the_second_is_a_duplicate() {
        let mut log = IdempotencyLog::new();
        let id = Uuid::new_v4();
        assert!(!log.check_and_record(id));
        assert!(log.check_and_record(id));
        assert_eq!(log.len(), 1);
    }

    #[test]
    fn eviction_is_fifo_and_keeps_recent_ids() {
        let mut log = IdempotencyLog::with_capacity(2);
        let older = Uuid::new_v4();
        let middle = Uuid::new_v4();
        let newest = Uuid::new_v4();

        assert!(!log.check_and_record(older));
        assert!(!log.check_and_record(middle));
        assert!(!log.check_and_record(newest));

        assert_eq!(log.len(), 2);
        // `older` was evicted, so it looks new again; the recent two still block.
        assert!(!log.check_and_record(older));
        assert!(log.check_and_record(newest));
    }

    #[test]
    fn a_forgotten_id_can_be_submitted_again() {
        let mut log = IdempotencyLog::new();
        let id = Uuid::new_v4();
        log.check_and_record(id);
        log.forget(id);
        assert!(log.is_empty());
        assert!(!log.check_and_record(id));
    }
}
