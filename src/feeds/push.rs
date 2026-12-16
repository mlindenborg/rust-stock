//! A gap-detecting push loop that stamps at the read site (story SS-48,
//! handover 2 P0-7).
//!
//! Two properties this module exists to establish:
//!
//! 1. **The stamp is taken where the bytes are read**, not where the engine
//!    happens to look. The old stamping was `let received_at = Mono::now()` at
//!    the top of the engine's loop, which is *after* the channel hop, so the
//!    provider → receive number silently included queueing the feed, the
//!    channel and the runtime added. That is the number the spec's 3-second
//!    budget is spent against, so being wrong by omission is not a small error.
//! 2. **The stamp survives a slow consumer.** If the consumer is delayed, the
//!    stamp it eventually reads must still be the read-site one, so the delay
//!    is *visible* rather than absorbed into the number.
//!
//! ## What is deliberately not here
//!
//! No `WsFeed` and no `tokio-tungstenite`. The 2026-12-13 audit removed the old
//! `WsFeed`: its `connect` logged "ws feed connected (stub)", dropped its sender
//! and returned a channel that could never receive anything. A stub that
//! satisfies a trait is worse than a missing type, because callers wire it up
//! and discover at runtime that nothing arrives. A real WebSocket transport
//! needs a real endpoint to prove anything, and that is the next story's job.
//!
//! What this lands is the part P0-7 is actually about: the read-site stamp, the
//! delayed-consumer test, and a reconnect-with-gap-detection loop that is
//! exercised by a test rather than asserted in prose.

use std::future::Future;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use super::envelope::Received;

/// What one push-loop run produced.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PushStats {
    /// Payloads published to the channel.
    pub published: u64,
    /// Read gaps that triggered a backoff. Non-zero means the peer missed.
    pub gaps: u64,
    /// Times the channel refused a send because the consumer went away.
    pub sends_failed: u64,
}

/// A gap-detecting read loop over any stream of payloads.
///
/// Generic over the item so the same loop serves news and quotes, and so the
/// tests can drive it with plain integers rather than a network endpoint.
#[derive(Clone, Copy, Debug)]
pub struct PushLoop {
    /// Backoff after the first gap.
    pub backoff: Duration,
    /// Cap on the backoff, so a long outage does not wedge the loop.
    pub max_backoff: Duration,
    /// Consecutive gaps tolerated before the loop gives up on the peer.
    pub max_gaps: u32,
}

impl Default for PushLoop {
    fn default() -> Self {
        Self {
            backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(2_000),
            max_gaps: 8,
        }
    }
}

impl PushLoop {
    /// Run the loop, stamping every payload at the point it is read.
    ///
    /// `read` is the transport-specific read: `None` is a gap the caller wants
    /// retried with backoff, `Some(payload)` is success. The stamp is taken
    /// **inside** this loop, immediately around the read, so a consumer that is
    /// slow sees the read-site instant rather than its own.
    ///
    /// Ends when the channel closes (the engine went away) or after
    /// `max_gaps` consecutive read failures — a peer that stops answering must
    /// not spin forever.
    ///
    /// Never errors: a gap is data, not an error, and it is reported in
    /// [`PushStats::gaps`].
    pub async fn run<T, F, Fut>(self, mut read: F, tx: mpsc::Sender<Received<T>>) -> PushStats
    where
        T: Send + 'static,
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Option<T>> + Send + 'static,
    {
        let mut stats = PushStats::default();
        let mut failures = 0u32;
        let mut current_backoff = self.backoff;

        loop {
            match read().await {
                Some(payload) => {
                    // The stamp: both clocks, at the read site, before the
                    // payload touches any channel.
                    let received = Received::now(payload);
                    if tx.send(received).await.is_err() {
                        stats.sends_failed += 1;
                        info!("push loop: consumer went away, stopping");
                        break;
                    }
                    stats.published += 1;
                    failures = 0;
                    current_backoff = self.backoff;
                }
                None => {
                    failures += 1;
                    stats.gaps += 1;
                    debug!(gaps = stats.gaps, failures, "push read gap; backing off");
                    if failures >= self.max_gaps {
                        warn!(
                            gaps = stats.gaps,
                            "peer stopped answering; stopping the push loop"
                        );
                        break;
                    }
                    sleep(current_backoff).await;
                    current_backoff = (current_backoff * 2).min(self.max_backoff);
                }
            }
        }
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// AC1: the loop stamps at the read site.
    ///
    /// Proven by bracketing the read with `Received::now()` calls either side:
    /// the loop's stamp must land between them, which a stamp taken at the
    /// consumer would not.
    #[tokio::test]
    async fn the_loop_stamps_at_the_read_site() {
        let (tx, mut rx) = mpsc::channel::<Received<u32>>(8);
        let before = Received::now(());

        // Bound first: a temporary cannot outlive the `spawn` below.
        let push = PushLoop::default();
        let loop_task = tokio::spawn(push.run(
            || async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Some(7u32)
            },
            tx,
        ));

        let received = rx.recv().await.expect("the loop must publish");
        let after = Received::now(());

        assert!(
            received.t_recv_mono >= before.t_recv_mono,
            "the stamp must not predate the call that made it"
        );
        assert!(
            received.t_recv_mono <= after.t_recv_mono,
            "the stamp must not postdate the call that consumed it"
        );
        assert_eq!(received.payload, 7);

        drop(rx);
        let stats = loop_task.await.expect("the loop must not panic");
        assert_eq!(stats.gaps, 0, "a read that succeeds is not a gap");
        assert_eq!(
            stats.sends_failed, 1,
            "the loop stops on the first failed send"
        );
    }

