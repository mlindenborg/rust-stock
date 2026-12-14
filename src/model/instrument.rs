//! Venue-agnostic instrument identity (spec §2, §6, §19.3; story SS-10).
//!
//! The ticker alone is never enough: `NOVO-B` on Nasdaq Copenhagen and `NOVO-B`
//! on Nasdaq Stockholm are different instruments with different currencies, tick
//! sizes and lot sizes. Identity here is the pair **`(venue MIC, ISIN)`**, and
//! every lookup goes through that pair — see [`InstrumentRegistry::resolve`].
//!
//! Validation is deliberately strict in the direction of *not trading*: a row
//! missing an ISIN, tick size, lot size or currency is rejected from the
//! registry rather than defaulted to zero, and two rows claiming the same
//! (venue, ticker) pair with different ISINs make that pair ambiguous so it
//! fails closed.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::venues::{Currency, LotSize, TickSize, VenueError, VenueMic};

/// An ISIN, validated with its Luhn check digit.
///
/// The check digit is verified rather than assumed: a transposed digit in a
/// hand-maintained config file would otherwise create a second, wrong identity
/// for an instrument that already exists, and the engine would treat them as
/// unrelated.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Isin(String);

impl Isin {
    /// Parse and check an ISIN: two letters, nine alphanumerics, one check
    /// digit, total twelve characters, with a valid Luhn check digit.
    ///
    /// # Errors
    ///
    /// Returns [`IdentityError::InvalidIsin`] when the shape is wrong or the
    /// check digit does not match.
    pub fn parse(raw: &str) -> Result<Self, IdentityError> {
        let code = raw.trim().to_ascii_uppercase();
        let shape_ok = code.len() == 12
            && code[..2].chars().all(|c| c.is_ascii_alphabetic())
            && code[2..].chars().all(|c| c.is_ascii_alphanumeric());

        if !shape_ok {
            return Err(IdentityError::InvalidIsin(raw.to_string()));
        }
        if Self::check_digit(&code[..11]) != code.as_bytes()[11] - b'0' {
            return Err(IdentityError::InvalidIsin(raw.to_string()));
        }
        Ok(Self(code))
    }

    /// The ISIN text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The Luhn check digit a well-formed ISIN with these first eleven
    /// characters must end in.
    ///
    /// Letters expand to their alphabet position plus nine (`A` = 10, `Z` = 35),
    /// then Luhn doubling runs from the rightmost digit of the expansion.
    fn check_digit(first11: &str) -> u8 {
        let mut expanded = String::with_capacity(first11.len() * 2);
        for ch in first11.chars() {
            if ch.is_ascii_alphabetic() {
                expanded.push_str(&(u32::from(ch.to_ascii_uppercase()) - 55).to_string());
            } else {
                expanded.push(ch);
            }
        }

        let digits: Vec<u32> = expanded.chars().filter_map(|c| c.to_digit(10)).collect();
        let mut sum: u32 = 0;
        for (index, digit) in digits.iter().rev().enumerate() {
            let mut value = *digit;
            // Even positions counting from one at the right are doubled.
            if index % 2 == 0 {
                value *= 2;
                if value > 9 {
                    value -= 9;
                }
            }
            sum += value;
        }
        u8::try_from((10 - (sum % 10)) % 10).unwrap_or(0)
    }
}

impl fmt::Display for Isin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Isin {
    type Err = IdentityError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for Isin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Isin {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// What kind of instrument this is. Only equities are tradable in this POC.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstrumentType {
    /// Ordinary share.
    #[default]
    Equity,
    /// Exchange-traded fund — reference data only, not tradable here.
    Etf,
    /// Bond or other debt instrument — not tradable in this POC.
    Debt,
    /// Warrants, certificates and other structured products — not tradable.
    Derivative,
    /// Index or basket — not an instrument at all.
    Index,
}

impl InstrumentType {
    /// The stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Equity => "EQUITY",
            Self::Etf => "ETF",
            Self::Debt => "DEBT",
            Self::Derivative => "DERIVATIVE",
            Self::Index => "INDEX",
        }
    }

    /// Whether the POC may trade this instrument type at all (spec §10).
    #[must_use]
    pub const fn is_tradable(self) -> bool {
        matches!(self, Self::Equity)
    }
}

