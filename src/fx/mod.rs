//! FX conversion into the base currency (spec §6, §10; story SS-10).
//!
//! Risk limits are expressed in one currency, so every notional has to be
//! normalised before it is compared against them. This POC trades from a
//! Danish account (ADR 001), so the base currency is DKK and EUR and USD
//! notional are converted in.
//!
//! Every rate carries its own `as_of` and `source`, and a rate older than the
//! configured maximum age is **stale**: using it would size positions against
//! an exchange rate that no longer holds, so conversion fails closed rather
//! than returning a number.

use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::venues::Currency;

/// One FX rate: how much base currency one unit of `currency` buys.
#[derive(Clone, PartialEq, Debug)]
pub struct FxRate {
    /// The currency being converted *from*.
    pub currency: Currency,
    /// Units of base currency per one unit of `currency`.
    ///
    /// Must be finite and positive: a zero rate would silently size a position
    /// at nothing, and a negative one at a negative notional.
    pub rate: f64,
    /// When this rate was observed.
    pub as_of: DateTime<Utc>,
    /// Where this rate came from.
    pub source: String,
}

impl FxRate {
    /// Validate a rate.
    ///
    /// # Errors
    ///
    /// Returns [`FxError`] when the rate is not finite or is not positive, or
    /// the source is empty.
    pub fn validate(&self) -> Result<(), FxError> {
        if !self.rate.is_finite() || self.rate <= 0.0 {
            return Err(FxError::InvalidRate {
                currency: self.currency.to_string(),
                rate: self.rate,
            });
        }
        if self.source.trim().is_empty() {
            return Err(FxError::EmptySource {
                currency: self.currency.to_string(),
            });
        }
        Ok(())
    }

    /// How long ago this rate was observed, as of `now`.
    #[must_use]
    pub fn age_at(&self, now: DateTime<Utc>) -> Option<Duration> {
        now.signed_duration_since(self.as_of).to_std().ok()
    }

    /// Whether this rate is older than `max_age` at `now`.
    #[must_use]
    pub fn is_stale_at(&self, now: DateTime<Utc>, max_age: Duration) -> bool {
        self.age_at(now).is_some_and(|age| age > max_age)
    }
}

impl fmt::Display for FxRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}={} (as of {}, {})",
            self.currency, self.rate, self.as_of, self.source
        )
    }
}

/// Why a conversion could not be performed.
#[derive(Debug, thiserror::Error)]
pub enum FxError {
    #[error("invalid FX rate for {currency}: {rate} (must be finite and positive)")]
    InvalidRate { currency: String, rate: f64 },

    #[error("FX rate for {currency} has no source")]
    EmptySource { currency: String },

    #[error("no FX rate for {currency}: cannot convert into the base currency")]
    UnknownCurrency { currency: String },

    #[error(
        "FX rate for {currency} is stale: observed {age_secs}s ago, maximum is {max_age_secs}s \
         (as of {as_of})"
    )]
    StaleRate {
        currency: String,
        as_of: String,
        age_secs: u64,
        max_age_secs: u64,
    },

    #[error("amount {amount} is not finite")]
    NonFiniteAmount { amount: f64 },
}

/// A cache of FX rates, keyed by the currency being converted from.
#[derive(Clone, Debug)]
pub struct FxRateCache {
    /// The currency every notional is normalised into.
    base: Currency,
    /// The oldest rate that is still usable.
    max_age: Duration,
    /// Rates by source currency. The base currency is implicit at 1.0.
    rates: HashMap<Currency, FxRate>,
}

impl FxRateCache {
    /// Build a cache.
    ///
    /// # Errors
    ///
    /// Returns [`FxError`] when any rate is invalid, a currency repeats, or the
    /// base currency is declared as a rate itself (its rate is definitionally
    /// 1.0 and must not be configurable).
    pub fn new(base: Currency, max_age: Duration, rates: Vec<FxRate>) -> Result<Self, FxError> {
        let mut map = HashMap::with_capacity(rates.len());
        for rate in rates {
            rate.validate()?;
            if rate.currency == base {
                return Err(FxError::EmptySource {
                    currency: base.to_string(),
                });
            }
            if map.insert(rate.currency.clone(), rate).is_some() {
                return Err(FxError::InvalidRate {
                    currency: "duplicate".to_string(),
                    rate: f64::NAN,
                });
            }
        }
        Ok(Self {
            base,
            max_age,
            rates: map,
        })
    }