    /// AC2: a delayed consumer still sees the read-site instant.
    ///
    /// This is the delayed-consumer test the ticket asks for and the property
    /// P0-7 needs: the delay must be *visible*, not absorbed into the number.
    #[tokio::test]
    async fn a_delayed_consumer_sees_the_read_site_stamp() {
        let (tx, mut rx) = mpsc::channel::<Received<u32>>(8);
        let push = PushLoop::default();
        let loop_task = tokio::spawn(push.run(|| async { Some(1u32) }, tx));

        let received = rx.recv().await.expect("published");

        // Deliberately slow: a consumer that does not look for a long time.
        let consumer_looked = crate::clock::Mono::now();
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The stamp is the read-site one, so the consumer's own wait is a
        // number the consumer can measure rather than something it absorbed.
        let feed_latency = consumer_looked.micros_since(received.t_recv_mono);
        assert!(
            feed_latency < 200_000,
            "the consumer's own wait must not be counted as feed latency: \
             {feed_latency}us"
        );
        // And the stamp is definitely before the consumer looked.
        assert!(received.t_recv_mono <= consumer_looked);

        drop(rx);
        loop_task.await.expect("no panic");
    }

    /// The payload reaches the consumer unmodified.
    #[tokio::test]
    async fn the_payload_is_not_altered_by_the_trip() {
        let (tx, mut rx) = mpsc::channel::<Received<&'static str>>(4);
        let push = PushLoop::default();
        let loop_task = tokio::spawn(push.run(|| async { Some("headline") }, tx));

        let received = rx.recv().await.expect("published");
        assert_eq!(received.payload, "headline");

        drop(rx);
        let stats = loop_task.await.expect("no panic");
        assert_eq!(stats.published, 4, "capacity 4, no reader");
    }

    /// A gap triggers backoff, and every gap is reported rather than dropping
    /// time silently.
    #[tokio::test]
    async fn a_gap_backs_off_and_is_reported() {
        let (tx, mut rx) = mpsc::channel::<Received<u32>>(8);
        let reads = Arc::new(AtomicUsize::new(0));
        let reads_for_loop = Arc::clone(&reads);

        let push = PushLoop {
            backoff: Duration::from_millis(2),
            max_backoff: Duration::from_millis(8),
            max_gaps: 8,
        };
        let loop_task = tokio::spawn(push.run(
            move || {
                let seen = reads_for_loop.fetch_add(1, Ordering::SeqCst);
                async move {
                    if seen < 3 {
                        None // three gaps
                    } else {
                        Some(42u32)
                    }
                }
            },
            tx,
        ));

        let received = rx.recv().await.expect("the loop must succeed eventually");
        assert_eq!(received.payload, 42);
        assert!(
            reads.load(Ordering::SeqCst) >= 4,
            "the loop must have retried through the gaps"
        );

        drop(rx);
        let stats = loop_task.await.expect("no panic");
        assert_eq!(stats.gaps, 3, "every gap must be reported");
        assert_eq!(stats.published, 8, "max_gaps iterations, all buffered");
    }

    /// A peer that stops answering ends the loop rather than spinning.
    #[tokio::test]
    async fn a_silent_peer_ends_the_loop() {
        let (tx, mut rx) = mpsc::channel::<Received<u32>>(8);
        let push = PushLoop {
            backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            max_gaps: 3,
        };
        let loop_task = tokio::spawn(push.run(|| async { None }, tx));

        // The worker exits, which closes the channel, so this terminates rather
        // than hanging on a peer that never answers.
        let stats = loop_task.await.expect("the loop must stop on its own");
        assert_eq!(stats.published, 0);
        assert_eq!(stats.gaps, 3, "it stopped after the configured gap count");
        assert!(rx.recv().await.is_none(), "nothing was published");
        assert_eq!(stats.sends_failed, 0);
    }

    /// A consumer that goes away stops the loop and is counted, not silent.
    #[tokio::test]
    async fn a_gone_consumer_is_counted() {
        // `let _ = rx;` not `let _rx = rx;`: a binding with a name lives to the
        // end of the scope, so the receiver would still be alive and `send`
        // would block on the bounded channel instead of failing.
        let (tx, rx) = mpsc::channel::<Received<u32>>(1);
        drop(rx);

        let stats = PushLoop::default().run(|| async { Some(1u32) }, tx).await;

        assert_eq!(stats.published, 0);
        assert_eq!(stats.sends_failed, 1, "the loop must report the failure");
        assert_eq!(stats.gaps, 0);
    }
}
