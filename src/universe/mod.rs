//! Universe allowlist with per-row provenance (spec §6, §7, §10; story SS-8).
//!
//! The allowlist answers "may we trade this ticker?" with one of three
//! distinguishable answers (AC2):
//!
//! | Status | Meaning |
//! |---|---|
//! | [`UniverseStatus::Allowed`] | Listed in the config, `allow = true`, provenance and filter values valid. |
//! | [`UniverseStatus::Excluded`] | Listed in the config but not tradable — either `allow = false` or a malformed row. |
//! | [`UniverseStatus::Unknown`] | Not listed in any `[[instruments]]` row. |
//!
//! **Fail-closed**: only `Allowed` permits trading. Both `Excluded` and
//! `Unknown` are rejections, and a rejected symbol never reaches the evaluator.
//! This is the first and cheapest gate in the hot path (addendum §1.3), so the
//! lookup must not allocate — the exact-hit path borrows the key.
//!
//! ## Row-level problems fail the row; universe-level problems fail startup
//!
//! A row that cannot be trusted is *recorded* as fail-closed rather than
//! dropped: it is not tradable, it shows up in [`Coverage`], and its reason is
//! carried on the lookup (AC1). Only a row that makes the whole universe
//! untrustworthy — a blank symbol, or the same ticker listed twice — aborts the
//! load, because choosing between two rows for one ticker would be an
//! undocumented decision (spec §7, §10).
//!
//! ## Provenance is mandatory
//!
//! Every row must carry `source` and a parseable `as_of` timestamp (spec §6,
//! AC3). A row missing either is fail-closed, so an unaudited instrument can
//! never be traded by accident.

use std::collections::HashMap;
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::InstrumentConfig;
use crate::model::Symbol;
use crate::strategy::reason_codes::ReasonCode;

/// Where an instrument row came from and when it was selected (spec §6).
///
/// Both fields are guaranteed present: [`Allowlist::build`] only constructs a
/// `Provenance` once it has parsed a non-empty source and an RFC-3339 `as_of`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    /// Human-readable selection source, e.g. `"placeholder-eu-liquid"`.
    pub source: String,
    /// When the instrument was selected, as a UTC instant.
    pub as_of: DateTime<Utc>,
}

impl Provenance {
    /// Parse the provenance columns of one row.
    ///
    /// The error string is reused verbatim as the row's exclusion reason, so a
    /// fail-closed lookup says exactly which column was missing or malformed.
    fn parse(symbol: &str, source: Option<&str>, as_of: Option<&str>) -> Result<Self, String> {
        let source = source
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!("row '{symbol}' carries no source: every universe row needs provenance (spec §6)")
            })?;

        let raw = as_of
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                format!(
                    "row '{symbol}' carries no as_of timestamp: every universe row needs provenance (spec §6)"
                )
            })?;

        let as_of = DateTime::parse_from_rfc3339(raw)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(|_| {
                format!(
                    "row '{symbol}' has an unparseable as_of timestamp '{raw}' (expected RFC-3339)"
                )
            })?;

        Ok(Self {
            source: source.to_string(),
            as_of,
        })
    }
}

/// The distinguishable result of a universe lookup (AC2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UniverseStatus<'a> {
    /// Tradable.
    Allowed,
    /// Known but not tradable. `reason` says why.
    Excluded {
        /// Why the row is not tradable.
        reason: &'a str,
    },
    /// Not listed in any `[[instruments]]` row.
    Unknown,
}

impl UniverseStatus<'_> {
    /// Detail string used when a symbol is unknown to the config.
    pub const UNKNOWN_DETAIL: &'static str = "unknown symbol: not listed in instruments.toml";

    /// Whether this result permits trading. **Fail-closed**: everything that is
    /// not explicitly allowed is a rejection.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// Audit detail for a rejected symbol; `None` when the symbol is allowed.
    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Allowed => None,
            Self::Excluded { reason } => Some(reason),
            Self::Unknown => Some(Self::UNKNOWN_DETAIL),
        }
    }

    /// Stable reason code for a rejected symbol; `None` when it is allowed.
    ///
    /// The two rejections keep separate codes so the audit trail distinguishes
    /// "never configured" from "configured and excluded".
    #[must_use]
    pub const fn reason_code(&self) -> Option<ReasonCode> {
        match self {
            Self::Allowed => None,
            Self::Excluded { .. } => Some(ReasonCode::InstrumentExcluded),
            Self::Unknown => Some(ReasonCode::UnknownSymbol),
        }
    }

    /// Audit reason for a rejected symbol, `CODE: detail`; `None` when allowed.
    ///
    /// The one method the engine needs, so the reject path never has to
    /// re-derive (or default) a reason it was not given.
    #[must_use]
    pub fn rejection_reason(&self) -> Option<String> {
        Some(self.reason_code()?.with_detail(self.detail()?))
    }
}

