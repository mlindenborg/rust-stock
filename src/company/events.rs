//! The company page's event ring (story SS-70 / C1 follow-up).
//!
//! ## Why this exists
//!
//! The detail page's "recent events and scores" section showed only what the
//! finished session report carried: a symbol, a reason code and a detail string.
//! The headline was a named gap, because nothing was subscribing to the stream
//! the engine actually publishes, and `EngineEventKind::Decision` has carried a
//! headline since SS-37.
//!
//! ## Why a ring and not a query
//!
//! The archive is the durable record and the publisher is the live one. A page
//! that read the audit store per request would put a database on the render path
//! and would show a *past* run; a page that keeps the last N events in memory
//! shows what just happened, which is what the section is for. The ticket's own
//! scope rules out the alternative: *a second store for events* is deliberately
//! out of scope, and this ring is not a store — it is the subscriber the page
//! was missing.
//!
//! ## Why the eviction counter is counted here and not read off the publisher
//!
//! The publisher's counter is about the *channel*: events tokio overwrote on a
//! reader's behalf. The ring's is about the *page*: events the ring itself
//! dropped because one instrument kept producing past 50. Those are different
//! losses and adding them would produce a number that means nothing, so they
//! stay apart and a caller shows both.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::DecisionRow;
use crate::publish::{EngineEvent, EngineEventKind};

/// The most events one instrument keeps on its page.
///
/// Bounded, because the page is rendered for anyone who asks and an unbounded
/// deque per instrument is a memory leak with a long-running engine at the far
/// end. 50 is the ticket's number: enough to show a session's worth of activity
/// without becoming a log tail.
pub const PER_INSTRUMENT_LIMIT: usize = 50;

/// The page's subscriber: one bounded deque per instrument.
///
/// Behind a `Mutex` rather than a lock-free structure on purpose. The only
/// writer is one task draining one subscriber and the only readers are request
/// handlers rendering a page, so a `Mutex<HashMap<String, VecDeque<_>>>` is the
/// boring version, it is not on the order path, and §19.5 says benchmark the
/// boring one first.
///
/// What it keeps is the whole published decision, including the `Score` and the
/// measured decision time (SS-71). Both arrive on the event and are copied
/// rather than looked up later: a page that showed a score from a second source
/// would be showing numbers nothing produced.
#[derive(Debug, Default)]
pub struct EventRing {
    /// Newest last, capped at [`PER_INSTRUMENT_LIMIT`].
    per_symbol: Mutex<HashMap<String, VecDeque<DecisionRow>>>,
    /// Events the ring evicted itself, across every instrument.
    evicted: AtomicU64,
}

impl EventRing {
    /// An empty ring.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one published event.
    ///
    /// Synchronous and non-blocking by construction, which is what lets the
    /// publisher stay fire-and-forget: the caller drains a subscriber into this
    /// from a task that may fall behind, and the worst that happens is eviction,
    /// which is counted.
    pub fn record(&self, event: &EngineEvent) {
        let EngineEventKind::Decision {
            reason_code,
            detail,
            buy,
            headline,
            score,
            decision_us,
        } = &event.kind
        else {
            // Orders and fills are not decisions, so they are not decision rows:
            // a fill has no score, no reason code and no decision to show, and
            // turning one into a decision row would mean inventing all three.
            return;
        };

        let row = DecisionRow {
            symbol: event.symbol.clone(),
            reason_code: reason_code.clone(),
            detail: detail.clone(),
            signal_buy: *buy,
            order_placed: false,
            headline: headline.clone(),
            // Copied, not looked up: a score that arrived on this event is this
            // decision's score, and a row with none is one the engine never
            // scored — which is what an event the gates refused publishes.
            score: score.as_deref().cloned(),
            decision_us: *decision_us,
            emitted_at_ms: Some(event.emitted_at_ms),
        };

        let mut per_symbol = self.lock();
        let deque = per_symbol.entry(row.symbol.clone()).or_default();
        if deque.len() == PER_INSTRUMENT_LIMIT {
            deque.pop_front();
            self.evicted.fetch_add(1, Ordering::Relaxed);
        }
        deque.push_back(row);
    }

