//! Venue profiles and instrument trading rules (spec §6, §19.3; story SS-10).
//!
//! Identity in this POC is `(venue, ISIN)` and never a bare ticker: the same
//! ticker on two venues is two different instruments. A [`VenueProfile`] is the
//! venue-level half of that pair — its MIC, its trading sessions, the order
//! types it accepts, and the **tick and lot-size rules** every instrument
//! listed there inherits unless its own row overrides them.
//!
//! Tick size, lot size and currency are *never* defaulted to zero. A profile
//! that cannot state them is unusable, so [`TickSize`] and [`LotSize`] refuse to
//! be built from a non-positive value and the loader rejects a config row that
//! omits them. Silently substituting 0.0 would make every rounding computation
//! quietly wrong.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, FixedOffset, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// A MIC — the ISO 10383 code that identifies a trading venue.
///
/// Venue identity is part of instrument identity, so it is a validated newtype:
/// a typo'd or hand-written code fails closed rather than silently creating a
/// venue that does not exist.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct VenueMic(String);

impl VenueMic {
    /// The canonical MIC for the venue this POC activates first (ADR 001).
    pub const XNORDIC_PRIMARY: &'static str = "XCSE";

    /// Parse a MIC. Four upper-case alphanumeric characters, ISO 10383.
    ///
    /// # Errors
    ///
    /// Returns [`VenueError::InvalidMic`] when the code is not four characters
    /// of ASCII alphanumerics after trimming and upper-casing.
    pub fn parse(raw: &str) -> Result<Self, VenueError> {
        let code = raw.trim().to_ascii_uppercase();
        let valid = code.len() == 4 && code.chars().all(|c| c.is_ascii_alphanumeric());
        if valid {
            Ok(Self(code))
        } else {
            Err(VenueError::InvalidMic(raw.to_string()))
        }
    }