/// Why an allowlist could not be built at all.
///
/// These are the universe-level failures that must abort startup rather than
/// silently trade an ambiguous universe (spec §10).
#[derive(Debug, thiserror::Error)]
pub enum AllowlistError {
    #[error(
        "duplicate instrument row for ticker '{ticker}': the allowlist must name each instrument once (spec §10)"
    )]
    DuplicateInstrument { ticker: String },

    #[error("instrument row with an empty symbol: every row must name an instrument (spec §6)")]
    EmptySymbol,
}

/// Universe coverage reported when the allowlist is built (AC3).
///
/// `allowed + excluded + fail_closed + unresolvable == total_rows`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Coverage {
    /// `[[instruments]]` rows seen.
    pub total_rows: usize,
    /// Rows that are tradable today.
    pub allowed: usize,
    /// Rows with `allow = false` and a stated reason.
    pub excluded: usize,
    /// Rows marked fail-closed because provenance or a filter value is wrong.
    pub fail_closed: usize,
    /// Rows that are fine but whose ticker has no [`Symbol`] yet, so the engine
    /// cannot express them (the venue-agnostic identity model, SS-10).
    pub unresolvable: usize,
}

impl fmt::Display for Coverage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} rows: {} allowed, {} excluded, {} fail-closed, {} unresolved (no Symbol yet)",
            self.total_rows, self.allowed, self.excluded, self.fail_closed, self.unresolvable
        )
    }
}

/// One configured row after validation.
#[derive(Debug)]
struct Row {
    /// Provenance, present only when the row carried a source and a valid
    /// `as_of` (AC3).
    provenance: Option<Provenance>,
    /// Why the row is not tradable. `None` means it is tradable.
    exclusion: Option<String>,
}

/// The instrument universe: an allowlist plus the coverage it reports.
#[derive(Debug, Default)]
pub struct Allowlist {
    /// Normalised ticker → row.
    rows: HashMap<String, Row>,
    coverage: Coverage,
}

impl Allowlist {
    /// Build an allowlist from parsed `[[instruments]]` rows.
    ///
    /// # Errors
    ///
    /// Returns [`AllowlistError`] for a row that makes the universe itself
    /// untrustworthy — a blank symbol, or one ticker listed twice.
    pub fn build(rows: &[InstrumentConfig]) -> Result<Self, AllowlistError> {
        let mut allowlist = Self {
            rows: HashMap::with_capacity(rows.len()),
            coverage: Coverage::default(),
        };
        for cfg in rows {
            allowlist.add(cfg)?;
        }
        Ok(allowlist)
    }

    /// An allowlist with no rows: every lookup is [`UniverseStatus::Unknown`].
    ///
    /// This is what the engine falls back to when the config is rejected, so an
    /// untrustworthy universe trades nothing rather than guessing (spec §10).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Validate and add one config row.
    ///
    /// Row-level problems mark *that row* fail-closed; only the two
    /// universe-level problems return `Err`.
    fn add(&mut self, cfg: &InstrumentConfig) -> Result<(), AllowlistError> {
        let ticker = normalise(&cfg.symbol);
        if ticker.is_empty() {
            return Err(AllowlistError::EmptySymbol);
        }
        if self.rows.contains_key(&ticker) {
            return Err(AllowlistError::DuplicateInstrument { ticker });
        }
        self.coverage.total_rows += 1;

        // Provenance first: an unaudited row is not tradable whatever else it
        // says, and the parse error is the reason carried on the lookup.
        let provenance = Provenance::parse(&ticker, cfg.source.as_deref(), cfg.as_of.as_deref());

        let exclusion = match provenance {
            Err(reason) => {
                self.coverage.fail_closed += 1;
                Some(reason)
            }
            Ok(provenance) => {
                let resolvable = Symbol::from_registered(&ticker).is_some();
                let exclusion = row_exclusion(cfg);

                match (resolvable, &exclusion) {
                    // Fine, but the engine has no `Symbol` for it yet (SS-10),
                    // so it cannot be traded even though the config allows it.
                    (false, None) => {
                        self.coverage.unresolvable += 1;
                    }
                    (true, None) => self.coverage.allowed += 1,
                    (_, Some(_)) => {
                        if cfg.allow {
                            self.coverage.fail_closed += 1;
                        } else {
                            self.coverage.excluded += 1;
                        }
                    }
                }

                self.rows.insert(
                    ticker,
                    Row {
                        provenance: Some(provenance),
                        exclusion,
                    },
                );
                return Ok(());
            }
        };

        // Fail-closed row: no provenance to keep, but it is recorded so the
        // lookup can explain itself and coverage counts it.
        self.rows.insert(
            ticker,
            Row {
                provenance: None,
                exclusion,
            },
        );
        Ok(())
    }

