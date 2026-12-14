//! Canonical trading symbols.
//!
//! Symbols are `&'static str` newtypes so copies, hashes and equality checks on
//! the hot path are allocation-free. Only tickers listed in [`KNOWN_SYMBOLS`]
//! (and mirrored in `config/instruments.toml`) can be constructed; an unknown
//! ticker is a data-quality bug and is rejected rather than silently traded.
//!
//! (De)serialization is implemented by hand: a `&'static str` field cannot
//! derive `Deserialize`, and mapping from an owned `String` is what lets us
//! validate the ticker at the deserialization boundary.
//!
//! ## Why Nordic
//!
//! ADR 001 selects Nasdaq Nordic (Copenhagen, Stockholm, Helsinki, Iceland) as
//! the EU venue and IBKR for a Danish account, so the POC universe is Nordic
//! large caps. The addendum §3.1 sets the starting set at 50–100 liquid symbols
//! and says not to widen it until replay shows a net-positive result, which is
//! what this registry reflects.

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

/// Every ticker in the POC universe.
///
/// The universe is deliberately bounded: the addendum says start with 50–100
/// liquid, supported symbols and widen only on evidence. Identity is
/// `(venue, ticker)`, so a ticker shared by two venues resolves to two
/// instruments — see `model::instrument` (SS-10) for the venue-qualified model.
pub const KNOWN_SYMBOLS: &[&str] = &[
    // --- Nasdaq Copenhagen (XCSE), DKK --------------------------------------
    "NOVO-B", "DSV", "NSIS-B", "VWS", "ORSTED", "CARL-B", "COLO-B", "GMAB", "DANSKE", "MAERSK-B",
    "TRYG", "PNDORA", "JYSK", "SYDB", "GN", "WDH", "NETC", "ZEAL", "AMBU-B", "ISS", "ALMB", "DFDS",
    "TOP", "FLS", "ROCK-B", "SPNO-B", "TDC", "ALIV-SDB",
    // --- Nasdaq Stockholm (XSTO), SEK ---------------------------------------
    "VOLV-B", "ERIC-B", "SEB-A", "SWED-A", "SHB-A", "EQT", "INVE-B", "ATCO-A", "ASSA-B", "HEXA-B",
    "SKF-B", "SAND", "EVO", "HM-B", "ALFA", "NIBE-B", "SECU-B", "ESSITY-B", "TELIA", "EPI-A",
    "ADDT-B", "LIFCO-B", "INDT-B", "LAGRC-B", "TREL-B", "INDUST-A", "LUND-B", "LATO-B", "HPOL-B",
    "VOLCAR-B", "EMBRAC-B", "SAGA-B", "SF", "SKA-B", "NCC-B", "PEAB-B", "JM", "HUSQ-B", "THULE",
    "AAK", "SINCH",
    // --- Nasdaq Helsinki (XHEL), EUR ----------------------------------------
    "NESTE", "NOKIA", "SAMPO", "UPM", "FORTUM", "STERV", "METSO", "KNEBV", "WRT1V", "METSB",
    "TIETO", "KEMIRA", "ORNBV", "HUH1V", "OUT1V", "VALMT", "ELISA",
    // --- Nasdaq Iceland (XICE), ISK -----------------------------------------
    "ARION", "ISB", "SIMINN",
];

