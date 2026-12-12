//! Idempotency for order submission (spec §8, §11 `execution/idempotency.rs`).
//!
//! A dropped socket must never turn into two live orders. The engine generates
//! the order id client-side, and this log records every id it has already sent.
//! Retrying a submission is then safe: the second attempt is recognised and
//! collapsed into the first.

use std::collections::HashSet;

use uuid::Uuid;

/// Bounded set of already-submitted order ids.
///
/// Bounded on purpose: an unbounded set is a slow memory leak in a process that
/// trades for days. Eviction is FIFO, and the most recent orders — the ones a
/// reconnect would replay — are always retained.
#[derive(Clone, Debug)]
pub struct IdempotencyLog {
    seen: HashSet<Uuid>,
    order: Vec<Uuid>,
    capacity: usize,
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
            order: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// Record an id and report whether it had already been seen.
    ///
    /// Returns `true` when the submission is a duplicate and must be collapsed.
    pub fn check_and_record(&mut self, id: Uuid) -> bool {
        if !self.seen.insert(id) {
            return true;
        }
        if self.order.len() >= self.capacity {
            if let Some(evicted) = self.order.first().copied() {
                self.seen.remove(&evicted);
            }
            self.order.remove(0);
        }
        self.order.push(id);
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
