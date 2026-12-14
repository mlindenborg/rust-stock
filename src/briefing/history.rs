//! Price history and event outcomes: what the briefing builder is allowed to
//! read (addendum 2 §2.3, §2.7; story SS-27 / ticket L3).
//!
//! Every field here is *raw market data*. Nothing in this module is a score, a
//! tier or a percentile — those are computed in [`super::build`]. Keeping the
//! raw inputs in their own module is what makes the "every number comes from
//! code" rule checkable: a briefing's `facts` can only be assembled from these
//! types plus deterministic arithmetic.
//!
//! History is **not** sourced from the feeds. The capture layer (SS-14) writes
//! a lake and the analyzer will read it, but that is a later story; here the
//! source behind the trait is a committed fixture so the builder is testable
//! offline and deterministically.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::instrument::InstrumentId;

/// One day of OHLCV for an instrument.
///
/// `volume` is in **shares**, and `close` is in the instrument's own trading
/// currency. Converting to a base-currency ADV requires the FX helper and is
/// done by the builder, not assumed here.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct DailyBar {
    pub date: NaiveDate,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

impl DailyBar {
    /// True range: the current session's range, extended backwards to the
    /// previous close when it gapped. This is the ATR input.
    ///
    /// A negative high/low spread (a bad row) is rejected by the caller, not
    /// silently clamped.
    #[inline]
    #[must_use]
    pub fn true_range(&self, previous_close: Option<f64>) -> Option<f64> {
        let high_low = self.high - self.low;
        if !(high_low.is_finite() && high_low >= 0.0) {
            return None;
        }
        let Some(prev) = previous_close.filter(|p| *p > 0.0) else {
            return Some(high_low);
        };
        let high_prev = self.high - prev;
        let low_prev = prev - self.low;
        Some(high_low.max(high_prev).max(low_prev))
    }
}

/// A top-of-book observation. Used for the average-spread fact.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct QuoteSnapshot {
    pub timestamp: DateTime<Utc>,
    pub bid: f64,
    pub ask: f64,
}

impl QuoteSnapshot {
    /// Spread in basis points of the mid price, or `None` when the book is
    /// crossed or empty.
    ///
    /// A crossed book is a real observation and must not be averaged as if it
    /// were a negative spread.
    #[inline]
    #[must_use]
    pub fn spread_bps(&self) -> Option<f64> {
        if !(self.bid.is_finite() && self.ask.is_finite()) || self.ask <= 0.0 || self.bid > self.ask
        {
            return None;
        }
        let mid = (self.bid + self.ask) / 2.0;
        if mid <= 0.0 {
            return None;
        }
        Some(((self.ask - self.bid) / mid) * 10_000.0)
    }
}

/// One realized, simulated outcome of a historical qualifying event.
///
/// This is the teaching signal's raw unit: net basis points after entry at the
/// ask following measured latency and exit at the bid at five minutes or at the
/// stop, minus fees and slippage. SS-29 (L5) owns the simulation that produces
/// these rows in bulk; a committed fixture supplies them until then.
///
/// `filled` records an event whose simulated order **would not have filled**.
/// Those rows are kept — a "would not have filled" outcome is information about
/// liquidity, not a failed observation — and excluded from the percentile but
/// still counted for `n` via [`EventOutcome::attempted`].
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct EventOutcome {
    pub event_id: Uuid,
    pub event_type: crate::briefing::EventType,
    pub occurred_at: DateTime<Utc>,
    /// Net basis points. Meaningful only when `filled` is `true`.
    pub net_bps: f64,
    pub filled: bool,
}

impl EventOutcome {
    /// Whether this row contributes a return to a percentile.
    #[inline]
    #[must_use]
    pub const fn contributes(&self) -> bool {
        self.filled
    }
}

/// Static facts about an instrument that are not market prices.
///
/// Both fields are optional: a placeholder universe has neither verified share
/// counts nor a published earnings calendar, and a fabricated value would be
/// worse than an absence.
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct InstrumentMeta {
    pub shares_outstanding: Option<f64>,
    pub next_earnings_date: Option<NaiveDate>,
}

/// Where history comes from.
///
/// Async only where it must be: the builder calls these on a blocking-capable
/// path today (a fixture read), but a future implementation backed by the data
/// lake or a database will need to be async. The trait is therefore async so
/// that the wiring in SS-34 does not have to change shape.
#[async_trait::async_trait]
pub trait HistorySource: Send + Sync {
    /// Daily bars for one instrument, oldest first.
    ///
    /// May return rows newer than `as_of`; the builder filters by `as_of`
    /// itself, so point-in-time correctness lives in exactly one place.
    async fn bars(&self, id: &InstrumentId) -> Vec<DailyBar>;

    /// Quote observations for one instrument, oldest first.
    async fn quotes(&self, id: &InstrumentId) -> Vec<QuoteSnapshot>;

    /// Realized outcomes for one instrument, oldest first.
    async fn outcomes(&self, id: &InstrumentId) -> Vec<EventOutcome>;

    /// Static metadata, when the source knows it.
    async fn meta(&self, id: &InstrumentId) -> Option<InstrumentMeta>;

    /// Every instrument this source has history for.
    ///
    /// Returns identities rather than symbols: after the ISIN rework, identity
    /// is `(venue, ticker)` and that is the only key that is unambiguous.
    async fn instruments(&self) -> Vec<InstrumentId>;
}