    /// The most recent `limit` events for `symbol`, oldest first.
    ///
    /// The page renders in arrival order, which is the order a reader expects
    /// for "recent events"; the documents section sorts by publication time
    /// because that is what the archive's point-in-time query returns.
    #[must_use]
    pub fn recent(&self, symbol: &str, limit: usize) -> Vec<DecisionRow> {
        let per_symbol = self.lock();
        let Some(deque) = per_symbol.get(symbol) else {
            return Vec::new();
        };
        deque.iter().rev().take(limit).cloned().collect()
    }

    /// How many events the ring evicted because an instrument kept producing.
    #[must_use]
    pub fn evicted(&self) -> u64 {
        self.evicted.load(Ordering::Relaxed)
    }

    /// How many symbols the ring holds anything for.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether nothing has been recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// The lock, with poisoning recovered rather than propagated.
    ///
    /// A poisoned mutex here would leave the page unable to render at all, which
    /// is a worse failure than the panic that poisoned it. The registry and the
    /// publisher's cursor map both recover for the same reason.
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, VecDeque<DecisionRow>>> {
        self.per_symbol
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use crate::publish::EventPublisher;

    fn decision_event(symbol: &str, headline: Option<&str>) -> EngineEvent {
        EngineEvent::decision(
            symbol,
            Uuid::new_v4(),
            "SIGNAL_OK",
            "sentiment POSITIVE",
            true,
            headline.map(str::to_string),
        )
    }

    /// A decision as the engine publishes one now: scored, and timed.
    ///
    /// The shapes are the rules backend's own, which is what a real run against
    /// the shipped config produces (SS-71's AC1).
    fn scored_decision(symbol: &str, headline: &str) -> EngineEvent {
        EngineEvent::scored_decision(
            symbol,
            Uuid::new_v4(),
            "SIGNAL_OK",
            "sentiment POSITIVE 0.8000 on EARNINGS for NOVO-B",
            true,
            Some(headline.into()),
            Some(crate::scoring::Score {
                event_id: Uuid::new_v4(),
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
        )
    }

    /// A recorded decision carries the headline the publisher had.
    #[test]
    fn a_recorded_decision_keeps_its_headline() {
        let ring = EventRing::new();
        ring.record(&decision_event("NOVO-B", Some("beats earnings")));

        let rows = ring.recent("NOVO-B", 10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].headline.as_deref(), Some("beats earnings"));
        assert_eq!(rows[0].reason_code, "SIGNAL_OK");
        assert!(rows[0].signal_buy);
    }

    /// AC2: the ring keeps the score and the measured decision time the publisher
    /// carries, because those two are the whole of the story's events section.
    ///
    /// A row that lost them would render an em dash and the page would show a
    /// decision with no numbers behind it, which is the gap this story closes.
    #[test]
    fn a_recorded_decision_carries_its_score_and_its_time() {
        let ring = EventRing::new();
        ring.record(&scored_decision("NOVO-B", "beats earnings"));

        let rows = ring.recent("NOVO-B", 10);
        let score = rows[0]
            .score
            .as_ref()
            .expect("the score came with the event");
        assert_eq!(score.p_edge, 0.62);
        assert_eq!(score.expected_net_bps, 24.5);
        assert_eq!(score.confidence, 0.71);
        assert_eq!(rows[0].decision_us, Some(1_234));
    }

    /// An event the gates refused is never scored, so the ring's row carries no
    /// score — and that is not the same as a score of zero, which would read as
    /// "no edge" rather than "not scored".
    #[test]
    fn an_unscored_decision_carries_no_score_at_all() {
        let ring = EventRing::new();
        ring.record(&EngineEvent::scored_decision(
            "NOVO-B",
            Uuid::new_v4(),
            "SENTIMENT_TOO_WEAK",
            "sentiment NEUTRAL 0.0000 below 0.50",
            false,
            Some("rates unchanged".into()),
            None,
            810,
        ));

        let rows = ring.recent("NOVO-B", 10);
        assert!(
            rows[0].score.is_none(),
            "a rejected event has no score, not a zero score"
        );
        // The time is still measured: a rejected event still took time.
        assert_eq!(rows[0].decision_us, Some(810));
    }

    /// The bound is the ticket's number, and the eviction is counted rather
    /// than silent: a page that quietly lost its oldest row would show the last
    /// 50 events as though they were all of them.
    #[test]
    fn the_ring_is_bounded_and_counts_its_evictions() {
        let ring = EventRing::new();
        for i in 0..PER_INSTRUMENT_LIMIT + 10 {
            ring.record(&EngineEvent::decision(
                "NOVO-B",
                Uuid::new_v4(),
                "SIGNAL_OK",
                format!("event {i}"),
                true,
                Some(format!("headline {i}")),
            ));
        }

        let rows = ring.recent("NOVO-B", PER_INSTRUMENT_LIMIT + 10);
        assert_eq!(rows.len(), PER_INSTRUMENT_LIMIT, "the ring holds its bound");
        assert_eq!(ring.evicted(), 10, "and says what it dropped");
        // Newest first for the page, so the reader sees the latest event on top.
        assert_eq!(rows[0].headline.as_deref(), Some("headline 59"));
        assert_eq!(
            rows[PER_INSTRUMENT_LIMIT - 1].headline.as_deref(),
            Some("headline 10")
        );
    }

    /// One instrument's flood does not evict another's events: the bound is per
    /// symbol, which is the only way a single busy ticker can starve the rest.
    #[test]
    fn the_bound_is_per_instrument() {
        let ring = EventRing::new();
        for i in 0..PER_INSTRUMENT_LIMIT + 5 {
            ring.record(&EngineEvent::decision(
                "NOVO-B",
                Uuid::new_v4(),
                "SIGNAL_OK",
                format!("novo {i}"),
                true,
                None,
            ));
        }
        ring.record(&decision_event("DSV", Some("dsv news")));

        assert_eq!(ring.recent("NOVO-B", 100).len(), PER_INSTRUMENT_LIMIT);
        assert_eq!(ring.recent("DSV", 100).len(), 1, "DSV kept its one event");
        assert_eq!(ring.len(), 2);
    }

    /// Orders and fills are not decisions, so they are not decision rows.
    #[test]
    fn orders_and_fills_are_not_decision_rows() {
        let ring = EventRing::new();
        ring.record(&EngineEvent::order("NOVO-B", None, Uuid::nil(), "BUY", 10));
        ring.record(&EngineEvent::fill(
            "NOVO-B",
            None,
            Uuid::nil(),
            100.0,
            1.5,
            "DKK",
        ));

        assert!(ring.is_empty(), "neither produced a decision row");
        assert!(ring.recent("NOVO-B", 10).is_empty());
    }

    /// Recording is synchronous, which is what lets the publisher stay
    /// fire-and-forget. This is the AC5 property stated as a test: a subscriber
    /// that falls behind delays the *ring*, never the publisher.
    #[test]
    fn recording_never_awaits_the_publisher() {
        let publisher = EventPublisher::new();
        let ring = EventRing::new();
        let _subscriber = publisher.subscribe();

        // Far more events than the channel holds, recorded one at a time with
        // no task draining the subscriber in between.
        for i in 0..2_000 {
            publisher.publish(EngineEvent::decision(
                "NOVO-B",
                Uuid::new_v4(),
                "SIGNAL_OK",
                format!("event {i}"),
                true,
                None,
            ));
            ring.record(&EngineEvent::decision(
                "NOVO-B",
                Uuid::new_v4(),
                "SIGNAL_OK",
                format!("event {i}"),
                true,
                None,
            ));
        }

        assert_eq!(publisher.published(), 2_000, "every event went out");
        assert_eq!(
            ring.recent("NOVO-B", 2_000).len(),
            PER_INSTRUMENT_LIMIT,
            "and the page stayed bounded"
        );
    }
}