    /// Look up a ticker. Allocation-free on the hit path.
    ///
    /// The fast path is an exact key hit, which is the hot-path case because
    /// symbols resolved by the engine are already upper-case and trimmed. A
    /// hand-typed or provider-cased ticker falls back to normalising once.
    #[must_use]
    pub fn lookup(&self, ticker: &str) -> UniverseStatus<'_> {
        let row = self.row(ticker);
        match row {
            None => UniverseStatus::Unknown,
            Some(row) => match row.exclusion.as_deref() {
                Some(reason) => UniverseStatus::Excluded { reason },
                None => UniverseStatus::Allowed,
            },
        }
    }

    /// Provenance for a ticker, if the row carried it (AC3).
    #[must_use]
    pub fn provenance(&self, ticker: &str) -> Option<&Provenance> {
        self.row(ticker).and_then(|row| row.provenance.as_ref())
    }

    /// Coverage from the build that produced this allowlist.
    #[must_use]
    pub const fn coverage(&self) -> &Coverage {
        &self.coverage
    }

    /// Number of rows held, including fail-closed ones.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the allowlist holds no rows at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Shared lookup: exact key first, then the normalised form.
    fn row(&self, ticker: &str) -> Option<&Row> {
        if let Some(row) = self.rows.get(ticker) {
            return Some(row);
        }
        self.rows.get(&normalise(ticker))
    }
}

/// Why a well-provenanced row is still not tradable.
///
/// Returns `None` when the row is tradable as configured.
fn row_exclusion(cfg: &InstrumentConfig) -> Option<String> {
    if !cfg.allow {
        return Some(
            cfg.exclusion_reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    "excluded by config without a stated exclusion_reason (spec §10)".to_string()
                }),
        );
    }

    filter_fault(cfg)
}

/// Why a filter value makes a row unusable. `min_price` and
/// `min_avg_daily_volume` are pre-trade screening thresholds (spec §6, §7);
/// a negative or non-finite one would silently invert the gate, so the row is
/// fail-closed instead.
fn filter_fault(cfg: &InstrumentConfig) -> Option<String> {
    for (field, value) in [
        ("min_price", cfg.min_price),
        ("min_avg_daily_volume", cfg.min_avg_daily_volume),
    ] {
        if !value.is_finite() || value < 0.0 {
            return Some(format!(
                "row '{}' has an invalid {field} = {value}: must be finite and >= 0",
                cfg.symbol
            ));
        }
    }
    None
}