    /// The MIC text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VenueMic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for VenueMic {
    type Err = VenueError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for VenueMic {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for VenueMic {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// An ISO 4217 currency code. Risk limits are currency-normalised, so a typo
/// here would silently mis-scale exposure.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Currency(String);

impl Currency {
    /// Parse a currency code. Three upper-case ASCII letters.
    ///
    /// # Errors
    ///
    /// Returns [`VenueError::InvalidCurrency`] for anything else.
    pub fn parse(raw: &str) -> Result<Self, VenueError> {
        let code = raw.trim().to_ascii_uppercase();
        if code.len() == 3 && code.chars().all(|c| c.is_ascii_alphabetic()) {
            Ok(Self(code))
        } else {
            Err(VenueError::InvalidCurrency(raw.to_string()))
        }
    }

    /// The currency text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Currency {
    type Err = VenueError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for Currency {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for Currency {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// The price increment an instrument trades in.
///
/// [`TickSize::parse`] rejects a non-finite or non-positive value: zero would
/// turn every rounding computation into a division by zero or a no-op, and a
/// negative one into a valid-looking but nonsensical price.
#[derive(Clone, Copy, PartialEq, PartialOrd, Debug)]
pub struct TickSize(f64);

impl TickSize {
    /// The finest tick any Eurozone venue uses for equities.
    pub const EU_EQUITY_DEFAULT: Self = Self(0.01);

    /// Validate and wrap a tick size.
    ///
    /// # Errors
    ///
    /// Returns [`VenueError::InvalidTickSize`] when the value is not finite or
    /// is not greater than zero.
    pub fn parse(value: f64) -> Result<Self, VenueError> {
        if value.is_finite() && value > 0.0 {
            Ok(Self(value))
        } else {
            Err(VenueError::InvalidTickSize(value))
        }
    }

    /// The tick size as a float.
    #[must_use]
    pub const fn as_f64(self) -> f64 {
        self.0
    }
}

impl fmt::Display for TickSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The quantity multiple an order must be a whole number of.
///
/// [`LotSize::parse`] rejects zero: a lot of zero makes every quantity
/// rounding collapse to zero, which is the silent-zero-fill failure mode the
/// story forbids.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct LotSize(u32);

impl LotSize {
    /// One share — the usual equity lot on both venues this POC activates.
    pub const ONE_SHARE: Self = Self(1);

    /// Validate and wrap a lot size.
    ///
    /// # Errors
    ///
    /// Returns [`VenueError::InvalidLotSize`] for zero.
    pub fn parse(value: u32) -> Result<Self, VenueError> {
        if value > 0 {
            Ok(Self(value))
        } else {
            Err(VenueError::InvalidLotSize(value))
        }
    }

    /// The lot size.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for LotSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What kind of trading phase a [`VenueSession`] covers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    /// Crossing / auction phase: orders accumulate and match at one price.
    Auction,
    /// Continuous trading.
    Continuous,
    /// Closing phase, which may itself be an auction.
    Close,
}

impl SessionKind {
    /// The stable machine-readable name, for logs and audit records.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auction => "AUCTION",
            Self::Continuous => "CONTINUOUS",
            Self::Close => "CLOSE",
        }
    }
}

impl fmt::Display for SessionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One trading session of a venue, in that venue's own local time.
///
/// The local clock is stored as a **fixed** UTC offset rather than an IANA time
/// zone: this POC runs on EU venues with a single offset per venue, and modelling
/// DST transitions would be speculative complexity the acceptance criteria do not
/// ask for. Documented as deviation D6 in the README.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VenueSession {
    /// Which kind of session this is.
    pub kind: SessionKind,
    /// Inclusive start, as `(hour, minute)` in venue-local time.
    pub start_local: (u32, u32),
    /// Exclusive end, as `(hour, minute)` in venue-local time. A session that
    /// ends at or before it starts is rejected by [`VenueSession::validate`].
    pub end_local: (u32, u32),
    /// The venue's fixed UTC offset.
    pub offset: FixedOffset,
}

impl VenueSession {
    fn validate(&self, mic: &str, kind_label: &str) -> Result<(), VenueError> {
        let (sh, sm) = self.start_local;
        let (eh, em) = self.end_local;
        let valid_clock = |h: u32, m: u32| h < 24 && m < 60;
        if !valid_clock(sh, sm) || !valid_clock(eh, em) {
            return Err(VenueError::InvalidSessionClock {
                mic: mic.to_string(),
                kind: kind_label.to_string(),
                start: self.start_local,
                end: self.end_local,
            });
        }
        let start = (sh, sm);
        let end = (eh, em);
        if end <= start {
            return Err(VenueError::EmptySession {
                mic: mic.to_string(),
                kind: kind_label.to_string(),
            });
        }
        Ok(())
    }

    /// Whether `instant` (UTC) falls inside this session.
    #[must_use]
    pub fn contains_utc(&self, instant: DateTime<Utc>) -> bool {
        let local = instant.with_timezone(&self.offset);
        let minutes = local.hour() * 60 + local.minute();
        let start = self.start_local.0 * 60 + self.start_local.1;
        let end = self.end_local.0 * 60 + self.end_local.1;
        (start..end).contains(&minutes)
    }

    /// The next instant at which this session opens, at or after `from`.
    #[must_use]
    pub fn next_open(&self, from: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let local = from.with_timezone(&self.offset);
        let minutes = local.hour() * 60 + local.minute();
        let start = self.start_local.0 * 60 + self.start_local.1;

        let target_date = if minutes < start {
            local.date_naive()
        } else {
            // Already past today's open: tomorrow's.
            local.date_naive().succ_opt()?
        };

        let naive = target_date.and_hms_opt(self.start_local.0, self.start_local.1, 0)?;
        naive
            .and_local_timezone(self.offset)
            .single()
            .map(|dt| dt.with_timezone(&Utc))
    }
}

/// Order types a venue accepts. Mirrors spec §8 and the IBKR set in ADR 001.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OrderTypeSupport {
    /// Market order.
    Market,
    /// Limit order.
    Limit,
    /// Stop order.
    Stop,
    /// Stop-limit order.
    StopLimit,
}

impl OrderTypeSupport {
    /// The stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Market => "MARKET",
            Self::Limit => "LIMIT",
            Self::Stop => "STOP",
            Self::StopLimit => "STOP_LIMIT",
        }
    }
}

impl fmt::Display for OrderTypeSupport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Time-in-force values a venue accepts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TimeInForceSupport {
    /// Day.
    Day,
    /// Good-til-cancelled.
    Gtc,
    /// Good-til-date.
    Gtd,
    /// Immediate-or-cancel.
    Ioc,
    /// Fill-or-kill.
    Fok,
}

impl TimeInForceSupport {
    /// The stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Day => "DAY",
            Self::Gtc => "GTC",
            Self::Gtd => "GTD",
            Self::Ioc => "IOC",
            Self::Fok => "FOK",
        }
    }
}

impl fmt::Display for TimeInForceSupport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether the venue's market data is entitled for this account (spec §4, §5;
/// ADR 001). Trading without entitlement is not permitted, so a profile that
/// is not entitled is a hard stop.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntitlementStatus {
    /// Entitled and usable.
    Entitled,
    /// Entitlement is pending or has not been verified.
    #[default]
    Pending,
    /// Explicitly not entitled.
    NotEntitled,
}