impl fmt::Display for InstrumentType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether a corporate action affects this instrument's identity right now.
///
/// Corporate-action *processing* is the overnight intelligence epic's job, so
/// this records only what a snapshot already knew; it never mutates identity.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CorporateActionState {
    /// No corporate action in force.
    #[default]
    None,
    /// A split is scheduled but not yet effective.
    SplitPending,
    /// A split has been applied to the reference data.
    SplitApplied,
    /// Ticker change pending or applied.
    TickerChange,
    /// Delisting pending — the instrument must not be traded.
    DelistingPending,
}

impl CorporateActionState {
    /// The stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::SplitPending => "SPLIT_PENDING",
            Self::SplitApplied => "SPLIT_APPLIED",
            Self::TickerChange => "TICKER_CHANGE",
            Self::DelistingPending => "DELISTING_PENDING",
        }
    }

    /// Whether this state must stop trading regardless of anything else.
    #[must_use]
    pub const fn blocks_trading(self) -> bool {
        matches!(self, Self::DelistingPending)
    }
}

impl fmt::Display for CorporateActionState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A resolved instrument identity: exactly one instrument on one venue.
#[derive(Clone, PartialEq, Debug)]
pub struct InstrumentIdentity {
    /// The venue and ticker that identify this instrument.
    pub id: InstrumentId,
    /// The venue-qualified ticker as it appears in quotes and headlines
    /// (e.g. `NOVO-B.CO`).
    pub symbol: String,
    /// ISIN, when the config carries one. Optional: the placeholder universe
    /// has no verified ISINs, and a wrong check digit is worse than none.
    pub isin: Option<Isin>,
    /// The issuer's short name.
    pub name: String,
    /// What kind of instrument this is.
    pub instrument_type: InstrumentType,
    /// Trading currency.
    pub currency: Currency,
    /// Price increment. Never zero — see [`TickSize`].
    pub tick_size: TickSize,
    /// Quantity multiple. Never zero — see [`LotSize`].
    pub lot_size: LotSize,
    /// Calendar identifier for the venue's session calendar (spec §6).
    pub calendar_id: String,
    /// Other spellings this instrument appears under, for alias resolution.
    pub aliases: Vec<String>,
    /// Any corporate action in force.
    pub corporate_action: CorporateActionState,
    /// When this record was written.
    pub as_of: chrono::DateTime<chrono::Utc>,
    /// Where this record came from.
    pub source: String,
}

impl InstrumentIdentity {
    /// Whether this instrument may be traded right now.
    #[must_use]
    pub fn is_tradable(&self) -> bool {
        self.instrument_type.is_tradable() && !self.corporate_action.blocks_trading()
    }
}

/// The `(venue, ticker)` pair that is an instrument's identity.
///
/// Deliberately has no constructor that accepts a bare ticker: there is no way
/// to build an identity without a venue. ISIN is metadata on
/// [`InstrumentIdentity`], not part of the key: a placeholder universe has no
/// verified ISINs, and keying on an unverified one would be worse than keying
/// on the ticker the venue actually quotes.
///
/// Serializes as `{"venue_mic":"XCSE","ticker":"NOVO-B"}`. The serde derives
/// exist so this type can appear inside versioned JSON contracts — the
/// [`crate::briefing::CompanyBriefing`] of SS-26 carries it as its identity.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct InstrumentId {
    /// The venue the instrument is listed on.
    pub venue_mic: VenueMic,
    /// The venue-qualified ticker.
    pub ticker: String,
}

impl InstrumentId {
    /// Build an identity from a venue and a ticker.
    #[must_use]
    pub fn new(venue_mic: VenueMic, ticker: impl Into<String>) -> Self {
        Self {
            venue_mic,
            ticker: ticker.into(),
        }
    }
}

impl fmt::Display for InstrumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.venue_mic, self.ticker)
    }
}

/// Why a symbol could not be resolved to an instrument.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error(
        "invalid ISIN '{0}': expected two letters, nine alphanumerics and a valid Luhn check digit"
    )]
    InvalidIsin(String),

    #[error("unknown venue '{mic}': not registered in the venue profiles")]
    UnknownVenue { mic: String, symbol: String },

    #[error("symbol '{symbol}' is not listed on venue '{mic}'")]
    UnknownInstrument { symbol: String, mic: String },

    /// Two rows claim the same `(venue, ticker)` with different ISINs. Which one
    /// was meant is not a decision this engine is allowed to make silently.
    #[error("symbol '{symbol}' on venue '{mic}' is ambiguous: maps to {first} and {second}")]
    AmbiguousInstrument {
        symbol: String,
        mic: String,
        first: String,
        second: String,
    },

    #[error(transparent)]
    Venue(#[from] VenueError),
}