/// The whole POC universe, in the order [`KNOWN_SYMBOLS`] declares it.
///
/// Kept as a `&'static [&'static str]` rather than `[Symbol; N]` so the count
/// cannot drift from the list above, and so the hot path can iterate tickers
/// without constructing a `Symbol`.
pub const SYMBOL_UNIVERSE: &[&str] = KNOWN_SYMBOLS;

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Symbol(pub &'static str);

impl Symbol {
    /// The whole POC universe, in a stable order.
    #[must_use]
    pub fn all() -> Vec<Self> {
        KNOWN_SYMBOLS
            .iter()
            .filter_map(|ticker| Self::from_registered(ticker))
            .collect()
    }

    /// The ticker text. `'static` because the field is `&'static str` — callers
    /// on the hot path can hold the result across a borrow of the `Symbol`.
    #[inline]
    pub fn as_str(&self) -> &'static str {
        self.0
    }

    /// Resolve a registered ticker, tolerating case and surrounding whitespace.
    #[must_use]
    pub fn from_registered(input: &str) -> Option<Self> {
        let key = input.trim();
        KNOWN_SYMBOLS
            .iter()
            .find(|ticker| ticker.eq_ignore_ascii_case(key))
            .map(|ticker| Self(ticker))
    }
}

/// Returned when a ticker is not part of the POC universe.
#[derive(Debug, thiserror::Error)]
#[error("unregistered symbol: {0}")]
pub struct UnknownSymbol(pub String);

impl FromStr for Symbol {
    type Err = UnknownSymbol;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_registered(s).ok_or_else(|| UnknownSymbol(s.to_string()))
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Serialize for Symbol {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0)
    }
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_registered(&raw)
            .ok_or_else(|| de::Error::custom(format!("unregistered symbol: {raw}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_known_tickers_case_insensitively() {
        assert_eq!(Symbol::from_registered("novo-b"), Some(Symbol("NOVO-B")));
        assert_eq!(Symbol::from_registered(" VOLV-B "), Some(Symbol("VOLV-B")));
        assert_eq!(Symbol::from_registered("XYZZY"), None);
    }

    #[test]
    fn from_str_reports_unknown_tickers() {
        assert!("NOTATICKER".parse::<Symbol>().is_err());
    }

    #[test]
    fn round_trips_through_json() {
        let json = serde_json::to_string(&Symbol("NSIS-B")).expect("serialises");
        assert_eq!(json, "\"NSIS-B\"");
        let parsed: Symbol = serde_json::from_str(&json).expect("parses back");
        assert_eq!(parsed.as_str(), "NSIS-B");
        assert!(serde_json::from_str::<Symbol>("\"NOPE\"").is_err());
    }

    /// The universe is Nordic and bounded (ADR 001, addendum §3.1).
    #[test]
    fn the_universe_is_nordic_and_bounded() {
        assert!(KNOWN_SYMBOLS.len() >= 50, "the addendum wants at least 50");
        assert!(KNOWN_SYMBOLS.len() <= 150, "and no more than a few hundred");
        // Every ticker is uppercase and unique.
        for (i, ticker) in KNOWN_SYMBOLS.iter().enumerate() {
            assert_eq!(
                *ticker,
                ticker.to_ascii_uppercase(),
                "{ticker} must be upper"
            );
            assert!(
                KNOWN_SYMBOLS[..i].iter().all(|other| other != ticker),
                "{ticker} is listed twice"
            );
        }
        // Every ticker resolves.
        for ticker in KNOWN_SYMBOLS {
            assert_eq!(Symbol::from_registered(ticker).map(|s| s.0), Some(*ticker));
        }
    }

    /// Nordic venues, not US ones: the ADR selected Nasdaq Nordic.
    #[test]
    fn the_universe_is_not_us() {
        for us in ["AAPL", "MSFT", "GOOGL", "AMZN", "TSLA", "NVDA", "META"] {
            assert!(
                Symbol::from_registered(us).is_none(),
                "{us} is a US ticker and should not be in the Nordic universe"
            );
        }
    }

    #[test]
    fn every_symbol_resolves_and_is_unique() {
        let symbols = Symbol::all();
        assert_eq!(symbols.len(), KNOWN_SYMBOLS.len());
        for (i, symbol) in symbols.iter().enumerate() {
            for other in &symbols[i + 1..] {
                assert_ne!(symbol.as_str(), other.as_str(), "duplicate ticker");
            }
        }
    }
}
