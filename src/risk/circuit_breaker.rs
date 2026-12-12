//! Circuit breaker (spec §10, §11 `risk/circuit_breaker.rs`).
//!
//! A stop-loss on the order path itself. Repeated broker failures open the
//! circuit, the engine stops submitting, and everything unwinds quietly instead
//! of hammering a wedged venue. Opened circuits are a hard operational stop, not
//! an error to be retried away.

use std::time::{Duration, Instant};

/// Current state of the breaker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BreakerState {
    Closed,
    Open,
}

/// Counts failures and trips after `threshold` consecutive ones.
#[derive(Clone, Debug)]
pub struct CircuitBreaker {
    threshold: u32,
    cooldown: Duration,
    failures: u32,
    opened_at: Option<Instant>,
}

impl CircuitBreaker {
    #[must_use]
    pub fn new(threshold: u32, cooldown: Duration) -> Self {
        Self {
            threshold: threshold.max(1),
            cooldown,
            failures: 0,
            opened_at: None,
        }
    }

    /// Record a submission outcome.
    pub fn record(&mut self, success: bool) {
        if success {
            self.failures = 0;
            self.opened_at = None;
            return;
        }
        self.failures += 1;
        if self.failures >= self.threshold {
            self.opened_at = Some(Instant::now());
        }
    }

    /// Whether the engine is currently blocked from submitting.
    #[must_use]
    pub fn is_open(&self) -> bool {
        match self.opened_at {
            None => false,
            Some(opened_at) => opened_at.elapsed() < self.cooldown,
        }
    }

    #[must_use]
    pub fn state(&self) -> BreakerState {
        if self.is_open() {
            BreakerState::Open
        } else {
            BreakerState::Closed
        }
    }

    /// Consecutive failures observed since the last success.
    #[must_use]
    pub fn consecutive_failures(&self) -> u32 {
        self.failures
    }

    /// Seconds until the breaker closes again; `0.0` while closed.
    #[must_use]
    pub fn cooldown_remaining_secs(&self) -> f64 {
        match self.opened_at {
            None => 0.0,
            Some(opened_at) => {
                let elapsed = opened_at.elapsed().as_secs_f64();
                (self.cooldown.as_secs_f64() - elapsed).max(0.0)
            }
        }
    }
}

impl Default for CircuitBreaker {
    /// Matches `circuit_breaker` in `config/risk.toml`: 3 failures, 60s cooldown.
    fn default() -> Self {
        Self::new(3, Duration::from_secs(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_the_failure_threshold() {
        let mut breaker = CircuitBreaker::new(3, Duration::from_secs(60));
        assert_eq!(breaker.state(), BreakerState::Closed);

        breaker.record(false);
        breaker.record(false);
        assert_eq!(breaker.state(), BreakerState::Closed);

        breaker.record(false);
        assert_eq!(breaker.state(), BreakerState::Open);
        assert_eq!(breaker.consecutive_failures(), 3);
        assert!(breaker.cooldown_remaining_secs() > 0.0);
    }

    #[test]
    fn a_single_success_resets_the_counter() {
        let mut breaker = CircuitBreaker::new(2, Duration::from_secs(60));
        breaker.record(false);
        breaker.record(true);
        breaker.record(false);
        assert_eq!(breaker.state(), BreakerState::Closed);
        assert_eq!(breaker.consecutive_failures(), 1);
    }

    #[test]
    fn a_zero_cooldown_reopens_immediately() {
        let mut breaker = CircuitBreaker::new(1, Duration::ZERO);
        breaker.record(false);
        assert_eq!(breaker.state(), BreakerState::Closed);
        assert_eq!(breaker.cooldown_remaining_secs(), 0.0);
    }
}