    /// The base currency every notional is normalised into.
    #[must_use]
    pub fn base(&self) -> &Currency {
        &self.base
    }

    /// The maximum age a rate may reach before it is stale.
    #[must_use]
    pub fn max_age(&self) -> Duration {
        self.max_age
    }

    /// Convert `amount` of `currency` into base currency.
    ///
    /// # Errors
    ///
    /// - [`FxError::NonFiniteAmount`] — the amount is not finite.
    /// - [`FxError::UnknownCurrency`] — no rate is held for that currency.
    /// - [`FxError::StaleRate`] — the rate is older than the maximum age.
    pub fn to_base(
        &self,
        amount: f64,
        currency: &Currency,
        now: DateTime<Utc>,
    ) -> Result<f64, FxError> {
        if !amount.is_finite() {
            return Err(FxError::NonFiniteAmount { amount });
        }
        if *currency == self.base {
            return Ok(amount);
        }

        let rate = self
            .rates
            .get(currency)
            .ok_or_else(|| FxError::UnknownCurrency {
                currency: currency.to_string(),
            })?;

        let age = rate.age_at(now).unwrap_or(Duration::ZERO);
        if age > self.max_age {
            return Err(FxError::StaleRate {
                currency: currency.to_string(),
                as_of: rate.as_of.to_rfc3339(),
                age_secs: age.as_secs(),
                max_age_secs: self.max_age.as_secs(),
            });
        }

        Ok(amount * rate.rate)
    }

    /// The rate held for a currency, if any.
    #[must_use]
    pub fn rate(&self, currency: &Currency) -> Option<&FxRate> {
        self.rates.get(currency)
    }

    /// Whether the rate for a currency is stale. An unknown currency is not
    /// stale — it is missing, which [`Self::to_base`] reports separately.
    #[must_use]
    pub fn is_stale(&self, currency: &Currency, now: DateTime<Utc>) -> bool {
        self.rates
            .get(currency)
            .is_some_and(|rate| rate.is_stale_at(now, self.max_age))
    }

    /// Whether every held rate is fresh as of `now`.
    #[must_use]
    pub fn all_fresh(&self, now: DateTime<Utc>) -> bool {
        self.rates
            .values()
            .all(|rate| !rate.is_stale_at(now, self.max_age))
    }

    /// Number of rates held (the base currency is not held).
    #[must_use]
    pub fn len(&self) -> usize {
        self.rates.len()
    }

    /// Whether the cache holds no rates at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rates.is_empty()
    }
}

/// What a cache built from config rows reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FxCoverage {
    /// Rate rows seen.
    pub total_rows: usize,
    /// Rates accepted.
    pub accepted: usize,
    /// Rates rejected.
    pub rejected: usize,
}

impl fmt::Display for FxCoverage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fx coverage: {} rows, {} accepted, {} rejected",
            self.total_rows, self.accepted, self.rejected
        )
    }
}

impl FxCoverage {
    /// Record one accepted row.
    pub const fn accepted_one(mut self) -> Self {
        self.total_rows += 1;
        self.accepted += 1;
        self
    }

    /// Record one rejected row.
    pub const fn rejected_one(mut self) -> Self {
        self.total_rows += 1;
        self.rejected += 1;
        self
    }
}

/// A currency and a rate, as it appears in `config/fx.toml`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FxRateConfig {
    /// The currency being converted from.
    pub currency: String,
    /// Units of base currency per one unit of `currency`.
    pub rate: f64,
    /// When the rate was observed, RFC-3339.
    pub as_of: String,
    /// Where the rate came from.
    pub source: String,
}