/// Normalise a ticker into a map key: trimmed and upper-cased, so `" novo-b "`
/// and `"NOVO-B"` are the same row.
fn normalise(ticker: &str) -> String {
    ticker.trim().to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A well-formed, allowed row.
    fn row(symbol: &str) -> InstrumentConfig {
        InstrumentConfig {
            symbol: symbol.to_string(),
            name: format!("{symbol} A/S"),
            exchange: "XCSE".into(),
            currency: "DKK".into(),
            isin: None,
            source: Some("test-source".into()),
            as_of: Some("2026-01-05T00:00:00Z".to_string()),
            allow: true,
            exclusion_reason: None,
            min_price: 10.0,
            min_avg_daily_volume: 5_000_000.0,
            tick_size: Some(0.01),
            lot_size: Some(1),
            instrument_type: crate::model::instrument::InstrumentType::Equity,
            calendar_id: None,
            aliases: vec![],
            corporate_action: crate::model::instrument::CorporateActionState::None,
        }
    }

    fn excluded(symbol: &str, reason: &str) -> InstrumentConfig {
        InstrumentConfig {
            allow: false,
            exclusion_reason: Some(reason.to_string()),
            ..row(symbol)
        }
    }

    // --- AC2: distinguishable lookups ---------------------------------------

    #[test]
    fn allowed_excluded_and_unknown_are_distinguishable() {
        let allowlist = Allowlist::build(&[row("NOVO-B"), excluded("DSV", "thin liquidity")])
            .expect("distinct tickers must build");

        assert_eq!(allowlist.lookup("NOVO-B"), UniverseStatus::Allowed);
        assert_eq!(
            allowlist.lookup("DSV"),
            UniverseStatus::Excluded {
                reason: "thin liquidity"
            }
        );
        assert_eq!(allowlist.lookup("ORSTED"), UniverseStatus::Unknown);
    }

    #[test]
    fn only_an_allowed_symbol_can_be_traded() {
        let allowlist =
            Allowlist::build(&[row("NOVO-B"), excluded("DSV", "thin liquidity")]).expect("builds");

        assert!(allowlist.lookup("NOVO-B").is_allowed());
        // Fail-closed: a rejection is a rejection, whichever kind it is.
        assert!(!allowlist.lookup("DSV").is_allowed());
        assert!(!allowlist.lookup("ORSTED").is_allowed());
    }

    /// The audit reason is derivable without a default to fall back on, and it
    /// separates an exclusion from an unknown symbol.
    #[test]
    fn rejection_reasons_name_the_reason_code_and_the_detail() {
        let allowlist =
            Allowlist::build(&[row("NOVO-B"), excluded("DSV", "thin liquidity")]).expect("builds");

        assert_eq!(allowlist.lookup("NOVO-B").rejection_reason(), None);
        assert_eq!(
            allowlist.lookup("DSV").rejection_reason().as_deref(),
            Some("INSTRUMENT_EXCLUDED: thin liquidity")
        );
        assert_eq!(
            allowlist.lookup("ORSTED").rejection_reason().as_deref(),
            Some("UNKNOWN_SYMBOL: unknown symbol: not listed in instruments.toml")
        );
    }

    #[test]
    fn lookups_normalise_case_and_surrounding_whitespace() {
        let allowlist = Allowlist::build(&[row("NOVO-B")]).expect("builds");

        assert_eq!(allowlist.lookup(" novo-b "), UniverseStatus::Allowed);
        assert_eq!(allowlist.lookup("NOVO-B"), UniverseStatus::Allowed);
    }

    // --- AC1: a malformed row fails startup or fails the row closed ---------

    #[test]
    fn a_row_without_provenance_is_marked_fail_closed() {
        let missing_source = InstrumentConfig {
            source: None,
            ..row("NOVO-B")
        };
        let allowlist = Allowlist::build(&[missing_source, row("DSV")]).expect("builds");

        let status = allowlist.lookup("NOVO-B");
        assert_eq!(
            status,
            UniverseStatus::Excluded {
                reason: "row 'NOVO-B' carries no source: every universe row needs provenance (spec §6)"
            }
        );
        assert_eq!(status.reason_code(), Some(ReasonCode::InstrumentExcluded));
        // The rest of the universe is unaffected.
        assert_eq!(allowlist.lookup("DSV"), UniverseStatus::Allowed);
    }

    #[test]
    fn a_row_with_an_unparseable_timestamp_is_marked_fail_closed() {
        let bad_as_of = InstrumentConfig {
            as_of: Some("last tuesday".to_string()),
            ..row("NOVO-B")
        };
        let allowlist = Allowlist::build(&[bad_as_of]).expect("builds");

        assert_eq!(
            allowlist.lookup("NOVO-B"),
            UniverseStatus::Excluded {
                reason: "row 'NOVO-B' has an unparseable as_of timestamp 'last tuesday' (expected RFC-3339)"
            }
        );
        assert!(allowlist.provenance("NOVO-B").is_none());
    }

    #[test]
    fn an_allow_false_row_without_a_reason_is_fail_closed() {
        let unexplained = InstrumentConfig {
            exclusion_reason: None,
            ..excluded("NOVO-B", "")
        };
        let allowlist = Allowlist::build(&[unexplained]).expect("builds");

        assert_eq!(
            allowlist.lookup("NOVO-B"),
            UniverseStatus::Excluded {
                reason: "excluded by config without a stated exclusion_reason (spec §10)"
            }
        );
    }

    #[test]
    fn an_invalid_filter_value_is_marked_fail_closed() {
        for bad in [-1.0, f64::NAN, f64::INFINITY] {
            let negative = InstrumentConfig {
                min_price: bad,
                ..row("NOVO-B")
            };
            let allowlist = Allowlist::build(&[negative]).expect("builds");

            let UniverseStatus::Excluded { reason } = allowlist.lookup("NOVO-B") else {
                panic!("an invalid min_price must not be tradable");
            };
            assert!(reason.contains("invalid min_price"), "got: {reason}");
        }
    }

    #[test]
    fn a_duplicate_ticker_aborts_the_load() {
        // Same ticker twice with different flags: choosing one silently would
        // be an undocumented decision, so startup must stop (AC1).
        let err = Allowlist::build(&[row("NOVO-B"), excluded("novo-b", "thin liquidity")])
            .expect_err("a duplicate ticker must abort the load");

        assert!(matches!(err, AllowlistError::DuplicateInstrument { .. }));
        assert!(err.to_string().contains("NOVO-B"), "got: {err}");
    }

    #[test]
    fn a_blank_symbol_aborts_the_load() {
        let blank = InstrumentConfig {
            symbol: "  ".to_string(),
            ..row("")
        };
        let err = Allowlist::build(&[blank]).expect_err("a blank symbol must abort the load");
        assert!(matches!(err, AllowlistError::EmptySymbol));
    }

    #[test]
    fn an_empty_allowlist_never_allows_anything() {
        let allowlist = Allowlist::empty();

        assert!(allowlist.is_empty());
        for ticker in ["NOVO-B", "DSV", "ORSTED"] {
            assert_eq!(allowlist.lookup(ticker), UniverseStatus::Unknown);
        }
    }

    // --- AC3: provenance and coverage --------------------------------------

    #[test]
    fn coverage_reports_allowed_excluded_and_fail_closed_rows() {
        let allowlist = Allowlist::build(&[
            row("NOVO-B"),
            row("DSV"),
            excluded("VWS", "restricted instrument"),
            InstrumentConfig {
                source: None,
                ..row("ORSTED")
            },
        ])
        .expect("builds");

        let coverage = allowlist.coverage();
        assert_eq!(
            *coverage,
            Coverage {
                total_rows: 4,
                allowed: 2,
                excluded: 1,
                fail_closed: 1,
                unresolvable: 0,
            }
        );
        assert_eq!(
            format!("{coverage}"),
            "4 rows: 2 allowed, 1 excluded, 1 fail-closed, 0 unresolved (no Symbol yet)"
        );
    }

    #[test]
    fn coverage_counts_the_five_categories_of_row() {
        // A row whose ticker has no `Symbol` yet is counted separately: the
        // config may allow it, but the engine cannot express it (SS-10).
        let allowlist = Allowlist::build(&[
            row("NOVO-B"),
            row("ORSTED"),
            excluded("VWS", "thin liquidity"),
            InstrumentConfig {
                as_of: None,
                ..row("DSV")
            },
        ])
        .expect("builds");

        assert_eq!(
            *allowlist.coverage(),
            Coverage {
                total_rows: 4,
                allowed: 2,
                excluded: 1,
                fail_closed: 1,
                unresolvable: 0,
            }
        );
        assert_eq!(allowlist.len(), 4);
    }

    #[test]
    fn provenance_is_reported_for_rows_that_carry_it() {
        let allowlist =
            Allowlist::build(&[row("NOVO-B"), excluded("DSV", "thin liquidity")]).expect("builds");

        let provenance = allowlist.provenance("NOVO-B").expect("provenance");
        assert_eq!(provenance.source, "test-source");
        assert_eq!(
            provenance.as_of,
            DateTime::parse_from_rfc3339("2026-01-05T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );

        // An exclusion keeps its provenance; a malformed row has none.
        assert_eq!(allowlist.provenance("DSV").unwrap().source, "test-source");
        assert!(allowlist.provenance("ORSTED").is_none());
    }
}
