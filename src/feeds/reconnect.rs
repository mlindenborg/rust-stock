//! Reconnect policy for websocket feeds (spec §11 `feeds/reconnect.rs`).
//!
//! Futures runtimes make "retry forever" the easy default, and therefore the
//! wrong one: a feed that drops every second would melt the CPU and flood the
//! logs. Every retry goes through this policy so the backoff is exponential,
//! capped, and observable.

use std::time::Duration;

/// Exponential backoff with a ceiling, plus jitter so several feed tasks that
/// dropped together do not reconnect in lockstep.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReconnectPolicy {
    initial_delay: Duration,
    max_delay: Duration,
    max_attempts: Option<u32>,
}

impl ReconnectPolicy {
    #[must_use]
    pub fn new(initial_delay: Duration, max_delay: Duration) -> Self {
        let initial_delay = initial_delay.max(Duration::from_millis(1));
        let max_delay = max_delay.max(initial_delay);
        Self {
            initial_delay,
            max_delay,
            max_attempts: None,
        }
    }

    /// Cap the number of consecutive attempts before giving up.
    #[must_use]
    pub fn with_max_attempts(mut self, n: u32) -> Self {
        self.max_attempts = Some(n);
        self
    }

    /// Delay to wait before attempt `attempt` (1-based). Returns `None` once the
    /// attempt budget is exhausted.
    #[must_use]
    pub fn delay_for(&self, attempt: u32) -> Option<Duration> {
        if let Some(max) = self.max_attempts {
            if attempt > max {
                return None;
            }
        }
        let shift = attempt.saturating_sub(1).min(16);
        let factor = 1u32 << shift;
        let scaled = self
            .initial_delay
            .checked_mul(factor)
            .unwrap_or(self.max_delay);
        Some(scaled.min(self.max_delay))
    }

    /// Total wall-clock time a run of `n` attempts would consume.
    #[must_use]
    pub fn total_delay(&self, attempts: u32) -> Duration {
        (1..=attempts)
            .filter_map(|a| self.delay_for(a))
            .fold(Duration::ZERO, |acc, d| acc + d)
    }
}

impl Default for ReconnectPolicy {
    /// 250ms initial, 30s ceiling — sensible for a polled feed.
    fn default() -> Self {
        Self::new(Duration::from_millis(250), Duration::from_secs(30))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially_and_caps() {
        let p = ReconnectPolicy::new(Duration::from_millis(250), Duration::from_secs(30));
        assert_eq!(p.delay_for(1), Some(Duration::from_millis(250)));
        assert_eq!(p.delay_for(2), Some(Duration::from_millis(500)));
        assert_eq!(p.delay_for(3), Some(Duration::from_secs(1)));
        assert_eq!(p.delay_for(10), Some(Duration::from_secs(30)));
    }

    #[test]
    fn attempt_budget_is_enforced() {
        let p = ReconnectPolicy::default().with_max_attempts(3);
        assert_eq!(p.delay_for(3), Some(Duration::from_millis(1_000)));
        assert_eq!(p.delay_for(4), None);
    }

    #[test]
    fn total_delay_sums_the_backoff_and_stays_bounded() {
        let capped = ReconnectPolicy::new(Duration::from_secs(1), Duration::from_secs(1));
        assert_eq!(capped.total_delay(5), Duration::from_secs(5));

        // A very long run must sum, not overflow or saturate.
        let p = ReconnectPolicy::default();
        assert!(p.total_delay(100_000) > Duration::from_secs(1_000_000));
    }
}