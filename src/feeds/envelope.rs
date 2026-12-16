//! The `Received<T>` envelope: a payload stamped **where the bytes were read**
//! (story SS-48, handover 2 P0-7).
//!
//! The engine used to do `let received_at = Mono::now()` at the top of its loop,
//! which is *after* the channel hop from the feed. Everything downstream then
//! measured itself against "when the engine happened to look", so the number
//! that should have been provider → receive silently included whatever queueing
//! the feed, the channel and the runtime added. That is the number the spec's
//! 3-second budget is spent against, so being wrong by omission is not a small
//! error.
//!
//! With this envelope the feed stamps at the read site, and the consumer reads
//! `payload.t_recv_mono` instead of calling the clock itself. The stamps are
//! *identical in kind* to what the engine used (a [`Mono`]), so existing
//! arithmetic still works — but they now point at the provider, not the loop.
//!
//! ## Why both clocks
//!
//! `t_wall_ms` is a Unix epoch reading and `t_recv_mono` is monotonic. They
//! answer different questions: the wall clock is what a human and a provider
//! agree on (and what makes hour-by-hour reports possible), the monotonic clock
//! is what duration arithmetic must use because NTP can step the wall clock
//! backwards mid-session (SS-5). Carrying both means neither has to be guessed
//! from the other.

use crate::clock::{Mono, wall_now_ms};

/// One payload with the moment it was read off the wire attached.
///
/// Generic over `T` so news and quotes share one envelope rather than each
/// growing their own pair of timestamps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Received<T> {
    /// What the provider sent.
    pub payload: T,
    /// Unix epoch milliseconds at the read site. For reports and human
    /// comparison against the provider's own timestamps.
    pub t_wall_ms: i64,
    /// Monotonic reading at the read site. For duration arithmetic.
    pub t_recv_mono: Mono,
}

impl<T> Received<T> {
    /// Stamp `payload` with both clocks, read now.
    ///
    /// Call this **at the read site** — inside the feed's read loop, before the
    /// payload touches a channel. That is the whole point.
    #[must_use]
    pub fn now(payload: T) -> Self {
        Self {
            payload,
            t_wall_ms: wall_now_ms(),
            t_recv_mono: Mono::now(),
        }
    }

    /// Stamp `payload` with explicit stamps.
    ///
    /// Exists for tests, where a real clock would make the assertion a
    /// tautology. A test that calls `now()` and then asserts "the stamp is
    /// recent" proves nothing; a test that hands in a known stamp proves the
    /// stamp survives the trip.
    #[must_use]
    pub fn at(payload: T, t_wall_ms: i64, t_recv_mono: Mono) -> Self {
        Self {
            payload,
            t_wall_ms,
            t_recv_mono,
        }
    }

    /// The payload, dropping the stamps.
    pub fn into_inner(self) -> T {
        self.payload
    }

    /// Microseconds between the read site and `later`.
    ///
    /// The honest form of "how long did this take": from when the bytes were
    /// read, not from when the engine looked.
    #[must_use]
    pub fn micros_since(&self, later: Mono) -> u64 {
        later.micros_since(self.t_recv_mono)
    }
}

/// A news payload stamped at the read site.
///
/// Kept with no caller yet: the news feed is the first consumer this story
/// wires, and spelling the alias at the `mod.rs` boundary keeps the generic
/// from leaking into every signature. Delete with the caller.
pub type ReceivedNews = Received<crate::model::NewsEvent>;
/// A quote stamped at the read site.
pub type ReceivedQuote = Received<crate::model::Quote>;

#[cfg(test)]
mod tests {
    use super::*;

    /// The stamp the feed writes is the stamp the consumer reads.
    ///
    /// This is the property P0-7 needs: the value must survive the trip rather
    /// than being re-derived on arrival.
    #[test]
    fn the_read_site_stamp_survives_the_trip() {
        let read_at = Mono::now();
        let wall = wall_now_ms();
        let stamped = Received::at(42u32, wall, read_at);

        assert_eq!(stamped.t_wall_ms, wall);
        assert_eq!(stamped.t_recv_mono, read_at);
        assert_eq!(stamped.into_inner(), 42);
    }

    /// `now()` stamps with both clocks at once, so they describe the same
    /// instant rather than two moments either side of some work.
    #[test]
    fn now_stamps_both_clocks_together() {
        let before = Mono::now();
        let wall_before = wall_now_ms();
        let received = Received::now("payload");
        let after = Mono::now();

        assert!(
            received.t_recv_mono >= before && received.t_recv_mono <= after,
            "the monotonic stamp must sit between the two readings around the call"
        );
        assert!(
            received.t_wall_ms >= wall_before,
            "the wall stamp must not regress"
        );
    }

    /// A wall-clock reading is epoch milliseconds, which is what makes
    /// hour-by-hour reports possible at all.
    #[test]
    fn the_wall_stamp_is_epoch_ms() {
        let received = Received::now(0u8);
        // Any plausible epoch-ms reading for 2026 is past 1.7e12 ms.
        assert!(
            received.t_wall_ms > 1_700_000_000_000,
            "got {} which does not look like epoch ms",
            received.t_wall_ms
        );
    }

    /// Duration arithmetic works off the read-site stamp, not the arrival.
    #[test]
    fn micros_since_measures_from_the_read_site() {
        let read_at = Mono::now();
        let received = Received::at("payload", wall_now_ms(), read_at);

        let later = Mono::now();
        // The measurement must be non-negative and bounded by the real time
        // that passed between the two reads.
        let micros = received.micros_since(later);
        assert!(
            micros < 1_000_000,
            "two adjacent reads must be well under a second apart, got {micros}us"
        );
    }

    /// `at()` lets a test pin a known stamp, which is what makes the assertion
    /// above meaningful rather than a restatement of `now()`.
    #[test]
    fn at_pins_a_known_stamp() {
        let known_wall = 1_772_000_000_000i64;

        let received = Received::at("payload", known_wall, Mono::now());

        assert_eq!(received.t_wall_ms, known_wall);
        assert_eq!(received.into_inner(), "payload");
    }
}