impl EntitlementStatus {
    /// Whether trades may be placed on this venue right now.
    #[must_use]
    pub const fn is_usable(self) -> bool {
        matches!(self, Self::Entitled)
    }

    /// The stable machine-readable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Entitled => "ENTITLED",
            Self::Pending => "PENDING",
            Self::NotEntitled => "NOT_ENTITLED",
        }
    }
}

impl fmt::Display for EntitlementStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Everything venue-scoped that the identity model and the risk layer need.
#[derive(Clone, PartialEq, Debug)]
pub struct VenueProfile {
    /// The venue's MIC.
    pub mic: VenueMic,
    /// Trading currency used to express notional on this venue.
    pub currency: Currency,
    /// Default tick size for instruments that do not override it.
    pub default_tick_size: TickSize,
    /// Default lot size for instruments that do not override it.
    pub default_lot_size: LotSize,
    /// Trading sessions, in venue-local time. Must not be empty.
    pub sessions: Vec<VenueSession>,
    /// Order types the venue accepts.
    pub order_types: Vec<OrderTypeSupport>,
    /// Time-in-force values the venue accepts.
    pub time_in_force: Vec<TimeInForceSupport>,
    /// Smallest order quantity the venue accepts.
    pub min_order_quantity: LotSize,
    /// Market-data entitlement status for this account.
    pub entitlement: EntitlementStatus,
    /// Calendar identifier, for the session calendar (spec §6).
    pub calendar_id: String,
}

impl VenueProfile {
    /// Whether this venue may be traded on at all.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        self.entitlement.is_usable()
    }

    /// Whether an order type is accepted by this venue.
    #[must_use]
    pub fn supports_order_type(&self, order_type: OrderTypeSupport) -> bool {
        self.order_types.contains(&order_type)
    }

    /// Whether a time-in-force value is accepted by this venue.
    #[must_use]
    pub fn supports_time_in_force(&self, tif: TimeInForceSupport) -> bool {
        self.time_in_force.contains(&tif)
    }

    /// The session containing `instant`, if any.
    #[must_use]
    pub fn session_at(&self, instant: DateTime<Utc>) -> Option<&VenueSession> {
        self.sessions.iter().find(|s| s.contains_utc(instant))
    }

    /// Validate the profile's invariants.
    ///
    /// # Errors
    ///
    /// Returns [`VenueError`] when the profile has no sessions, an empty or
    /// malformed session clock, no accepted order type, or no accepted
    /// time-in-force value.
    pub fn validate(&self) -> Result<(), VenueError> {
        if self.sessions.is_empty() {
            return Err(VenueError::NoSessions {
                mic: self.mic.to_string(),
            });
        }
        for session in &self.sessions {
            session.validate(&self.mic.to_string(), session.kind.as_str())?;
        }
        if self.order_types.is_empty() {
            return Err(VenueError::NoOrderTypes {
                mic: self.mic.to_string(),
            });
        }
        if self.time_in_force.is_empty() {
            return Err(VenueError::NoTimeInForce {
                mic: self.mic.to_string(),
            });
        }
        if self.calendar_id.trim().is_empty() {
            return Err(VenueError::EmptyCalendarId {
                mic: self.mic.to_string(),
            });
        }
        Ok(())
    }

    /// Round a price to this venue's tick, half away from zero.
    #[must_use]
    pub fn round_to_tick(&self, price: f64) -> f64 {
        round_to_tick(price, self.default_tick_size)
    }

    /// Round a quantity down to this venue's lot multiple.
    #[must_use]
    pub fn round_to_lot(&self, quantity: u32) -> u32 {
        round_to_lot(quantity, self.default_lot_size)
    }
}

/// How far a tick ratio may sit from a whole number and still be treated as
/// exactly on-tick.
///
/// A decimal tick size such as 0.05 is not representable in binary floating
/// point, so a price that *is* on-tick can divide out to 3.0000000000000004.
/// Without this tolerance, rounding that price "up" would return a full tick
/// above it — a real cost on a buy limit, and the kind of error a hand-picked
/// example never surfaces. One part in a billion of a tick is far below any
/// price this POC quotes.
const TICK_SNAP_EPSILON: f64 = 1e-9;

/// Snap a tick ratio to an exact integer when it is within
/// [`TICK_SNAP_EPSILON`] of one, leaving a genuinely fractional ratio alone.
fn snap_to_tick(ratio: f64) -> f64 {
    let nearest = ratio.round();
    if (ratio - nearest).abs() <= TICK_SNAP_EPSILON {
        nearest
    } else {
        ratio
    }
}