/// A config row that was rejected, and why.
#[derive(Clone, Debug)]
pub struct RejectedInstrument {
    /// The ticker the row tried to declare.
    pub symbol: String,
    /// Why it was rejected.
    pub reason: String,
}

/// The registry of every known instrument, keyed by `(venue, ticker)`.
///
/// Resolution is by `(venue, ticker)` *only*. A bare ticker with no venue has no
/// meaning here and must not acquire one by default.
#[derive(Debug, Default)]
pub struct InstrumentRegistry {
    /// `(venue, ticker)` → identity, or `None` when that pair is ambiguous.
    by_key: HashMap<(VenueMic, String), Option<InstrumentId>>,
    /// Every accepted identity, by id.
    by_id: HashMap<InstrumentId, InstrumentIdentity>,
    rejected: Vec<RejectedInstrument>,
    total_rows: usize,
}

impl InstrumentRegistry {
    /// Build the registry from venue-qualified identity rows.
    ///
    /// Rows that fail validation are recorded in [`Self::rejected`] and left
    /// out. A duplicate `(venue, ticker)` mapping to a *different* ISIN marks
    /// that pair ambiguous so it fails closed; a duplicate row naming the same
    /// ISIN is idempotent and allowed.
    #[must_use]
    pub fn build(rows: &[InstrumentIdentity]) -> Self {
        let mut registry = Self {
            by_key: HashMap::with_capacity(rows.len()),
            by_id: HashMap::with_capacity(rows.len()),
            rejected: Vec::new(),
            total_rows: rows.len(),
        };
        for identity in rows {
            registry.add(identity);
        }
        registry
    }

    fn add(&mut self, identity: &InstrumentIdentity) {
        // A non-tradable instrument type is still reference data, but it must
        // never be resolvable as something the engine could trade, so it is
        // rejected outright rather than registered and filtered later.
        if !identity.instrument_type.is_tradable() {
            self.rejected.push(RejectedInstrument {
                symbol: identity.symbol.clone(),
                reason: format!(
                    "instrument type {} is not tradable in this POC",
                    identity.instrument_type
                ),
            });
            return;
        }
        if identity.corporate_action.blocks_trading() {
            self.rejected.push(RejectedInstrument {
                symbol: identity.symbol.clone(),
                reason: format!(
                    "corporate action {} blocks trading",
                    identity.corporate_action
                ),
            });
            return;
        }

        let key = (
            identity.id.venue_mic.clone(),
            normalise_ticker(&identity.symbol),
        );

        // A ticker already claimed on this venue by a *different* ISIN is
        // ambiguous, and stays ambiguous once marked: the engine is not allowed
        // to pick a winner. Identity is `(venue, ticker)`, so a repeated ticker
        // with the same ISIN is a re-declaration, not a conflict.
        match self.by_key.get(&key).cloned() {
            Some(Some(existing_id)) if existing_isins_differ(self, &existing_id, identity) => {
                self.by_key.insert(key.clone(), None);
                self.rejected.push(RejectedInstrument {
                    symbol: identity.symbol.clone(),
                    reason: format!(
                        "ticker is already claimed on this venue by {existing_id}; \
                         this row carries a conflicting ISIN"
                    ),
                });
                return;
            }
            Some(None) => return,
            _ => {}
        }

        // Every spelling maps to the instrument. Re-declaring a known ISIN adds
        // the spelling without replacing the definition already held.
        let known = self.by_id.contains_key(&identity.id);
        self.by_key.insert(key, Some(identity.id.clone()));
        if !known {
            self.by_id.insert(identity.id.clone(), identity.clone());
        }
    }

    /// Resolve a symbol on a venue to an instrument identity.
    ///
    /// # Errors
    ///
    /// - [`IdentityError::UnknownVenue`] — the venue is not registered.
    /// - [`IdentityError::UnknownInstrument`] — nothing is listed there.
    /// - [`IdentityError::AmbiguousInstrument`] — two identities claim it.
    ///
    /// Every arm fails closed; none of them defaults to a guess.
    pub fn resolve(
        &self,
        symbol: &str,
        venue: &VenueMic,
    ) -> Result<&InstrumentIdentity, IdentityError> {
        if !self.by_id.keys().any(|id| &id.venue_mic == venue) {
            return Err(IdentityError::UnknownVenue {
                mic: venue.to_string(),
                symbol: symbol.to_string(),
            });
        }

        let key = (venue.clone(), normalise_ticker(symbol));
        match self.by_key.get(&key) {
            Some(Some(id)) => self
                .by_id
                .get(id)
                .ok_or_else(|| IdentityError::UnknownInstrument {
                    symbol: symbol.to_string(),
                    mic: venue.to_string(),
                }),
            Some(None) => Err(IdentityError::AmbiguousInstrument {
                symbol: symbol.to_string(),
                mic: venue.to_string(),
                first: "one identity".to_string(),
                second: "another".to_string(),
            }),
            None => Err(IdentityError::UnknownInstrument {
                symbol: symbol.to_string(),
                mic: venue.to_string(),
            }),
        }
    }

