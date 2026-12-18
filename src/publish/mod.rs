//! The engine's outbound event publisher (story SS-37 / W1, handover 2 §4).
//!
//! ## Why this exists
//!
//! There was no way to observe the engine while it ran. A text report printed
//! once by `--sim`, a Prometheus renderer that was never served, `tracing` logs
//! and JSONL capture — none of them a stream a UI could subscribe to.
//!
//! ## The design rule that shapes every line here
//!
//! **A slow reader must never slow a decision.** That is the whole reason W1 is
//! its own story rather than folded into W3: if the engine awaited a subscriber,
//! one idle browser would stall the trading loop. So the channel is a bounded
//! **drop-oldest** broadcast, and publishing is a fire-and-forget call that never
//! awaits.
//!
//! ## Why dropping is counted rather than silent
//!
//! A dropped event is invisible by definition, so a subscriber that sees a gap
//! has no way to know it is a gap. The publisher counts every drop, so "events
//! lost" is a number an operator can read rather than an inference from a hole
//! in the stream. Promoting it to a Prometheus gauge is W2's job, and it needs
//! T11's metrics rewrite to do it — here it is a counter on the publisher.
//!
//! ## What is deliberately not here
//!
//! No HTTP, no WebSocket, no browser. Those are W2 and W3. One envelope member
//! the story's bullet list mentions is also absent, for the same reason: nothing
//! yet produces the value, and inventing a field for it would put placeholder
//! data on a wire.
//!
//! - **Per-stage latency.** The engine reports a session's percentiles after the
//!   fact, not a per-event per-stage breakdown to hand to a live row. That is a
//!   change to the engine's own instrumentation, not to this channel.
//!
//! **`Score` was the other one.** It was absent here because the scoring stage
//! was not wired into the engine (D7), so there was no score to publish. SS-71
//! wired it, and the score now rides on every scored decision.
//!
//! ## What the engine publishes
//!
//! Decisions, from SS-71 on: one [`EngineEvent::scored_decision`] per event that
//! reached the scorer, carrying the score and the measured per-event decision
//! time. Orders and fills are *not* published yet (D13): they are produced on
//! the execution task's ack path, and wiring those is the remaining half of that
//! deviation. A reader attached today therefore sees decisions and no orders,
//! which is the honest state rather than an order event nobody emits.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::scoring::Score;

/// The default channel capacity.
///
/// Bounded on purpose. A channel that grows without limit is a memory leak with
/// a slow reader at the far end.
pub const DEFAULT_CAPACITY: usize = 1_024;

/// One event as it goes out over the wire.
///
/// Deliberately small. Everything a UI needs to render a row: which symbol, when
/// it happened, what the engine decided, and the numbers behind the decision.
/// Anything a subscriber wants beyond this can read the audit store, which is
/// the durable record — this is the live view, not the ledger.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EngineEvent {
    /// When the engine emitted this, in epoch milliseconds.
    pub emitted_at_ms: i64,
    /// Which symbol this event is about.
    pub symbol: String,
    /// The event the engine was reacting to, when there was one.
    #[serde(default)]
    pub event_id: Option<Uuid>,
    /// What kind of event this is.
    pub kind: EngineEventKind,
}

/// What kind of `EngineEvent` this is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EngineEventKind {
    /// A decision, with its reason code and detail.
    Decision {
        /// The stable reason code, e.g. `SIGNAL_OK`.
        reason_code: String,
        /// The detail string the engine recorded.
        detail: String,
        /// Whether the evaluator decided to act.
        buy: bool,
        /// The event's headline, when the log carries it.
        #[serde(default)]
        headline: Option<String>,
        /// The score the backend produced, when the event was scored (SS-71).
        ///
        /// `None` when the event was never scored — a rejected symbol never
        /// reaches the scorer — and that is different from a backend that ran
        /// and failed, which is a `ScoreOutcome::Error` and therefore also
        /// absent. Both mean "no score", and none of them means "no edge".
        #[serde(default)]
        score: Option<Box<Score>>,
        /// Total time this event took from receive to decision, in microseconds
        /// (SS-71).
        ///
        /// Per-event, not a session percentile: the whole point is that a live
        /// view can show one row's number rather than an average. `None` when
        /// the engine did not measure this one.
        #[serde(default)]
        decision_us: Option<u64>,
    },
    /// An order was submitted.
    Order {
        /// The order's id, as the idempotency key.
        order_id: Uuid,
        /// Which side.
        side: String,
        /// How many shares.
        quantity: u32,
    },
    /// A position closed, with the realised result.
    Fill {
        /// The order that produced the close.
        order_id: Uuid,
        /// The fill price.
        price: f64,
        /// Net P&L, in the order's currency.
        net_pnl: f64,
        /// The currency the P&L is expressed in.
        currency: String,
    },
}

