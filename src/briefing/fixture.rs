//! A committed-fixture [`HistorySource`], so a briefing can be built and viewed
//! offline without a data lake, a feed or a database (story SS-42 / W6).
//!
//! The capture layer (SS-14) writes a lake and a later analyzer will read it.
//! Neither exists yet, and the viewer has to work *now*, so this module supplies
//! the same seam from a JSONL file. When the real reader lands, it implements
//! [`HistorySource`] and this module goes — nothing above it changes.
//!
//! The format is one row per line with a `kind` tag, because the three history
//! types carry no instrument identity of their own and something has to say
//! which instrument a row belongs to:

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::history::{
    DailyBar, EventOutcome, HistoryError, HistorySource, InstrumentMeta, QuoteSnapshot,
};
use crate::model::instrument::InstrumentId;

/// One row of a history fixture.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryRow {
    Bar {
        instrument: InstrumentId,
        bar: DailyBar,
    },
    Quote {
        instrument: InstrumentId,
        quote: QuoteSnapshot,
    },
    Outcome {
        instrument: InstrumentId,
        outcome: EventOutcome,
    },
    Meta {
        instrument: InstrumentId,
        meta: InstrumentMeta,
    },
}

impl HistoryRow {
    /// Which instrument this row describes.
    #[must_use]
    pub fn instrument(&self) -> &InstrumentId {
        match self {
            Self::Bar { instrument, .. }
            | Self::Quote { instrument, .. }
            | Self::Outcome { instrument, .. }
            | Self::Meta { instrument, .. } => instrument,
        }
    }
}

/// History loaded from a JSONL fixture file.
///
/// Rows are bucketed by instrument at load time, so a query for one instrument
/// never scans another's history. That matters for the point-in-time test: a
/// build at time T must filter only T's instrument.
#[derive(Clone, Debug, Default)]
pub struct FixtureHistory {
    bars: BTreeMap<InstrumentId, Vec<DailyBar>>,
    quotes: BTreeMap<InstrumentId, Vec<QuoteSnapshot>>,
    outcomes: BTreeMap<InstrumentId, Vec<EventOutcome>>,
    metas: BTreeMap<InstrumentId, InstrumentMeta>,
}

impl FixtureHistory {
    /// Parse a whole fixture from text.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError`] when a line is not valid JSON, or is a row kind
    /// this build does not understand. A malformed row fails the whole load
    /// rather than being skipped: a viewer that silently omits one instrument
    /// would report a briefing for the rest and say nothing about the gap.
    pub fn parse(raw: &str) -> Result<Self, HistoryError> {
        let mut history = Self::default();
        for (index, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let row: HistoryRow =
                serde_json::from_str(trimmed).map_err(|e| HistoryError::BadFixture {
                    line: index + 1,
                    reason: e.to_string(),
                })?;
            history.push(row);
        }
        Ok(history)
    }

    /// Read and parse a fixture file.
    ///
    /// # Errors
    ///
    /// [`HistoryError`] for an unreadable file or a malformed row.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, HistoryError> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|e| HistoryError::UnreadableFixture {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        Self::parse(&raw)
    }

    /// Add one row.
    pub fn push(&mut self, row: HistoryRow) {
        match row {
            HistoryRow::Bar { instrument, bar } => {
                self.bars.entry(instrument).or_default().push(bar)
            }
            HistoryRow::Quote { instrument, quote } => {
                self.quotes.entry(instrument).or_default().push(quote)
            }
            HistoryRow::Outcome {
                instrument,
                outcome,
            } => self.outcomes.entry(instrument).or_default().push(outcome),
            HistoryRow::Meta { instrument, meta } => {
                self.metas.insert(instrument, meta);
            }
        }
    }

    /// Number of instruments the fixture carries history for.
    #[must_use]
    pub fn instrument_count(&self) -> usize {
        let mut ids: Vec<&InstrumentId> = self.bars.keys().collect();
        for key in self
            .quotes
            .keys()
            .chain(self.outcomes.keys())
            .chain(self.metas.keys())
        {
            if !ids.contains(&key) {
                ids.push(key);
            }
        }
        ids.len()
    }
}

#[async_trait::async_trait]
impl HistorySource for FixtureHistory {
    async fn bars(&self, id: &InstrumentId) -> Vec<DailyBar> {
        self.bars.get(id).cloned().unwrap_or_default()
    }

