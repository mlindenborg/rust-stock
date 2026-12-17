//! The clock the exit path reads (story SS-50 / T7).
//!
//! ## Why the exit path needs its own clock
//!
//! `consider_exits` used to read `Utc::now()`, which is the one clock in this
//! codebase that is allowed to move under us: NTP steps and slews it, and a
//! stepped clock makes a five-minute holding target five minutes plus however
//! far the host was corrected. That is not a hypothetical — it is the reason
//! [`crate::clock::Mono`] exists.
//!
//! The deadline structure (SS-50) makes it acute. A deadline is *waited* on, so
//! the engine needs something it can sleep until, and a wall clock can be
//! stepped past a deadline it has already passed, or held back from one it has
//! already reached, with no code able to tell the difference.
//!
//! So the exit path reads one clock, and that clock is monotonic underneath.
//! `MonotonicExitClock` anchors a wall-clock reading to an `Instant` at engine
//! start and derives every later reading from monotonic elapsed time: the
//! numbers stay comparable with the wall-clock timestamps the positions and
//! audit rows already carry, but nothing can step them.
//!
//! ## Why not `ReplayClock`
//!
//! SS-50's ticket names `src/replay/clock.rs` as the injectable clock to use.
//! It is not used, for two reasons that are worth writing down rather than
//! leaving as an undocumented deviation:
//!
//! 1. `ReplayClock::now_wall()` is still `Utc::now()` plus a stored offset. It
//!    is *injectable* but it is not *monotonic* — a stepped host clock still
//!    moves it, which is the failure this module exists to avoid.
//! 2. It has no way to wait until an instant. The engine's loop has to await a
//!    deadline, and a clock that cannot be awaited is only half of what the
//!    loop needs.
//!
//! ## The injection seam
//!
//! `ManualExitClock` is the test-only implementation. It is what makes AC3
//! assertable: a test can advance the clock by ten minutes instantly and observe
//! the exit fire, which is direct evidence the engine reads this clock rather
//! than the host's. There is no `#[cfg(test)]` on it — a downstream caller
//! running a simulation harness has the same need — but it has no production
//! constructor path: `Engine::new` builds a `MonotonicExitClock`.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::clock::Mono;

/// A wait for an instant, as the engine's loop awaits it.
///
/// Boxed because the trait is used as a trait object and the two
/// implementations wait in completely different ways: one sleeps on tokio's
/// timer, the other polls a value a test moves.
pub type ClockWait<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// The clock every exit decision and every exit deadline reads.
///
/// One trait with two methods, because a clock that can be read but not waited
/// on cannot drive a timer, and a clock that can be waited on but not read
/// cannot decide anything.
pub trait ExitClock: Send + Sync {
    /// The current instant.
    fn now(&self) -> DateTime<Utc>;

    /// Wait until `at`.
    ///
    /// Returns immediately for an instant already past. Never fails: a wait
    /// that cannot happen is a bug in the caller's deadline, not something a
    /// clock can report.
    fn wait_until(&self, at: DateTime<Utc>) -> ClockWait<'_>;
}

/// A wall-clock reading derived from monotonic elapsed time.
///
/// The anchor is taken once at construction, so all readings from this clock
/// are on one monotonic timeline even though they are expressed as
/// `DateTime<Utc>` — which is what the positions, the exit rules and the audit
/// rows already speak.
#[derive(Clone, Copy, Debug)]
pub struct MonotonicExitClock {
    /// Wall time at the anchor instant.
    anchor_wall: DateTime<Utc>,
    /// Monotonic instant at the anchor.
    anchor_mono: Mono,
}

impl MonotonicExitClock {
    /// Anchor the clock now.
    #[must_use]
    pub fn new() -> Self {
        Self {
            anchor_wall: Utc::now(),
            anchor_mono: Mono::now(),
        }
    }

    /// Anchor at a specific instant.
    ///
    /// Production code uses [`MonotonicExitClock::new`]. This exists so a test
    /// can pin the anchor to a wall time it chose, rather than to whatever the
    /// host clock said when the test ran.
    #[must_use]
    pub fn anchored_at(anchor_wall: DateTime<Utc>, anchor_mono: Mono) -> Self {
        Self {
            anchor_wall,
            anchor_mono,
        }
    }
}

impl ExitClock for MonotonicExitClock {
    fn now(&self) -> DateTime<Utc> {
        // Saturating, and clamped to `i64`: a negative elapsed is impossible
        // (`Mono` cannot go backwards) and `u64::MAX` cannot be added to a
        // `DateTime` without panicking.
        let elapsed_us = Mono::now()
            .micros_since(self.anchor_mono)
            .min(i64::MAX as u64);
        self.anchor_wall + chrono::Duration::microseconds(elapsed_us as i64)
    }

    fn wait_until(&self, at: DateTime<Utc>) -> ClockWait<'_> {
        Box::pin(async move {
            let remaining = at - self.now();
            let remaining = if remaining.is_zero() || remaining < chrono::Duration::zero() {
                Duration::ZERO
            } else {
                // `to_std` fails only for absurd magnitudes; an hour is a
                // generous ceiling for a holding deadline and a value beyond it
                // wakes immediately and re-computes rather than sleeping blind.
                remaining
                    .to_std()
                    .unwrap_or(Duration::from_secs(3_600))
                    .min(Duration::from_secs(3_600))
            };
            tokio::time::sleep(remaining).await;
        })
    }
}

impl Default for MonotonicExitClock {
    fn default() -> Self {
        Self::new()
    }
}