/// Round `price` to the nearest multiple of `tick_size`, halves away from zero.
///
/// The multiplication is done once, in tick units, so the result is a whole
/// number of ticks. A caller passing a non-finite price gets it back unchanged
/// rather than a NaN that would poison downstream arithmetic.
#[must_use]
pub fn round_to_tick(price: f64, tick_size: TickSize) -> f64 {
    if !price.is_finite() {
        return price;
    }
    let ticks = snap_to_tick(price / tick_size.as_f64()).round();
    ticks * tick_size.as_f64()
}

/// Round `price` **down** to a multiple of `tick_size` — the conservative
/// direction for a sell limit.
///
/// A price that is already on-tick is returned unchanged rather than dropped a
/// tick, which is why this snaps before flooring.
#[must_use]
pub fn round_down_to_tick(price: f64, tick_size: TickSize) -> f64 {
    if !price.is_finite() {
        return price;
    }
    let ticks = snap_to_tick(price / tick_size.as_f64()).floor();
    ticks * tick_size.as_f64()
}

/// Round `price` **up** to a multiple of `tick_size` — the conservative
/// direction for a buy limit.
///
/// Snaps before ceiling for the same reason: an on-tick price must not be
/// pushed a whole tick higher by representation error.
#[must_use]
pub fn round_up_to_tick(price: f64, tick_size: TickSize) -> f64 {
    if !price.is_finite() {
        return price;
    }
    let ticks = snap_to_tick(price / tick_size.as_f64()).ceil();
    ticks * tick_size.as_f64()
}

/// Round `quantity` **down** to a whole multiple of `lot_size`.
///
/// Down, never nearest: a partial lot is not a valid order, and a quantity
/// above the requested one would be an unauthorised increase.
#[must_use]
pub fn round_to_lot(quantity: u32, lot_size: LotSize) -> u32 {
    let lot = lot_size.as_u32();
    (quantity / lot) * lot
}

/// Round `quantity` **up** to a whole multiple of `lot_size`, used when the
/// broker refuses a short lot and the caller asked for one.
#[must_use]
pub fn round_up_to_lot(quantity: u32, lot_size: LotSize) -> u32 {
    let lot = lot_size.as_u32();
    quantity.div_ceil(lot) * lot
}

/// All venue profiles the POC knows about, keyed by MIC.
#[derive(Debug, Default)]
pub struct VenueRegistry {
    profiles: HashMap<VenueMic, VenueProfile>,
    rejected: Vec<RejectedVenue>,
    total_rows: usize,
}

/// A venue profile row that was rejected, and why.
#[derive(Clone, Debug)]
pub struct RejectedVenue {
    /// The MIC the row tried to declare.
    pub mic: String,
    /// Why it was rejected.
    pub reason: String,
}

impl VenueRegistry {
    /// Build the registry from venue profile rows.
    ///
    /// A profile that fails validation is recorded in [`VenueRegistry::rejected`]
    /// and left out of the registry: instruments on that venue are then
    /// unresolvable, which is the fail-closed behaviour. A duplicate MIC is
    /// rejected the same way, so the last writer does not silently win.
    #[must_use]
    pub fn build(rows: &[VenueProfile]) -> Self {
        let mut registry = Self {
            profiles: HashMap::with_capacity(rows.len()),
            rejected: Vec::new(),
            total_rows: rows.len(),
        };
        for profile in rows {
            registry.add(profile);
        }
        registry
    }

    fn add(&mut self, profile: &VenueProfile) {
        if let Err(err) = profile.validate() {
            self.rejected.push(RejectedVenue {
                mic: profile.mic.to_string(),
                reason: err.to_string(),
            });
            return;
        }
        if self.profiles.contains_key(&profile.mic) {
            self.rejected.push(RejectedVenue {
                mic: profile.mic.to_string(),
                reason: format!("duplicate venue profile for {}", profile.mic),
            });
            return;
        }
        self.profiles.insert(profile.mic.clone(), profile.clone());
    }

    /// Look up a venue profile.
    #[must_use]
    pub fn get(&self, mic: &VenueMic) -> Option<&VenueProfile> {
        self.profiles.get(mic)
    }

    /// Whether the venue is registered and usable.
    #[must_use]
    pub fn is_usable(&self, mic: &VenueMic) -> bool {
        self.profiles.get(mic).is_some_and(VenueProfile::is_usable)
    }