impl EngineEvent {
    /// A decision event.
    #[must_use]
    pub fn decision(
        symbol: &str,
        event_id: Uuid,
        reason_code: impl Into<String>,
        detail: impl Into<String>,
        buy: bool,
        headline: Option<String>,
    ) -> Self {
        Self {
            emitted_at_ms: chrono::Utc::now().timestamp_millis(),
            symbol: symbol.to_string(),
            event_id: Some(event_id),
            kind: EngineEventKind::Decision {
                reason_code: reason_code.into(),
                detail: detail.into(),
                buy,
                headline,
                score: None,
                decision_us: None,
            },
        }
    }

    /// A decision event carrying the score and the measured decision time (SS-71).
    ///
    /// The additive half of [`Self::decision`]: everything `decision` records,
    /// plus what the scorer produced and how long the whole event took. A
    /// subscriber reading only the older fields sees exactly the same row.
    ///
    /// Eight arguments, which is one past clippy's limit. The parameter list is
    /// the row's shape — every caller supplies every field of
    /// `EngineEventKind::Decision` — so the alternative is a parameter struct
    /// with one constructor as its caller, which would add a type to save a
    /// lint. Grouping them is the right call the moment a *second* constructor
    /// needs the same set.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn scored_decision(
        symbol: &str,
        event_id: Uuid,
        reason_code: impl Into<String>,
        detail: impl Into<String>,
        buy: bool,
        headline: Option<String>,
        score: Option<Score>,
        decision_us: u64,
    ) -> Self {
        Self {
            emitted_at_ms: chrono::Utc::now().timestamp_millis(),
            symbol: symbol.to_string(),
            event_id: Some(event_id),
            kind: EngineEventKind::Decision {
                reason_code: reason_code.into(),
                detail: detail.into(),
                buy,
                headline,
                score: score.map(Box::new),
                decision_us: Some(decision_us),
            },
        }
    }

    /// The score on a decision event, when there is one.
    #[must_use]
    pub fn score(&self) -> Option<&Score> {
        match &self.kind {
            EngineEventKind::Decision { score, .. } => score.as_deref(),
            _ => None,
        }
    }

    /// The measured decision time on a decision event, in microseconds.
    #[must_use]
    pub fn decision_us(&self) -> Option<u64> {
        match &self.kind {
            EngineEventKind::Decision { decision_us, .. } => *decision_us,
            _ => None,
        }
    }

    /// An order event.
    #[must_use]
    pub fn order(
        symbol: &str,
        event_id: Option<Uuid>,
        order_id: Uuid,
        side: &str,
        quantity: u32,
    ) -> Self {
        Self {
            emitted_at_ms: chrono::Utc::now().timestamp_millis(),
            symbol: symbol.to_string(),
            event_id,
            kind: EngineEventKind::Order {
                order_id,
                side: side.to_string(),
                quantity,
            },
        }
    }

    /// A fill event, i.e. a position that closed with a realised result.
    #[must_use]
    pub fn fill(
        symbol: &str,
        event_id: Option<Uuid>,
        order_id: Uuid,
        price: f64,
        net_pnl: f64,
        currency: &str,
    ) -> Self {
        Self {
            emitted_at_ms: chrono::Utc::now().timestamp_millis(),
            symbol: symbol.to_string(),
            event_id,
            kind: EngineEventKind::Fill {
                order_id,
                price,
                net_pnl,
                currency: currency.to_string(),
            },
        }
    }
}