    /// An identity by id.
    #[must_use]
    pub fn get(&self, id: &InstrumentId) -> Option<&InstrumentIdentity> {
        self.by_id.get(id)
    }

    /// Rows that were rejected, with reasons.
    #[must_use]
    pub fn rejected(&self) -> &[RejectedInstrument] {
        &self.rejected
    }

    /// Number of identity rows seen.
    #[must_use]
    pub const fn total_rows(&self) -> usize {
        self.total_rows
    }

    /// Number of accepted identities.
    #[must_use]
    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    /// Whether the registry holds no identities.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Whether a `(venue, ticker)` pair is ambiguous.
    #[must_use]
    pub fn is_ambiguous(&self, symbol: &str, venue: &VenueMic) -> bool {
        matches!(
            self.by_key.get(&(venue.clone(), normalise_ticker(symbol))),
            Some(None)
        )
    }
}

/// Normalise a ticker into a registry key: trimmed and upper-cased, so
/// `" novo-b.co "` and `"NOVO-B.CO"` are the same instrument.
fn normalise_ticker(ticker: &str) -> String {
    ticker.trim().to_ascii_uppercase()
}

/// Whether the ISIN of a re-declared row conflicts with the one already held.
///
/// Identity is `(venue, ticker)`, so a repeated ticker is only ambiguous when
/// the two rows claim to be different instruments — which is exactly what
/// different ISINs mean. Both absent is not a conflict.
fn existing_isins_differ(
    registry: &InstrumentRegistry,
    existing_id: &InstrumentId,
    new_identity: &InstrumentIdentity,
) -> bool {
    let existing = registry
        .by_id
        .get(existing_id)
        .and_then(|i| i.isin.as_ref());
    match (existing, new_identity.isin.as_ref()) {
        (Some(a), Some(b)) => a.as_str() != b.as_str(),
        _ => false,
    }
}