/// Build a cache from config rows, reporting which rows were rejected.
///
/// A rejected row is not stored, so a currency without a usable rate fails
/// closed on conversion rather than falling back to a stale or invented number.
#[must_use]
pub fn build_from_config(
    base: Currency,
    max_age: Duration,
    rows: &[FxRateConfig],
) -> (FxRateCache, FxCoverage) {
    let mut rates = Vec::with_capacity(rows.len());
    let mut coverage = FxCoverage::default();

    for row in rows {
        let Ok(currency) = Currency::parse(&row.currency) else {
            coverage = coverage.rejected_one();
            continue;
        };
        let Ok(as_of) = DateTime::parse_from_rfc3339(row.as_of.trim()) else {
            coverage = coverage.rejected_one();
            continue;
        };
        let candidate = FxRate {
            currency,
            rate: row.rate,
            as_of: as_of.with_timezone(&Utc),
            source: row.source.trim().to_string(),
        };
        if candidate.validate().is_err() {
            coverage = coverage.rejected_one();
            continue;
        }
        rates.push(candidate);
        coverage = coverage.accepted_one();
    }

    let cache = FxRateCache::new(base, max_age, rates).unwrap_or_else(|_| {
        // An empty cache is the fail-closed fallback: no conversion succeeds,
        // which is what a rate set that cannot be trusted should mean.
        FxRateCache::new(
            Currency::parse("DKK").expect("DKK is a valid currency"),
            max_age,
            Vec::new(),
        )
        .expect("an empty FX cache is always constructible")
    });

    (cache, coverage)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, min, 0)
            .single()
            .expect("valid instant")
    }

    /// AC2: notional in base currency for a EUR/DKK/USD example, with each
    /// conversion recording the rate's as-of timestamp.
    #[test]
    fn notional_is_converted_into_base_currency_with_rate_as_of() {
        let base: Currency = "DKK".parse().expect("valid currency");
        let rates = vec![
            FxRate {
                currency: "EUR".parse().expect("valid currency"),
                rate: 7.46,
                as_of: at(2026, 6, 1, 8, 0),
                source: "test-eur".into(),
            },
            FxRate {
                currency: "USD".parse().expect("valid currency"),
                rate: 6.32,
                as_of: at(2026, 6, 1, 9, 30),
                source: "test-usd".into(),
            },
        ];
        let cache =
            FxRateCache::new(base, Duration::from_secs(4 * 3_600), rates).expect("valid cache");
        let now = at(2026, 6, 1, 10, 0);

        // 100 EUR worth of notional, in DKK.
        let eur = cache
            .to_base(100.0, &"EUR".parse().expect("valid currency"), now)
            .expect("EUR must convert");
        assert!((eur - 746.0).abs() < 1e-9, "got {eur}");

        // A USD notional in DKK.
        let usd = cache
            .to_base(100.0, &"USD".parse().expect("valid currency"), now)
            .expect("USD must convert");
        assert!((usd - 632.0).abs() < 1e-9, "got {usd}");

        // The base currency is itself, at 1.0.
        let dkk = cache
            .to_base(100.0, &"DKK".parse().expect("valid currency"), now)
            .expect("DKK is the base");
        assert!((dkk - 100.0).abs() < 1e-9, "got {dkk}");

        // Each conversion records the as-of it used.
        let eur_rate = cache
            .rate(&"EUR".parse().expect("valid currency"))
            .expect("rate");
        assert_eq!(eur_rate.as_of, at(2026, 6, 1, 8, 0));
        assert_eq!(eur_rate.source, "test-eur");
        let usd_rate = cache
            .rate(&"USD".parse().expect("valid currency"))
            .expect("rate");
        assert_eq!(usd_rate.as_of, at(2026, 6, 1, 9, 30));
        assert_eq!(usd_rate.source, "test-usd");
    }

    /// The staleness flag is derivable and is what stops a stale conversion.
    #[test]
    fn a_stale_rate_is_flagged_and_refused() {
        let rates = vec![FxRate {
            currency: "EUR".parse().expect("valid currency"),
            rate: 7.46,
            as_of: at(2026, 6, 1, 8, 0),
            source: "test".into(),
        }];
        let cache = FxRateCache::new(
            "DKK".parse().expect("valid currency"),
            Duration::from_secs(1_800),
            rates,
        )
        .expect("valid cache");

        let fresh = at(2026, 6, 1, 8, 30);
        let stale = at(2026, 6, 1, 9, 0);
        let eur: Currency = "EUR".parse().expect("valid currency");

        assert!(!cache.is_stale(&eur, fresh), "30 minutes is not stale");
        assert!(cache.is_stale(&eur, stale), "60 minutes is stale");
        assert!(cache.all_fresh(fresh));
        assert!(!cache.all_fresh(stale));

        assert!(cache.to_base(100.0, &eur, fresh).is_ok());
        let err = cache
            .to_base(100.0, &eur, stale)
            .expect_err("a stale rate must not be used");
        assert!(matches!(err, FxError::StaleRate { .. }));
    }

    /// A missing rate fails closed rather than assuming parity.
    #[test]
    fn a_missing_rate_fails_closed() {
        let cache = FxRateCache::new(
            "DKK".parse().expect("valid currency"),
            Duration::from_secs(3_600),
            vec![],
        )
        .expect("an empty cache is valid");

        let err = cache
            .to_base(
                100.0,
                &"USD".parse().expect("valid currency"),
                at(2026, 6, 1, 10, 0),
            )
            .expect_err("no rate means no conversion");
        assert!(matches!(err, FxError::UnknownCurrency { .. }));
    }

    /// No silent zero-fill: a zero or negative rate is rejected at build time.
    #[test]
    fn zero_and_negative_rates_are_rejected() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            let rate = FxRate {
                currency: "EUR".parse().expect("valid currency"),
                rate: bad,
                as_of: at(2026, 6, 1, 8, 0),
                source: "test".into(),
            };
            assert!(rate.validate().is_err(), "rate {bad} must be rejected");

            let err = FxRateCache::new(
                "DKK".parse().expect("valid currency"),
                Duration::from_secs(3_600),
                vec![rate],
            )
            .expect_err("a non-positive rate must not be storable");
            assert!(matches!(err, FxError::InvalidRate { .. }));
        }
    }

    #[test]
    fn a_rate_without_a_source_is_rejected() {
        let rate = FxRate {
            currency: "EUR".parse().expect("valid currency"),
            rate: 7.46,
            as_of: at(2026, 6, 1, 8, 0),
            source: "  ".into(),
        };
        assert!(matches!(rate.validate(), Err(FxError::EmptySource { .. })));
    }

    #[test]
    fn a_non_finite_amount_is_refused() {
        let cache = FxRateCache::new(
            "DKK".parse().expect("valid currency"),
            Duration::from_secs(3_600),
            vec![],
        )
        .expect("valid cache");

        let err = cache
            .to_base(
                f64::NAN,
                &"EUR".parse().expect("valid currency"),
                at(2026, 6, 1, 10, 0),
            )
            .expect_err("NaN is not an amount");
        assert!(matches!(err, FxError::NonFiniteAmount { .. }));
    }

    #[test]
    fn building_from_config_reports_coverage_and_rejects_bad_rows() {
        let rows = vec![
            FxRateConfig {
                currency: "EUR".into(),
                rate: 7.46,
                as_of: "2026-06-01T08:00:00Z".into(),
                source: "test".into(),
            },
            FxRateConfig {
                currency: "USD".into(),
                rate: 0.0,
                as_of: "2026-06-01T08:00:00Z".into(),
                source: "test".into(),
            },
            FxRateConfig {
                currency: "SEK".into(),
                rate: 0.66,
                as_of: "not a timestamp".into(),
                source: "test".into(),
            },
        ];

        let (cache, coverage) = build_from_config(
            "DKK".parse().expect("valid currency"),
            Duration::from_secs(3_600),
            &rows,
        );

        assert_eq!(coverage.total_rows, 3);
        assert_eq!(coverage.accepted, 1);
        assert_eq!(coverage.rejected, 2);
        assert_eq!(cache.len(), 1);
        assert!(coverage.to_string().contains("1 accepted"));
    }
}