/// A clock a test moves by hand.
///
/// This is what makes the exit path's clock a real dependency rather than an
/// internal detail: `Engine::with_exit_clock` takes one, so a test can prove
/// the engine reads it. `advance` is the whole API — there is no simulation of
/// drift or jitter here, because nothing in the exit rules depends on those.
#[derive(Clone, Debug)]
pub struct ManualExitClock {
    /// Behind an `Arc` because `Mutex` is not `Clone`, and a clock a test hands
    /// to the engine has to be clonable for the test to keep its own handle.
    now: std::sync::Arc<std::sync::Mutex<DateTime<Utc>>>,
}

impl ManualExitClock {
    /// Start the clock at `start`.
    #[must_use]
    pub fn new(start: DateTime<Utc>) -> Self {
        Self {
            now: std::sync::Arc::new(std::sync::Mutex::new(start)),
        }
    }

    /// Move the clock forward by `by`.
    ///
    /// Negative values move it backwards. Nothing in the exit path should care:
    /// a deadline is an instant, and an instant in the past is overdue.
    pub fn advance(&self, by: chrono::Duration) {
        self.set(self.now() + by);
    }

    /// Set the clock to `to`.
    pub fn set(&self, to: DateTime<Utc>) {
        // Recovered rather than `expect`-ed: a poisoned lock here means a test
        // panicked while holding it, and the value inside is still the last one
        // written. A panicking clock aborts the test suite, which is not a
        // better outcome than reading a slightly stale instant.
        if let Ok(mut now) = self.now.lock() {
            *now = to;
        }
    }
}

impl ExitClock for ManualExitClock {
    fn now(&self) -> DateTime<Utc> {
        if let Ok(now) = self.now.lock() {
            *now
        } else {
            Utc::now()
        }
    }

    fn wait_until(&self, at: DateTime<Utc>) -> ClockWait<'_> {
        Box::pin(async move {
            // Polling, deliberately. A `Notify` would be cleverer, and it would
            // race: the waiter registers on first poll, so an `advance` between
            // the check and the registration is lost, and a test that advances
            // without yielding would wait forever. A one-millisecond poll has
            // no such window and costs nothing in a test.
            while self.now() < at {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The monotonic clock never reads the wall clock after construction: a
    /// stepped host clock cannot move it.
    #[test]
    fn a_monotonic_reading_cannot_be_stepped() {
        let clock = MonotonicExitClock::new();
        let first = clock.now();

        // Sleeping is the only thing that can move a monotonic reading forward,
        // and it moves it forward by exactly what was slept.
        std::thread::sleep(Duration::from_millis(20));
        let second = clock.now();

        assert!(second > first, "time moves forward: {first} then {second}");
        assert!(
            second - first < chrono::Duration::seconds(5),
            "and only by what elapsed, not by a host step: {}",
            (second - first).num_milliseconds()
        );
    }

    /// A reading in the past waits no longer than the elapsed time.
    #[tokio::test]
    async fn a_past_instant_does_not_wait() {
        let clock = MonotonicExitClock::new();
        let past = clock.now() - chrono::Duration::seconds(60);

        let started = std::time::Instant::now();
        clock.wait_until(past).await;

        assert!(
            started.elapsed() < Duration::from_millis(500),
            "an overdue deadline fires immediately, took {:?}",
            started.elapsed()
        );
    }

    /// A future instant does wait, and not much longer than the interval.
    #[tokio::test]
    async fn a_future_instant_waits() {
        let clock = MonotonicExitClock::new();
        let soon = clock.now() + chrono::Duration::milliseconds(120);

        let started = std::time::Instant::now();
        clock.wait_until(soon).await;

        assert!(
            started.elapsed() >= Duration::from_millis(100),
            "the wait actually waited: {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "and not longer than the interval: {:?}",
            started.elapsed()
        );
    }

    /// A deadline the test never advances is a wait that never returns.
    ///
    /// That is a deliberate property, asserted by racing the wait against a
    /// timeout: if the wait returned on its own, the select would take the
    /// first arm and this fails. An injected clock that stands still means the
    /// engine is waiting for something only the test can move, which is the
    /// correct behaviour for a test seam and the reason `ManualExitClock` has no
    /// production constructor.
    #[tokio::test]
    async fn an_unadvanced_clock_leaves_the_wait_pending() {
        let clock = ManualExitClock::new(Utc::now());
        let deadline = clock.now() + chrono::Duration::seconds(600);

        tokio::select! {
            () = clock.wait_until(deadline) => panic!(
                "a manual clock nobody advanced must not release the wait"
            ),
            () = tokio::time::sleep(Duration::from_millis(50)) => {}
        }

        assert!(
            clock.now() < deadline,
            "and the deadline has still not arrived"
        );
    }

    /// Advancing past a deadline releases the waiter.
    #[tokio::test]
    async fn advancing_the_clock_releases_a_waiter() {
        let clock = ManualExitClock::new(Utc::now());
        let deadline = clock.now() + chrono::Duration::seconds(600);

        let advanced = tokio::spawn({
            let clock = clock.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                clock.advance(chrono::Duration::seconds(601));
            }
        });

        let started = std::time::Instant::now();
        clock.wait_until(deadline).await;
        advanced.await.expect("the advancer finished");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the advance released the wait, took {:?}",
            started.elapsed()
        );
    }

    /// A stepped-back clock still reports a reading, because a deadline in the
    /// past is overdue rather than impossible.
    #[test]
    fn a_backward_step_is_survivable() {
        let clock = ManualExitClock::new(Utc::now());
        clock.advance(chrono::Duration::seconds(-600));
        let now = clock.now();
        clock.advance(chrono::Duration::seconds(60));
        assert!(clock.now() > now);
    }
}