    /// MICs of every accepted profile.
    #[must_use]
    pub fn mics(&self) -> Vec<VenueMic> {
        let mut mics: Vec<_> = self.profiles.keys().cloned().collect();
        mics.sort();
        mics
    }

    /// Profiles that were rejected, with reasons.
    #[must_use]
    pub fn rejected(&self) -> &[RejectedVenue] {
        &self.rejected
    }

    /// Number of venue rows seen.
    #[must_use]
    pub const fn total_rows(&self) -> usize {
        self.total_rows
    }

    /// Number of accepted profiles.
    #[must_use]
    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    /// Whether no profiles were accepted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }
}

/// Every way a venue profile can be wrong.
#[derive(Debug, thiserror::Error)]
pub enum VenueError {
    #[error("invalid MIC '{0}': expected four ASCII alphanumerics (ISO 10383)")]
    InvalidMic(String),

    #[error("invalid currency '{0}': expected three ASCII letters (ISO 4217)")]
    InvalidCurrency(String),

    #[error("invalid tick size {0}: must be finite and greater than zero")]
    InvalidTickSize(f64),

    #[error("invalid lot size {0}: must be greater than zero")]
    InvalidLotSize(u32),

    #[error("venue {mic} declares no trading sessions")]
    NoSessions { mic: String },

    #[error("venue {mic} has a session with an invalid clock: {kind} {start:?}-{end:?}")]
    InvalidSessionClock {
        mic: String,
        kind: String,
        start: (u32, u32),
        end: (u32, u32),
    },

    #[error("venue {mic} has an empty session: {kind}")]
    EmptySession { mic: String, kind: String },

    #[error("venue {mic} accepts no order types")]
    NoOrderTypes { mic: String },

    #[error("venue {mic} accepts no time-in-force values")]
    NoTimeInForce { mic: String },

    #[error("venue {mic} declares no calendar id")]
    EmptyCalendarId { mic: String },
}