    async fn quotes(&self, id: &InstrumentId) -> Vec<QuoteSnapshot> {
        self.quotes.get(id).cloned().unwrap_or_default()
    }

    async fn outcomes(&self, id: &InstrumentId) -> Vec<EventOutcome> {
        self.outcomes.get(id).cloned().unwrap_or_default()
    }

    async fn meta(&self, id: &InstrumentId) -> Option<InstrumentMeta> {
        self.metas.get(id).copied()
    }

    async fn instruments(&self) -> Vec<InstrumentId> {
        let mut ids: Vec<InstrumentId> = self.bars.keys().cloned().collect();
        for key in self
            .quotes
            .keys()
            .chain(self.outcomes.keys())
            .chain(self.metas.keys())
        {
            if !ids.contains(key) {
                ids.push(key.clone());
            }
        }
        ids.sort();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};

    fn novo() -> InstrumentId {
        InstrumentId {
            venue_mic: "XCSE".parse().expect("valid MIC"),
            ticker: "NOVO-B".to_string(),
        }
    }

    fn bar(day: u32) -> DailyBar {
        DailyBar {
            date: chrono::NaiveDate::from_ymd_opt(2026, 12, day).expect("valid date"),
            open: 100.0,
            high: 101.0,
            low: 99.0,
            close: 100.0 + day as f64 * 0.01,
            volume: 100_000.0,
        }
    }

    #[tokio::test]
    async fn rows_are_bucketed_by_instrument() {
        let mut history = FixtureHistory::default();
        history.push(HistoryRow::Bar {
            instrument: novo(),
            bar: bar(1),
        });
        history.push(HistoryRow::Quote {
            instrument: novo(),
            quote: QuoteSnapshot {
                timestamp: Utc
                    .with_ymd_and_hms(2026, 12, 1, 12, 0, 0)
                    .single()
                    .expect("valid"),
                bid: 99.95,
                ask: 100.05,
            },
        });

        assert_eq!(history.instrument_count(), 1);

        let other = InstrumentId {
            venue_mic: "XCSE".parse().expect("valid MIC"),
            ticker: "DANSKE".to_string(),
        };
        assert!(history.bars(&other).await.is_empty());
        assert!(history.quotes(&other).await.is_empty());
    }

    #[test]
    fn comments_and_blank_lines_are_ignored() {
        let raw = "# a comment\n\n";
        assert_eq!(
            FixtureHistory::parse(raw)
                .expect("empty parses")
                .instrument_count(),
            0
        );
    }

    #[tokio::test]
    async fn a_loaded_fixture_answers_queries() {
        let mut history = FixtureHistory::default();
        history.push(HistoryRow::Bar {
            instrument: novo(),
            bar: bar(1),
        });
        history.push(HistoryRow::Meta {
            instrument: novo(),
            meta: InstrumentMeta {
                shares_outstanding: Some(4_500_000_000.0),
                next_earnings_date: Some(
                    chrono::NaiveDate::from_ymd_opt(2027, 1, 24).expect("valid date"),
                ),
            },
        });

        let bars = history.bars(&novo()).await;
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].date.to_string(), "2026-12-01");

        let meta = history.meta(&novo()).await.expect("meta present");
        assert_eq!(meta.shares_outstanding, Some(4_500_000_000.0));

        assert_eq!(history.instruments().await, vec![novo()]);
    }

    #[test]
    fn a_malformed_row_fails_the_whole_load() {
        // First line is a complete, valid row; the second is not. The load must
        // fail at the *second* line, which proves the good row was not simply
        // skipped and the bad one never reached the store.
        let raw = "{\"kind\":\"bar\",\"instrument\":{\"venue_mic\":\"XCSE\",\"ticker\":\"NOVO-B\"},\"bar\":{\"date\":\"2026-12-01\",\"open\":100.0,\"high\":101.0,\"low\":99.0,\"close\":100.5,\"volume\":1000.0}}\nnot json\n";
        let err = FixtureHistory::parse(raw).expect_err("a bad row must fail the load");
        assert!(
            matches!(err, HistoryError::BadFixture { line, .. } if line == 2),
            "got {err:?}"
        );
    }

    #[test]
    fn an_unknown_row_kind_is_rejected() {
        let raw = "{\"kind\":\"something_new\",\"instrument\":{\"venue_mic\":\"XCSE\",\"ticker\":\"NOVO-B\"}}\n";
        assert!(FixtureHistory::parse(raw).is_err());
    }
}