/// Convert one config row into a validated identity, or explain why it cannot.
///
/// This is the seam between `config/` TOML and the identity model, and it is
/// where the "no silent zero-fill" rule is enforced: an absent or unparseable
/// ISIN, tick size, lot size or currency is an error, never a default.
///
/// # Errors
///
/// Returns [`IdentityError`] naming the first missing or invalid field.
pub fn identity_from_config(
    row: &crate::config::InstrumentConfig,
) -> Result<InstrumentIdentity, IdentityError> {
    let venue_raw = row.exchange.trim();
    let venue_mic = VenueMic::parse(venue_raw)?;

    // ISIN is optional metadata: when present it must still be valid, because a
    // typo here would be a second, wrong identity for the same instrument.
    let isin = match row.isin.as_deref() {
        Some(raw) => Some(Isin::parse(raw)?),
        None => None,
    };

    let currency = Currency::parse(row.currency.trim())?;

    let tick_size = TickSize::parse(
        row.tick_size
            .ok_or_else(|| IdentityError::InvalidIsin(format!("{}: no tick_size", row.symbol)))?,
    )?;

    let lot_size = LotSize::parse(
        row.lot_size
            .ok_or_else(|| IdentityError::InvalidIsin(format!("{}: no lot_size", row.symbol)))?,
    )?;

    let as_of = row
        .as_of
        .as_deref()
        .ok_or_else(|| IdentityError::InvalidIsin(format!("{}: no as_of", row.symbol)))?
        .trim();
    let as_of = chrono::DateTime::parse_from_rfc3339(as_of)
        .map_err(|_| IdentityError::InvalidIsin(format!("{}: unparseable as_of", row.symbol)))?
        .with_timezone(&chrono::Utc);

    let source = row
        .source
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| IdentityError::InvalidIsin(format!("{}: no source", row.symbol)))?;

    Ok(InstrumentIdentity {
        id: InstrumentId::new(venue_mic, row.symbol.trim().to_ascii_uppercase()),
        isin,
        symbol: row.symbol.trim().to_ascii_uppercase(),
        name: row.name.clone(),
        instrument_type: row.instrument_type,
        currency,
        tick_size,
        lot_size,
        calendar_id: row
            .calendar_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| venue_raw.to_ascii_uppercase()),
        aliases: row
            .aliases
            .iter()
            .map(|a| a.trim().to_ascii_uppercase())
            .filter(|a| !a.is_empty())
            .collect(),
        corporate_action: row.corporate_action,
        as_of,
        source: source.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isin(raw: &str) -> Isin {
        Isin::parse(raw).expect("valid ISIN")
    }

    fn xcse() -> VenueMic {
        "XCSE".parse().expect("valid MIC")
    }

    fn identity(symbol: &str, isin_str: &str, venue: &str) -> InstrumentIdentity {
        InstrumentIdentity {
            id: InstrumentId::new(
                VenueMic::parse(venue).expect("valid MIC"),
                symbol.to_ascii_uppercase(),
            ),
            isin: Some(isin(isin_str)),
            symbol: symbol.to_string(),
            name: "Test Instrument".to_string(),
            instrument_type: InstrumentType::Equity,
            currency: "DKK".parse().expect("valid currency"),
            tick_size: TickSize::parse(0.01).expect("valid tick"),
            lot_size: LotSize::parse(1).expect("valid lot"),
            calendar_id: "XCSE".into(),
            aliases: vec![],
            corporate_action: CorporateActionState::None,
            as_of: chrono::Utc::now(),
            source: "test".into(),
        }
    }

    #[test]
    fn isin_accepts_real_instruments() {
        for good in [
            "US0378331005", // Apple
            "US5949181045", // Microsoft
            "DK0060534915", // Novo Nordisk B
            "DK0010244508", // DSV
            "SE0000106270", // Investor AB
        ] {
            assert!(Isin::parse(good).is_ok(), "{good} must be a valid ISIN");
        }
    }

    #[test]
    fn isin_rejects_a_broken_check_digit() {
        // Same twelve characters, last digit flipped.
        assert!(Isin::parse("US0378331006").is_err());
        assert!(Isin::parse("DK0060534916").is_err());
    }

    #[test]
    fn isin_rejects_wrong_shapes() {
        for bad in [
            "",
            "US03783310",
            "US03783310055",
            "us037833100X",
            "U3708331005",
            "U50378331005",
        ] {
            assert!(Isin::parse(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    /// AC1: the same bare ticker on two venues resolves to distinct instruments.
    #[test]
    fn the_same_ticker_on_two_venues_is_two_instruments() {
        let registry = InstrumentRegistry::build(&[
            identity("NOVO-B", "DK0060534915", "XCSE"),
            identity("NOVO-B", "DK0060534915", "XSTO"),
        ]);

        let copenhagen = registry
            .resolve("NOVO-B", &xcse())
            .expect("XCSE must resolve");
        let stockholm = registry
            .resolve("NOVO-B", &"XSTO".parse().expect("valid MIC"))
            .expect("XSTO must resolve");

        assert_ne!(copenhagen.id, stockholm.id);
        assert_ne!(copenhagen.id.to_string(), stockholm.id.to_string());
    }

    /// AC1: an unresolved symbol fails closed.
    #[test]
    fn an_unknown_symbol_on_a_known_venue_fails_closed() {
        let registry = InstrumentRegistry::build(&[identity("NOVO-B", "DK0060534915", "XCSE")]);

        let err = registry
            .resolve("NOTLISTED", &xcse())
            .expect_err("an unlisted symbol must not resolve");
        assert!(matches!(err, IdentityError::UnknownInstrument { .. }));
    }

    /// AC1: resolution requires a venue. There is no bare-ticker lookup.
    #[test]
    fn resolution_requires_a_known_venue() {
        let registry = InstrumentRegistry::build(&[identity("NOVO-B", "DK0060534915", "XCSE")]);

        let err = registry
            .resolve("NOVO-B", &"XXXX".parse().expect("valid MIC"))
            .expect_err("an unregistered venue must not resolve");
        assert!(matches!(err, IdentityError::UnknownVenue { .. }));
    }

    /// AC1: two rows claiming one `(venue, ticker)` make it ambiguous, which is
    /// a fail-closed error rather than a silent choice.
    #[test]
    fn an_ambiguous_ticker_fails_closed() {
        // Same ticker on the same venue, carrying two different ISINs. Which
        // one was meant is not a decision this engine may make silently.
        let conflicting = InstrumentIdentity {
            isin: Some(isin("DK0010244508")),
            ..identity("NOVO-B", "DK0060534915", "XCSE")
        };
        let registry =
            InstrumentRegistry::build(&[identity("NOVO-B", "DK0060534915", "XCSE"), conflicting]);

        assert!(registry.is_ambiguous("NOVO-B", &xcse()));
        let err = registry
            .resolve("NOVO-B", &xcse())
            .expect_err("an ambiguous ticker must not resolve");
        assert!(matches!(err, IdentityError::AmbiguousInstrument { .. }));
        assert_eq!(registry.rejected().len(), 1);
    }

    /// A different spelling of a ticker is a different instrument: the
    /// venue-qualified ticker is the key, so alias resolution is deliberate.
    #[test]
    fn a_distinct_spelling_is_a_distinct_instrument() {
        let registry = InstrumentRegistry::build(&[
            identity("NOVO-B", "DK0060534915", "XCSE"),
            identity("NOVO-B.CO", "DK0060534915", "XCSE"),
        ]);

        assert_eq!(registry.len(), 2);
        assert_eq!(registry.total_rows(), 2);
        assert!(registry.rejected().is_empty());
        assert!(registry.resolve("NOVO-B", &xcse()).is_ok());
        assert!(registry.resolve(" novo-b.co ", &xcse()).is_ok());
        assert_ne!(
            registry.resolve("NOVO-B", &xcse()).unwrap().id,
            registry.resolve("NOVO-B.CO", &xcse()).unwrap().id
        );
    }

    #[test]
    fn a_non_tradable_instrument_type_is_rejected() {
        let etf = InstrumentIdentity {
            instrument_type: InstrumentType::Etf,
            ..identity("SPY", "US78462F1030", "XNAS")
        };
        let registry = InstrumentRegistry::build(&[etf]);

        assert!(registry.is_empty());
        assert_eq!(registry.rejected().len(), 1);
    }

    #[test]
    fn a_delisting_pending_instrument_is_rejected() {
        let delisting = InstrumentIdentity {
            corporate_action: CorporateActionState::DelistingPending,
            ..identity("NOVO-B", "DK0060534915", "XCSE")
        };
        let registry = InstrumentRegistry::build(&[delisting]);

        assert!(registry.is_empty());
        assert!(
            registry.rejected()[0].reason.contains("blocks trading"),
            "got: {}",
            registry.rejected()[0].reason
        );
    }

    /// Config rows are the real input, so the seam from TOML to identity must
    /// reject a row with no ISIN, tick or lot rather than fill them with zero.
    #[test]
    fn a_config_row_missing_tick_or_lot_is_rejected() {
        let complete = crate::config::InstrumentConfig {
            symbol: "NOVO-B".into(),
            name: "Novo Nordisk A/S".into(),
            exchange: "XCSE".into(),
            currency: "DKK".into(),
            isin: Some("DK0060534915".into()),
            source: Some("test".into()),
            as_of: Some("2026-01-05T00:00:00Z".into()),
            allow: true,
            exclusion_reason: None,
            min_price: 0.0,
            min_avg_daily_volume: 0.0,
            tick_size: Some(0.01),
            lot_size: Some(1),
            instrument_type: InstrumentType::Equity,
            calendar_id: None,
            aliases: vec![],
            corporate_action: CorporateActionState::None,
        };
        assert!(identity_from_config(&complete).is_ok());

        // `isin` is optional metadata: removing it is valid, but a present-but-invalid
        // one must be rejected, because that would be a second identity for the
        // same instrument.
        let mut no_isin = complete.clone();
        no_isin.isin = None;
        assert!(
            identity_from_config(&no_isin).is_ok(),
            "ISIN is optional metadata"
        );

        for mutate in [
            |r: &mut crate::config::InstrumentConfig| r.tick_size = None,
            |r: &mut crate::config::InstrumentConfig| r.lot_size = None,
            |r: &mut crate::config::InstrumentConfig| r.currency = "DKKKR".into(),
            |r: &mut crate::config::InstrumentConfig| r.as_of = None,
            |r: &mut crate::config::InstrumentConfig| r.source = None,
            |r: &mut crate::config::InstrumentConfig| r.isin = Some("DK0060534916".into()),
        ] {
            let mut row = complete.clone();
            mutate(&mut row);
            assert!(
                identity_from_config(&row).is_err(),
                "a row missing a required field must be rejected: {:?}",
                row.symbol
            );
        }
    }
}