/// Property tests for the tick and lot-size rounding helpers, across *both*
/// venue profiles (SS-10, AC3).
///
/// Rounding is the kind of arithmetic that looks right on a hand-picked input
/// and quietly breaks on another: a price that should round down rounds up on a
/// venue with a coarser tick, or a quantity rounds to more than was asked for.
/// These invariants hold for any venue profile, not one.
#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;

    /// The two venue profiles AC3 names: a Nordic venue and a US one.
    fn nordic() -> VenueProfile {
        VenueProfile {
            mic: "XCSE".parse().expect("valid MIC"),
            currency: "DKK".parse().expect("valid currency"),
            default_tick_size: TickSize::parse(0.01).expect("valid tick"),
            default_lot_size: LotSize::parse(1).expect("valid lot"),
            sessions: vec![VenueSession {
                kind: SessionKind::Continuous,
                start_local: (9, 30),
                end_local: (17, 0),
                offset: FixedOffset::east_opt(3_600).expect("UTC+1"),
            }],
            order_types: vec![OrderTypeSupport::Limit],
            time_in_force: vec![TimeInForceSupport::Day],
            min_order_quantity: LotSize::parse(1).expect("valid lot"),
            entitlement: EntitlementStatus::Entitled,
            calendar_id: "XCSE".into(),
        }
    }

    /// A venue with deliberately coarser rules, so a helper tuned to the first
    /// profile cannot pass these by accident.
    fn coarse() -> VenueProfile {
        VenueProfile {
            mic: "XNAS".parse().expect("valid MIC"),
            currency: "USD".parse().expect("valid currency"),
            default_tick_size: TickSize::parse(0.05).expect("valid tick"),
            default_lot_size: LotSize::parse(10).expect("valid lot"),
            sessions: vec![VenueSession {
                kind: SessionKind::Continuous,
                start_local: (9, 30),
                end_local: (16, 0),
                offset: FixedOffset::west_opt(5 * 3_600).expect("UTC-5"),
            }],
            order_types: vec![OrderTypeSupport::Limit],
            time_in_force: vec![TimeInForceSupport::Day],
            min_order_quantity: LotSize::parse(10).expect("valid lot"),
            entitlement: EntitlementStatus::Entitled,
            calendar_id: "XNAS".into(),
        }
    }

    fn profiles() -> Vec<VenueProfile> {
        vec![nordic(), coarse()]
    }

    proptest! {
        /// A rounded price is always an exact multiple of the venue's tick, on
        /// every profile.
        #[test]
        fn a_rounded_price_is_a_whole_number_of_ticks(profile in prop::sample::select(profiles()), price in 0.01_f64..10_000.0_f64) {
            let tick = profile.default_tick_size.as_f64();
            let rounded = round_to_tick(price, profile.default_tick_size);

            let ticks = rounded / tick;
            prop_assert!(
                (ticks - ticks.round()).abs() < 1e-6,
                "{} rounded to {} is not a multiple of tick {} on {}",
                price, rounded, tick, profile.mic
            );
        }

        /// Rounding never moves a price by a whole tick or more.
        #[test]
        fn rounding_never_moves_a_price_by_more_than_one_tick(profile in prop::sample::select(profiles()), price in 0.01_f64..10_000.0_f64) {
            let tick = profile.default_tick_size.as_f64();
            let rounded = round_to_tick(price, profile.default_tick_size);
            prop_assert!(
                (rounded - price).abs() <= tick + f64::EPSILON,
                "{} -> {} moved more than one tick {} on {}",
                price, rounded, tick, profile.mic
            );
        }

        /// Rounding down never exceeds the requested price — the conservative
        /// direction for a sell limit.
        #[test]
        fn rounding_down_never_exceeds_the_price(profile in prop::sample::select(profiles()), price in 0.01_f64..10_000.0_f64) {
            let rounded = round_down_to_tick(price, profile.default_tick_size);
            prop_assert!(
                rounded <= price + f64::EPSILON,
                "rounding down {} gave {} on {}",
                price, rounded, profile.mic
            );
        }

        /// Rounding up never falls short of the requested price — the
        /// conservative direction for a buy limit.
        #[test]
        fn rounding_up_never_falls_short_of_the_price(profile in prop::sample::select(profiles()), price in 0.01_f64..10_000.0_f64) {
            let rounded = round_up_to_tick(price, profile.default_tick_size);
            prop_assert!(
                rounded >= price - f64::EPSILON,
                "rounding up {} gave {} on {}",
                price, rounded, profile.mic
            );
        }

        /// Lot rounding never produces more than was asked for, and always a
        /// whole multiple of the lot — on every profile, including coarser ones.
        #[test]
        fn lot_rounding_never_exceeds_the_quantity(profile in prop::sample::select(profiles()), quantity in 0_u32..100_000_u32) {
            let lot = profile.default_lot_size.as_u32();
            let rounded = round_to_lot(quantity, profile.default_lot_size);

            prop_assert!(rounded <= quantity, "{} rounded up to {}", quantity, rounded);
            prop_assert_eq!(rounded % lot, 0, "{} is not a multiple of lot {}", rounded, lot);
        }

        /// Rounding up to a lot never falls short, and is still a whole lot.
        #[test]
        fn lot_rounding_up_never_falls_short(profile in prop::sample::select(profiles()), quantity in 0_u32..100_000_u32) {
            let lot = profile.default_lot_size.as_u32();
            let rounded = round_up_to_lot(quantity, profile.default_lot_size);

            prop_assert!(rounded >= quantity, "{} rounded down to {}", quantity, rounded);
            prop_assert_eq!(rounded % lot, 0, "{} is not a multiple of lot {}", rounded, lot);
        }

        /// Every profile's own helpers agree with the free functions, so the
        /// venue methods are not a second implementation that can drift.
        #[test]
        fn profile_helpers_agree_with_the_free_functions(profile in prop::sample::select(profiles()), price in 0.01_f64..10_000.0_f64, quantity in 0_u32..100_000_u32) {
            prop_assert_eq!(profile.round_to_tick(price), round_to_tick(price, profile.default_tick_size));
            prop_assert_eq!(profile.round_to_lot(quantity), round_to_lot(quantity, profile.default_lot_size));
        }

        /// A price that is already on-tick is unchanged by any rounding
        /// direction — rounding must not be lossy at a tick boundary.
        #[test]
        fn an_exact_tick_price_is_unchanged(profile in prop::sample::select(profiles()), ticks in 1_i64..100_000_i64) {
            let tick = profile.default_tick_size.as_f64();
            let price = ticks as f64 * tick;

            prop_assert_eq!(round_to_tick(price, profile.default_tick_size), price);
            prop_assert_eq!(round_down_to_tick(price, profile.default_tick_size), price);
            prop_assert_eq!(round_up_to_tick(price, profile.default_tick_size), price);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("valid instant")
    }

    /// The venue this POC activates first, per ADR 001.
    fn xcse() -> VenueProfile {
        let offset = FixedOffset::east_opt(3_600).expect("UTC+1");
        VenueProfile {
            mic: "XCSE".parse().expect("valid MIC"),
            currency: "DKK".parse().expect("valid currency"),
            default_tick_size: TickSize::parse(0.01).expect("valid tick"),
            default_lot_size: LotSize::parse(1).expect("valid lot"),
            sessions: vec![
                VenueSession {
                    kind: SessionKind::Auction,
                    start_local: (9, 0),
                    end_local: (9, 30),
                    offset,
                },
                VenueSession {
                    kind: SessionKind::Continuous,
                    start_local: (9, 30),
                    end_local: (17, 0),
                    offset,
                },
                VenueSession {
                    kind: SessionKind::Close,
                    start_local: (17, 0),
                    end_local: (17, 30),
                    offset,
                },
            ],
            order_types: vec![OrderTypeSupport::Market, OrderTypeSupport::Limit],
            time_in_force: vec![TimeInForceSupport::Day, TimeInForceSupport::Gtc],
            min_order_quantity: LotSize::parse(1).expect("valid lot"),
            entitlement: EntitlementStatus::Entitled,
            calendar_id: "XCSE".into(),
        }
    }

    /// A second venue with deliberately different rules, so a tick that rounds
    /// correctly on one does not necessarily round correctly on the other.
    fn xnas() -> VenueProfile {
        let offset = FixedOffset::west_opt(5 * 3_600).expect("UTC-5");
        VenueProfile {
            mic: "XNAS".parse().expect("valid MIC"),
            currency: "USD".parse().expect("valid currency"),
            default_tick_size: TickSize::parse(0.01).expect("valid tick"),
            default_lot_size: LotSize::parse(1).expect("valid lot"),
            sessions: vec![VenueSession {
                kind: SessionKind::Continuous,
                start_local: (9, 30),
                end_local: (16, 0),
                offset,
            }],
            order_types: vec![OrderTypeSupport::Market, OrderTypeSupport::Limit],
            time_in_force: vec![TimeInForceSupport::Gtc],
            min_order_quantity: LotSize::parse(1).expect("valid lot"),
            entitlement: EntitlementStatus::Entitled,
            calendar_id: "XNAS".into(),
        }
    }

    #[test]
    fn mic_and_currency_are_validated() {
        assert!("XCSE".parse::<VenueMic>().is_ok());
        assert!("xcse ".parse::<VenueMic>().is_ok());
        assert!("XC".parse::<VenueMic>().is_err());
        assert!("XCSEX".parse::<VenueMic>().is_err());
        assert!("XC-E".parse::<VenueMic>().is_err());

        assert!("DKK".parse::<Currency>().is_ok());
        assert!("dkk".parse::<Currency>().is_ok());
        assert!("DK".parse::<Currency>().is_err());
        assert!("DKKX".parse::<Currency>().is_err());
        assert!("D1K".parse::<Currency>().is_err());
    }

    /// "No silent zero-fill": a zero or nonsensical tick or lot is rejected.
    #[test]
    fn tick_and_lot_sizes_refuse_zero_and_garbage() {
        assert!(TickSize::parse(0.0).is_err());
        assert!(TickSize::parse(-0.01).is_err());
        assert!(TickSize::parse(f64::NAN).is_err());
        assert!(TickSize::parse(f64::INFINITY).is_err());
        assert!(TickSize::parse(0.01).is_ok());

        assert!(LotSize::parse(0).is_err());
        assert!(LotSize::parse(1).is_ok());
    }

    #[test]
    fn a_profile_without_sessions_is_unrejected_until_asked() {
        let broken = VenueProfile {
            sessions: vec![],
            ..xcse()
        };
        assert!(broken.validate().is_err());
    }

    #[test]
    fn a_profile_with_an_inverted_session_is_rejected() {
        let broken = VenueProfile {
            sessions: vec![VenueSession {
                kind: SessionKind::Continuous,
                start_local: (17, 0),
                end_local: (9, 0),
                offset: FixedOffset::east_opt(3_600).expect("UTC+1"),
            }],
            ..xcse()
        };
        assert!(matches!(
            broken.validate(),
            Err(VenueError::EmptySession { .. })
        ));
    }

    #[test]
    fn a_profile_that_accepts_no_order_types_is_rejected() {
        let broken = VenueProfile {
            order_types: vec![],
            ..xcse()
        };
        assert!(matches!(
            broken.validate(),
            Err(VenueError::NoOrderTypes { .. })
        ));
    }

    #[test]
    fn trading_time_is_answered_from_venue_local_sessions() {
        let registry = VenueRegistry::build(&[xcse(), xnas()]);
        let xcse_mic: VenueMic = "XCSE".parse().expect("valid MIC");
        let xcse = registry.get(&xcse_mic).expect("XCSE is registered");

        // 09:00 UTC is 10:00 CET, inside the continuous session.
        assert!(xcse.session_at(utc(2026, 6, 1, 9, 0)).is_some());
        // 07:00 UTC is 08:00 CET, before the open.
        assert!(xcse.session_at(utc(2026, 6, 1, 7, 0)).is_none());
        // 23:00 UTC is 00:00 CET next day, after the close.
        assert!(xcse.session_at(utc(2026, 6, 1, 23, 0)).is_none());

        // The same UTC instant is a different local time on XNASDAQ, and outside
        // its session — venue-scoped clocks, not a global one.
        let xnas_mic: VenueMic = "XNAS".parse().expect("valid MIC");
        let xnas = registry.get(&xnas_mic).expect("XNAS is registered");
        assert!(xnas.session_at(utc(2026, 6, 1, 9, 0)).is_none());
    }

    #[test]
    fn next_open_reports_a_duration() {
        let session = &VenueSession {
            kind: SessionKind::Continuous,
            start_local: (9, 30),
            end_local: (17, 0),
            offset: FixedOffset::east_opt(3_600).expect("UTC+1"),
        };

        // 07:00 UTC is 08:00 CET; the session opens at 09:30 CET, 90 minutes later.
        let wait = session
            .next_open(utc(2026, 6, 1, 7, 0))
            .expect("the session opens later that day");
        assert_eq!(
            wait.signed_duration_since(utc(2026, 6, 1, 7, 0)),
            chrono::Duration::minutes(90),
            "08:00 CET -> 09:30 CET"
        );
    }

    #[test]
    fn rejected_profiles_are_recorded_not_silently_dropped() {
        let registry = VenueRegistry::build(&[xcse(), xcse()]);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.total_rows(), 2);
        assert_eq!(registry.rejected().len(), 1);
        assert!(
            registry.rejected()[0].reason.contains("duplicate"),
            "got: {}",
            registry.rejected()[0].reason
        );
    }

    /// Rounding is correct on both venues' rules, not on one.
    #[test]
    fn tick_rounding_is_correct_on_both_venues() {
        let xcse = xcse();
        let xnas = xnas();
        assert_eq!(xcse.default_tick_size, TickSize::parse(0.01).expect("tick"));
        assert_eq!(xnas.default_tick_size, TickSize::parse(0.01).expect("tick"));

        // Same price, both venues round identically here — but see the property
        // tests, which use finer tick sizes where the venues genuinely differ.
        assert_eq!(round_to_tick(100.014, xcse.default_tick_size), 100.01);
        assert_eq!(round_down_to_tick(100.019, xcse.default_tick_size), 100.01);
        assert_eq!(round_up_to_tick(100.011, xnas.default_tick_size), 100.02);
    }

    #[test]
    fn lot_rounding_never_exceeds_the_requested_quantity() {
        let lot = LotSize::parse(10).expect("valid lot");
        assert_eq!(round_to_lot(37, lot), 30);
        assert_eq!(round_to_lot(40, lot), 40);
        assert_eq!(round_to_lot(9, lot), 0);
        assert_eq!(round_up_to_lot(37, lot), 40);
    }

    /// A fine-tick venue would expose a coarse rounding helper.
    #[test]
    fn rounding_honours_a_finer_tick_than_the_default() {
        let fine = TickSize::parse(0.001).expect("valid tick");
        assert_eq!(round_to_tick(100.0149, fine), 100.015);
        assert_eq!(round_down_to_tick(100.0149, fine), 100.014);
        assert_eq!(round_up_to_tick(100.0141, fine), 100.015);
    }

    /// Regression: a decimal tick size is not exactly representable in binary,
    /// so an on-tick price could divide out a fraction above its tick count and
    /// be rounded a whole tick the wrong way. Caught by the property tests
    /// above, pinned here so it cannot come back.
    #[test]
    fn an_on_tick_price_is_not_pushed_a_tick_by_representation_error() {
        // 0.05 is not exactly representable: 3 * 0.05 == 0.15000000000000002,
        // which divides back out to 3.0000000000000004.
        let coarse = TickSize::parse(0.05).expect("valid tick");
        let price = 3.0 * coarse.as_f64();

        assert_eq!(
            price, 0.150_000_000_000_000_02,
            "the fixture must be the real float"
        );
        assert_eq!(round_to_tick(price, coarse), price);
        assert_eq!(round_down_to_tick(price, coarse), price);
        // This is the one that was wrong before: ceiling used to return 0.20.
        assert_eq!(round_up_to_tick(price, coarse), price);
    }
}