/// Rejection of a history row, for callers that want the reason rather than a
/// silently dropped row.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum HistoryError {
    #[error(
        "bar for {date} on {instrument} has a non-positive or unordered price: low {low} high {high}"
    )]
    InvalidBar {
        instrument: String,
        date: NaiveDate,
        low: f64,
        high: f64,
    },

    #[error("bar for {date} on {instrument} has negative volume {volume}")]
    NegativeVolume {
        instrument: String,
        date: NaiveDate,
        volume: f64,
    },

    #[error("bar for {date} on {instrument} has non-finite data")]
    NonFiniteBar { instrument: String, date: NaiveDate },

    #[error("no usable rows remain for {instrument} after filtering")]
    NoUsableData { instrument: String },

    /// A fixture row could not be parsed (SS-42).
    #[error("history fixture line {line} is not valid: {reason}")]
    BadFixture { line: usize, reason: String },

    /// A fixture file could not be read (SS-42).
    #[error("history fixture {path} is unreadable: {reason}")]
    UnreadableFixture { path: String, reason: String },
}

/// Whether a bar is structurally usable at all.
///
/// A bar with a negative volume, an unordered high/low, or any non-finite field
/// is dropped. Dropping one bad row is fine; *defaulting* the missing value to
/// zero would silently manufacture a price the market never printed.
pub(crate) fn bar_is_usable(bar: &DailyBar) -> bool {
    if !(bar.open.is_finite()
        && bar.high.is_finite()
        && bar.low.is_finite()
        && bar.close.is_finite()
        && bar.volume.is_finite())
    {
        return false;
    }
    if bar.volume < 0.0 {
        return false;
    }
    bar.high >= bar.low && bar.high >= bar.open && bar.high >= bar.close && bar.low <= bar.close
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(date: (i32, u32, u32), low: f64, high: f64, close: f64) -> DailyBar {
        DailyBar {
            date: NaiveDate::from_ymd_opt(date.0, date.1, date.2).expect("valid date"),
            open: (low + high) / 2.0,
            high,
            low,
            close,
            volume: 1_000.0,
        }
    }

    #[test]
    fn true_range_extends_across_a_gap() {
        let b = bar((2026, 12, 1), 10.0, 12.0, 11.0);
        // No previous close: the range is just high-low.
        assert_eq!(b.true_range(None), Some(2.0));
        // Previous close above the high: the gap up dominates.
        assert_eq!(b.true_range(Some(13.0)), Some(3.0));
        // Previous close below the low: the gap down dominates.
        assert_eq!(b.true_range(Some(9.0)), Some(3.0));
    }

    #[test]
    fn a_zero_or_negative_previous_close_is_ignored_rather_than_used() {
        let b = bar((2026, 12, 1), 10.0, 12.0, 11.0);
        assert_eq!(b.true_range(Some(0.0)), Some(2.0));
        assert_eq!(b.true_range(Some(-5.0)), Some(2.0));
    }

    #[test]
    fn an_invalid_bar_has_no_true_range() {
        let mut b = bar((2026, 12, 1), 10.0, 12.0, 11.0);
        b.low = f64::NAN;
        assert_eq!(b.true_range(None), None);
    }

    #[test]
    fn spread_bps_handles_normal_crossed_and_empty_books() {
        let normal = QuoteSnapshot {
            timestamp: DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
                .expect("valid")
                .with_timezone(&Utc),
            bid: 99.95,
            ask: 100.05,
        };
        assert!((normal.spread_bps().expect("valid") - 10.0).abs() < 1e-9);

        let crossed = QuoteSnapshot {
            timestamp: normal.timestamp,
            bid: 101.0,
            ask: 100.0,
        };
        assert_eq!(crossed.spread_bps(), None);

        let empty = QuoteSnapshot {
            timestamp: normal.timestamp,
            bid: 0.0,
            ask: 0.0,
        };
        assert_eq!(empty.spread_bps(), None);
    }

    #[test]
    fn unusable_bars_are_dropped_rather_than_defaulted() {
        assert!(bar_is_usable(&bar((2026, 12, 1), 10.0, 12.0, 11.0)));

        let mut negative_volume = bar((2026, 12, 1), 10.0, 12.0, 11.0);
        negative_volume.volume = -1.0;
        assert!(!bar_is_usable(&negative_volume));

        // high below low is not a real market print.
        let mut inverted = bar((2026, 12, 1), 12.0, 10.0, 11.0);
        assert!(!bar_is_usable(&inverted));

        let mut non_finite = bar((2026, 12, 1), 10.0, 12.0, 11.0);
        non_finite.close = f64::INFINITY;
        assert!(!bar_is_usable(&non_finite));

        // A close outside the session range is equally impossible.
        inverted = bar((2026, 12, 1), 10.0, 12.0, 13.0);
        assert!(!bar_is_usable(&inverted));
    }

    #[test]
    fn only_filled_outcomes_contribute_to_a_percentile() {
        let filled = EventOutcome {
            event_id: Uuid::nil(),
            event_type: crate::briefing::EventType::EarningsBeat,
            occurred_at: DateTime::parse_from_rfc3339("2026-12-01T10:00:00Z")
                .expect("valid")
                .with_timezone(&Utc),
            net_bps: 18.0,
            filled: true,
        };
        assert!(filled.contributes());

        let unfilled = EventOutcome {
            event_id: Uuid::nil(),
            filled: false,
            ..filled
        };
        assert!(!unfilled.contributes());
        assert_eq!(
            unfilled.net_bps, filled.net_bps,
            "the row is kept, not zeroed"
        );
    }
}