/// Alias for the registry of live subscriber cursors.
type Cursors = Arc<std::sync::Mutex<Vec<Arc<AtomicU64>>>>;

/// The publisher: one handle, many subscribers, and a drop counter.
///
/// Cloneable because the engine holds one and each subscriber gets one; the
/// counters are shared, so the totals are true across all of them.
///
/// ## Why the drop counter is not `send`'s result
///
/// `tokio::sync::broadcast` is a drop-oldest ring whose `send` **silently
/// overwrites the oldest slot** when a reader has fallen behind; it only returns
/// `Err` when there are no receivers at all. A publisher that counted drops by
/// watching `send` would report zero for a subscriber that missed everything,
/// which is exactly the "losing events is visible" requirement this story exists
/// to satisfy — and my first draft did precisely that.
///
/// So the publisher tracks its own monotonic write position, and every
/// [`Subscriber`] tracks where it has read to. On publish, each subscriber left
/// more than a capacity behind is charged the difference, which is the number of
/// events tokio has already overwritten on its behalf. Because that arithmetic
/// is exact, the counter can never double count and never miss a drop.
///
/// The publisher deliberately holds **no** receiver: a receiver kept alive here
/// would keep `send` returning `Ok` after every real reader had gone, so
/// "publishing into the void" would look like delivery.
#[derive(Clone, Debug)]
pub struct EventPublisher {
    tx: broadcast::Sender<EngineEvent>,
    /// Monotonic count of events handed to the ring.
    written: Arc<AtomicU64>,
    /// Monotonic count of events no reader will ever see.
    dropped: Arc<AtomicU64>,
    /// The ring's capacity, so lag can be measured in events.
    capacity: usize,
    /// Every live subscriber's read position, so publish can charge drops.
    cursors: Cursors,
}

impl EventPublisher {
    /// Build a publisher with the default capacity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }

    /// Build a publisher with a specific capacity.
    ///
    /// A capacity of zero is raised to one: a zero-capacity ring drops
    /// everything before any subscriber can read, which would look like a
    /// broken engine rather than a mis-configured channel.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        let (tx, _rx) = broadcast::channel(capacity);
        Self {
            tx,
            written: Arc::new(AtomicU64::new(0)),
            dropped: Arc::new(AtomicU64::new(0)),
            capacity,
            cursors: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// The cursor registry, with poisoning recovered rather than propagated.
    ///
    /// The registry holds nothing but per-reader counters, and no code path
    /// panics while holding it, so poison should be unreachable. If it ever
    /// happens, the data is still exactly what it was before the panic, and
    /// taking it is sound. Panicking in the engine's publish path is not an
    /// option — an unwound engine makes no decisions at all, which is a far
    /// worse outcome than a lock that was held during someone else's panic.
    fn cursors(&self) -> std::sync::MutexGuard<'_, Vec<Arc<AtomicU64>>> {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Subscribe. Each subscriber gets its own cursor, so one slow reader
    /// cannot hold up another.
    ///
    /// A cursor starts at the current write position: a reader that subscribes
    /// now is only ever charged for events published after it arrived.
    #[must_use]
    pub fn subscribe(&self) -> Subscriber {
        let cursor = Arc::new(AtomicU64::new(self.written.load(Ordering::Relaxed)));
        self.cursors().push(Arc::clone(&cursor));
        Subscriber {
            rx: self.tx.subscribe(),
            cursor,
            cursors: Arc::clone(&self.cursors),
        }
    }

    /// Publish an event. Never blocks, never awaits.
    ///
    /// `send` is a non-blocking ring write; the only thing this method does
    /// besides it is read a few counters and take a lock over a two-element
    /// vector. There is no `await` anywhere on this path.
    ///
    /// Returns nothing on purpose: what happened is recorded in
    /// [`EventPublisher::dropped`], and a return value the engine would discard
    /// at every call site is a `let _ =` on the hot path and a second source of
    /// truth.
    pub fn publish(&self, event: EngineEvent) {
        let written = self.written.fetch_add(1, Ordering::Relaxed) + 1;
        // `Err` means every real subscriber is gone, which is a drop of exactly
        // the same kind as an overwritten event and is counted the same way.
        if self.tx.send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // Charge every subscriber tokio has silently overwritten for. Events are
        // numbered 1..=written, so the oldest still addressable one is
        // `written - capacity`; a reader that has consumed fewer than that has
        // lost precisely the difference.
        let oldest_kept = written.saturating_sub(self.capacity as u64);
        let mut cursors = self.cursors();
        let mut lost = 0u64;
        for cursor in cursors.iter_mut() {
            let read = cursor.load(Ordering::Relaxed);
            if read < oldest_kept {
                lost += oldest_kept - read;
                cursor.store(oldest_kept, Ordering::Relaxed);
            }
        }
        if lost > 0 {
            self.dropped.fetch_add(lost, Ordering::Relaxed);
        }
    }

    /// Total events published, dropped or not.
    #[must_use]
    pub fn published(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// Total events dropped, so a gap in the stream is countable.
    ///
    /// Counted per event, per reader that lost it: two subscribers that both miss
    /// the same burst each add their own hole to the total.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// How many events are still readable from the ring.
    ///
    /// The direct measurement that a bounded channel is bounded: after a burst
    /// this is at most [`EventPublisher::capacity`].
    #[must_use]
    pub fn tx_len(&self) -> usize {
        self.tx.len()
    }

    /// How many subscribers are currently attached.
    ///
    /// Accurate precisely because the publisher holds no receiver of its own.
    #[must_use]
    pub fn subscriber_count(&self) -> usize {
        self.tx.receiver_count()
    }

    /// The ring's capacity, so a caller can size its own buffer.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }
}

impl Default for EventPublisher {
    fn default() -> Self {
        Self::new()
    }
}

/// One subscribed reader, with its own cursor into the ring.
///
/// The cursor is what makes the drop counter honest: without it the publisher
/// would have to guess whether a silent reader had fallen behind. Every read
/// advances it, and dropping the `Subscriber` unregisters it so the publisher
/// stops charging a reader that no longer exists.
///
/// ## Why reads are explicit rather than a plain receiver
///
/// A bare `broadcast::Receiver` reports `Lagged(n)` on read, but only to the
/// reader that read too late — and only once that reader got around to reading.
/// A drop counter that depends on the loser reporting its own loss is not a drop
/// counter; it is a self-report. The publisher charges at publish time, so the
/// number exists even if every reader is gone.
#[derive(Debug)]
pub struct Subscriber {
    rx: broadcast::Receiver<EngineEvent>,
    cursor: Arc<AtomicU64>,
    cursors: Cursors,
}

impl Subscriber {
    /// The next event, if one is already buffered.
    ///
    /// A `Lagged` error means tokio overwrote events for this reader; the
    /// publisher has already counted them, so this returns the error without
    /// counting again.
    pub fn try_recv(&mut self) -> Result<EngineEvent, broadcast::error::TryRecvError> {
        match self.rx.try_recv() {
            Ok(event) => {
                self.cursor.fetch_add(1, Ordering::Relaxed);
                Ok(event)
            }
            Err(err) => Err(err),
        }
    }

    /// The next event, waiting for one if none is buffered yet.
    ///
    /// This is the only awaiting call in the whole module, and it sits on the
    /// subscriber's side of the boundary — the engine never calls it.
    pub async fn recv(&mut self) -> Result<EngineEvent, broadcast::error::RecvError> {
        match self.rx.recv().await {
            Ok(event) => {
                self.cursor.fetch_add(1, Ordering::Relaxed);
                Ok(event)
            }
            Err(err) => Err(err),
        }
    }

    /// How many events this reader has accounted for: taken from the ring, or
    /// skips it past.
    ///
    /// Exposed so a reader can tell whether it is current by comparing against
    /// [`EventPublisher::published`].
    #[must_use]
    pub fn position(&self) -> u64 {
        self.cursor.load(Ordering::Relaxed)
    }
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        // Recovering a poisoned lock here too, and for the same reason: a panic
        // in a drop handler during unwinding aborts the process.
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|c| !Arc::ptr_eq(c, &self.cursor));
        // `rx` is dropped with `self`, which is what lets `send` start reporting
        // "no subscribers" again.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decision() -> EngineEvent {
        EngineEvent::decision(
            "NOVO-B",
            Uuid::new_v4(),
            "SIGNAL_OK",
            "sentiment POSITIVE",
            true,
            Some("Novo beats".into()),
        )
    }

