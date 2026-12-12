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

use std::fmt;
use std::str::FromStr;

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};

/// Every ticker in the POC universe.
pub const KNOWN_SYMBOLS: &[&str] = &["AAPL", "MSFT", "GOOGL", "AMZN", "TSLA", "NVDA", "META"];

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Symbol(pub &'static str);

impl Symbol {
    pub const AAPL: Self = Self("AAPL");
    pub const MSFT: Self = Self("MSFT");
    pub const GOOGL: Self = Self("GOOGL");
    pub const AMZN: Self = Self("AMZN");
    pub const TSLA: Self = Self("TSLA");
    pub const NVDA: Self = Self("NVDA");
    pub const META: Self = Self("META");

    /// The whole POC universe, in a stable order.
    pub const ALL: [Self; 7] = [
        Self::AAPL,
        Self::MSFT,
        Self::GOOGL,
        Self::AMZN,
        Self::TSLA,
        Self::NVDA,
        Self::META,
    ];

    /// The ticker text. `'static` because the field is `&'static str` — callers
    /// on the hot path can hold the result across a borrow of the `Symbol`.
    #[inline]
    pub fn as_str(&self) -> &'static str {
        self.0
    }

    /// Resolve a registered ticker, tolerating case and surrounding whitespace.
    #[must_use]
    pub fn from_registered(input: &str) -> Option<Self> {
        match input.trim().to_ascii_uppercase().as_str() {
            "AAPL" => Some(Self::AAPL),
            "MSFT" => Some(Self::MSFT),
            "GOOGL" => Some(Self::GOOGL),
            "AMZN" => Some(Self::AMZN),
            "TSLA" => Some(Self::TSLA),
            "NVDA" => Some(Self::NVDA),
            "META" => Some(Self::META),
            _ => None,
        }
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
        assert_eq!(Symbol::from_registered("aapl"), Some(Symbol::AAPL));
        assert_eq!(Symbol::from_registered(" Msft "), Some(Symbol::MSFT));
        assert_eq!(Symbol::from_registered("XYZZY"), None);
    }

    #[test]
    fn from_str_reports_unknown_tickers() {
        assert!("NOTATICKER".parse::<Symbol>().is_err());
    }

    #[test]
    fn round_trips_through_json() {
        let json = serde_json::to_string(&Symbol::NVDA).unwrap();
        assert_eq!(json, "\"NVDA\"");
        assert_eq!(serde_json::from_str::<Symbol>(&json).unwrap(), Symbol::NVDA);
        assert!(serde_json::from_str::<Symbol>("\"NOPE\"").is_err());
    }
}