    /// Drain a subscriber, tolerating the `Lagged` error tokio reports once when
    /// events have already been overwritten.
    ///
    /// That error is the reader's copy of a loss the publisher has already
    /// counted, so it is skipped rather than treated as the end of the stream —
    /// stopping on it would undercount what a reader actually received.
    fn drain(subscriber: &mut Subscriber) -> usize {
        let mut drained = 0;
        loop {
            match subscriber.try_recv() {
                Ok(_) => drained += 1,
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        drained
    }

    /// AC1: a subscriber that never reads does not stall the publisher, and the
    /// drop counter rises rather than going quiet.
    ///
    /// This test is the reason the publisher tracks its own write position. The
    /// first draft asserted `dropped() > 0` and failed, because
    /// `tokio::sync::broadcast`'s `send` returns `Ok` while silently overwriting
    /// the oldest slot: a counter built on `send`'s result reports zero drops for
    /// a reader that missed every event.
    #[tokio::test]
    async fn a_slow_subscriber_causes_a_counted_drop() {
        let capacity = 4;
        let publisher = EventPublisher::with_capacity(capacity);
        let _subscriber = publisher.subscribe();

        // Deliberately never read from `_subscriber`: this is the slow reader.
        for _ in 0..capacity * 2 {
            publisher.publish(decision());
        }

        // Every publish returned without waiting on the reader, and the half that
        // no reader can ever see is now a number.
        assert_eq!(publisher.published(), (capacity * 2) as u64);
        assert_eq!(
            publisher.dropped(),
            capacity as u64,
            "the overflowed half is the drop, got {}",
            publisher.dropped()
        );
    }

    /// AC1, the other direction: with nobody listening at all, the drop is
    /// counted too. This works only because the publisher holds no receiver of
    /// its own, which would otherwise keep `send` returning `Ok` forever.
    #[tokio::test]
    async fn no_subscribers_is_also_a_drop() {
        let publisher = EventPublisher::with_capacity(8);

        publisher.publish(decision());

        assert_eq!(publisher.dropped(), 1);
        assert_eq!(publisher.subscriber_count(), 0);
    }

    /// AC2: a bounded ring never grows past its capacity under a burst.
    #[tokio::test]
    async fn a_burst_never_grows_the_ring_past_its_capacity() {
        let capacity = 4;
        let publisher = EventPublisher::with_capacity(capacity);
        let _subscriber = publisher.subscribe();

        // Well past capacity, so any growth would be visible.
        for _ in 0..capacity * 10 {
            publisher.publish(decision());
        }

        // `send` succeeded every time — the bound is enforced by dropping, not by
        // blocking the caller or by failing at it.
        assert_eq!(publisher.published(), (capacity * 10) as u64);
        assert_eq!(
            publisher.dropped(),
            (capacity * 9) as u64,
            "everything past the first capacity is a drop, got {}",
            publisher.dropped()
        );
        // And what survived is exactly one ring's worth.
        assert_eq!(publisher.tx_len(), capacity);
    }

    /// AC2, with a reader that keeps up: nothing is dropped, and nothing grows.
    #[tokio::test]
    async fn a_fast_reader_loses_nothing() {
        let capacity = 8;
        let publisher = EventPublisher::with_capacity(capacity);
        let mut subscriber = publisher.subscribe();

        for _ in 0..5 {
            publisher.publish(decision());
        }
        for _ in 0..5 {
            assert!(
                subscriber.try_recv().is_ok(),
                "a fast reader must still be able to read"
            );
        }

        assert_eq!(publisher.dropped(), 0, "a fast reader must not lose events");
        assert_eq!(subscriber.position(), 5);
        assert_eq!(publisher.tx_len(), 0);
    }

    /// AC1, stated as the ticket states it: a slow subscriber must not change
    /// what the publisher does. Publishing into a full buffer with a stalled
    /// reader returns every time, and does so in constant work.
    #[tokio::test]
    async fn publishing_returns_even_when_nothing_is_reading() {
        let capacity = 1;
        let publisher = EventPublisher::with_capacity(capacity);
        let _subscriber = publisher.subscribe();

        // Fill the buffer, then publish again with no drain: this returns.
        for _ in 0..3 {
            publisher.publish(decision());
        }

        assert_eq!(publisher.published(), 3);
        assert!(publisher.dropped() >= 1);
    }

    /// Each subscriber has its own cursor, so one slow reader does not hold up
    /// a fast one — and only the slow one is charged.
    #[tokio::test]
    async fn subscribers_have_independent_cursors() {
        let capacity = 16;
        let publisher = EventPublisher::with_capacity(capacity);
        let mut slow = publisher.subscribe();
        let mut fast = publisher.subscribe();

        publisher.publish(decision());

        // The fast reader drains; the slow one does not read yet.
        assert!(fast.try_recv().is_ok());
        assert_eq!(publisher.subscriber_count(), 2);
        // And the slow one still has its own copy waiting.
        assert!(slow.try_recv().is_ok());
        assert_eq!(publisher.dropped(), 0);
    }

    /// A reader that goes away stops being charged, and stops being counted.
    #[tokio::test]
    async fn a_gone_subscriber_is_not_charged_forever() {
        let publisher = EventPublisher::with_capacity(8);
        let subscriber = publisher.subscribe();
        drop(subscriber);

        assert_eq!(publisher.subscriber_count(), 0);
        // Its drop is charged once, as the no-subscribers case, and then never
        // again: charging a departed reader would inflate the loss figure.
        publisher.publish(decision());
        assert_eq!(publisher.dropped(), 1);
    }

    /// The subscriber that never reads is charged exactly what it missed, not
    /// more: a counter that over-counts would cry wolf about a healthy engine.
    #[tokio::test]
    async fn the_drop_count_is_exact_not_approximate() {
        let capacity = 4;
        let publisher = EventPublisher::with_capacity(capacity);
        let mut subscriber = publisher.subscribe();

        // Eight events, then read: four were overwritten, four survive.
        for _ in 0..8 {
            publisher.publish(decision());
        }
        assert_eq!(publisher.dropped(), 4);

        // tokio reports the gap it skipped on the first read; that number is tokio's
        // own account of the loss, independent of this publisher's arithmetic.
        let first_read = subscriber.try_recv();
        let mut surviving = 0;
        if let Err(broadcast::error::TryRecvError::Lagged(n)) = first_read {
            assert_eq!(
                n, 4,
                "tokio's own lag count must agree with the publisher's drops"
            );
        } else {
            surviving += usize::from(first_read.is_ok());
        }
        while subscriber.try_recv().is_ok() {
            surviving += 1;
        }
        assert_eq!(surviving, 4, "exactly one ring's worth survives");
        // And reading them does not add phantom drops.
        assert_eq!(publisher.dropped(), 4);
    }

    /// An event survives a serialize/deserialize round trip, so the wire format
    /// is a real format that W2 and W3 can build on.
    #[test]
    fn an_event_survives_a_wire_round_trip() {
        let event = decision();

        let json = serde_json::to_string(&event).expect("serialises");
        let back: EngineEvent = serde_json::from_str(&json).expect("deserialises");

        assert_eq!(event, back);
    }

    /// AC2 (SS-71): a scored decision survives the wire *with* its score and
    /// its measured time, so a subscriber reading JSON sees the numbers rather
    /// than the fact that they exist.
    ///
    /// The other half is the additive promise: a payload written before SS-71,
    /// with neither field, still parses — to `None`, not to a failure.
    #[test]
    fn a_scored_decision_survives_the_wire_round_trip() {
        let event = EngineEvent::scored_decision(
            "NOVO-B",
            Uuid::new_v4(),
            "SIGNAL_OK",
            "sentiment POSITIVE",
            true,
            Some("Novo beats".into()),
            Some(crate::scoring::Score {
                event_id: Uuid::nil(),
                p_edge: 0.62,
                expected_net_bps: 24.5,
                confidence: 0.71,
                event_type: crate::briefing::EventType::EarningsBeat,
                subject_is_ticker: true,
                model_version: "rules".into(),
                briefing_hash: "sha256:9f86d081884c7d65".into(),
                latency_us: 812,
            }),
            1_234,
        );

        let json = serde_json::to_string(&event).expect("serialises");
        let back: EngineEvent = serde_json::from_str(&json).expect("deserialises");

        assert_eq!(event, back);
        let score = back.score().expect("the score survives the wire");
        assert_eq!(score.p_edge, 0.62);
        assert_eq!(score.expected_net_bps, 24.5);
        assert_eq!(back.decision_us(), Some(1_234));

        // Written before SS-71: no score, no decision time, and still a row.
        let legacy = r#"{"emitted_at_ms":0,"symbol":"NOVO-B","kind":{"kind":"decision","reason_code":"SIGNAL_OK","detail":"sentiment POSITIVE","buy":true}}"#;
        let back: EngineEvent =
            serde_json::from_str(legacy).expect("an older payload must still parse");
        assert_eq!(back.score(), None);
        assert_eq!(back.decision_us(), None);
    }

    /// A zero capacity is raised to one rather than dropping everything, which
    /// would look like a broken engine instead of a mis-configured channel.
    #[test]
    fn a_zero_capacity_is_raised_to_one() {
        let publisher = EventPublisher::with_capacity(0);
        assert_eq!(publisher.capacity(), 1);
    }

    /// The risky path: lag, then read what survived, then lag again.
    ///
    /// This is where the accounting could double count or undercount, because a
    /// reader that falls behind, catches up and falls behind again exercises the
    /// cursor in both directions. The publisher's charge and tokio's own lag
    /// report must still agree at every step.
    #[tokio::test]
    async fn lag_then_catch_up_then_lag_again_is_still_exact() {
        let capacity = 4;
        let publisher = EventPublisher::with_capacity(capacity);
        let mut subscriber = publisher.subscribe();

        // First burst: fall a full capacity behind, then drain everything that
        // survived. The lag report and the charge must match.
        for _ in 0..capacity * 2 {
            publisher.publish(decision());
        }
        assert_eq!(
            drain(&mut subscriber),
            capacity,
            "one ring's worth survives"
        );
        assert_eq!(publisher.dropped(), capacity as u64);
        assert_eq!(subscriber.position(), (capacity * 2) as u64);

        // Second burst, from a caught-up position: no new drops are charged for
        // events the reader already had.
        for _ in 0..capacity {
            publisher.publish(decision());
        }
        assert_eq!(drain(&mut subscriber), capacity);
        assert_eq!(
            publisher.dropped(),
            capacity as u64,
            "a caught-up reader must not be charged again, got {}",
            publisher.dropped()
        );

        // Third burst, without draining: the reader falls behind again, so exactly the
        // new overflow is charged on top of the first — not the whole history.
        // (A burst of only `capacity` here would not overflow at all, because
        // the reader is at the frontier after the drain above.)
        for _ in 0..capacity * 2 {
            publisher.publish(decision());
        }
        assert_eq!(
            publisher.dropped(),
            (capacity * 2) as u64,
            "only the new overflow, not the history again"
        );
        assert_eq!(drain(&mut subscriber), capacity);
        assert_eq!(publisher.dropped(), (capacity * 2) as u64);
        // A reader that has drained everything is at the published frontier,
        // which is the invariant the cursor exists to maintain.
        assert_eq!(subscriber.position(), publisher.published());
    }
}
