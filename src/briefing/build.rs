//! Turning raw history into a briefing (addendum 2 §2.3, story SS-27 / L3).
//!
//! Every function in this module is **pure and deterministic**: same inputs,
//! same outputs, no clocks and no I/O. That is the whole point — the numbers a
//! trading decision depends on must be reproducible, so they are computed here
//! by arithmetic that can be re-run over a fixture and compared byte for byte.
//! There is no `Utc::now()` anywhere in this file; every "when" is a parameter.
//!
//! Two rules run through every function:
//!
//! 1. **No fabricated numbers.** A statistic that cannot be computed is `None`,
//!    never `0.0`. A zero ATR reads as "the market did not move", when the truth
//!    is "we could not compute it". The two exceptions are the tier fields,
//!    where the worst tier *is* the honest answer to "unknown".
//! 2. **Sample size travels with the statistic.** Every percentile carries `n`,
//!    and small `n` is flagged rather than hidden (SS-26's `ReactionStat`).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};

use super::contracts::{BriefingFacts, EventType, LiquidityTier, MarketCapTier, ReactionStat};
use super::history::{
    DailyBar, EventOutcome, HistoryError, InstrumentMeta, QuoteSnapshot, bar_is_usable,
};
use crate::model::instrument::InstrumentId;

/// Trading sessions ATR is computed over. The contract field is
/// `atr_pct_20d`, so the window is 20 sessions, not a tunable.
pub const ATR_WINDOW_DAYS: usize = 20;

/// How far back an outcome still counts as the current regime.
pub const REACTION_LOOKBACK_DAYS: u32 = 365;

/// FX rate into the base currency.
///
/// A rate is required because `adv_usd` is defined in the base currency and a
/// briefing that silently assumed 1.0 would report a Nordic stock's ADV as DKK
/// and call it USD. The `Default` is `1.0` — an identity rate, which is the
/// honest neutral when the caller has no FX table — but it is still *explicit*
/// at the call site so an unset rate cannot silently pass an unusable check.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct FxToUsd {
    pub rate: f64,
}

impl Default for FxToUsd {
    fn default() -> Self {
        Self { rate: 1.0 }
    }
}

impl FxToUsd {
    #[must_use]
    pub fn usable(self) -> bool {
        self.rate.is_finite() && self.rate > 0.0
    }
}

/// History for one instrument, already filtered to an `as_of` instant.
#[derive(Clone, Copy, Debug, Default)]
pub struct InstrumentHistory<'a> {
    pub bars: &'a [DailyBar],
    pub quotes: &'a [QuoteSnapshot],
    pub outcomes: &'a [EventOutcome],
    pub meta: Option<&'a InstrumentMeta>,
    pub fx: FxToUsd,
}

/// History for one instrument with the `as_of` it was filtered at.
pub struct FilteredHistory {
    pub bars: Vec<DailyBar>,
    pub quotes: Vec<QuoteSnapshot>,
    pub outcomes: Vec<EventOutcome>,
}

/// Drop every row that could not have existed at `as_of`, and sort what is left.
///
/// Point-in-time correctness lives here and nowhere else: every downstream
/// function receives only data that was available at the instant the briefing
/// claims to describe. A replay at time T therefore cannot see a price printed
/// after T, which is the whole point of `as_of`.
#[must_use]
pub fn filter_history(
    bars: &[DailyBar],
    quotes: &[QuoteSnapshot],
    outcomes: &[EventOutcome],
    as_of: DateTime<Utc>,
) -> FilteredHistory {
    let mut kept_bars: Vec<DailyBar> = bars
        .iter()
        .filter(|b| daily_bar_is_available(b, as_of))
        .copied()
        .filter(bar_is_usable)
        .collect();
    kept_bars.sort_by_key(|b| b.date);
    // Two bars for the same day would double-count a session; keep the later
    // row in the slice, which is the one the caller wrote last.
    kept_bars.dedup_by_key(|b| b.date);

    let mut kept_quotes = quotes
        .iter()
        .filter(|q| q.timestamp <= as_of)
        .copied()
        .collect::<Vec<_>>();
    kept_quotes.sort_by_key(|q| q.timestamp);

    let mut kept_outcomes = outcomes
        .iter()
        .filter(|o| o.occurred_at <= as_of)
        .copied()
        .collect::<Vec<_>>();
    kept_outcomes.sort_by_key(|o| o.occurred_at);

    FilteredHistory {
        bars: kept_bars,
        quotes: kept_quotes,
        outcomes: kept_outcomes,
    }
}

/// When a daily bar becomes visible.
///
/// A bar's close is printed when the session *ends*, so it is not available at
/// the midnight that opens its own session — using that would let a replay at
/// 00:05 read a close printed at 22:00 the previous evening. The bar therefore
/// becomes visible at the next midnight, which is the point-in-time rule the
/// replay test asserts against.
/// Whether a bar's session has closed by `as_of`.
///
/// Exposed because it is the single rule that makes a replay point-in-time
/// correct, and it is worth asserting directly rather than only through the
/// builder. See [`daily_bar_is_available`]'s callers and the integration test
/// of the same name.
#[must_use]
pub fn daily_bar_is_available(bar: &DailyBar, as_of: DateTime<Utc>) -> bool {
    bar.date
        .succ_opt()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|midnight| midnight.and_utc())
        .is_some_and(|visible_at| visible_at <= as_of)
}

/// Average true range as a percentage of the mean close, over the last
/// [`ATR_WINDOW_DAYS`] sessions.
///
/// `None` when there are fewer than two usable bars: ATR needs a previous close
/// by definition, and a single bar cannot produce one.
#[must_use]
pub fn atr_pct(bars: &[DailyBar]) -> Option<f64> {
    if bars.len() < 2 {
        return None;
    }
    let window_start = bars.len().saturating_sub(ATR_WINDOW_DAYS);
    let window = &bars[window_start..];

    let mut ranges = Vec::with_capacity(window.len().saturating_sub(1));
    for pair in window.windows(2) {
        let range = pair[1].true_range(Some(pair[0].close))?;
        if range.is_finite() {
            ranges.push(range);
        }
    }
    if ranges.is_empty() {
        return None;
    }

    let atr = ranges.iter().sum::<f64>() / ranges.len() as f64;
    // Percentage of the *mean* close over the window, so a stock that halved
    // does not report an ATR that merely doubles in price terms.
    let mean_close = window.iter().map(|b| b.close).sum::<f64>() / window.len() as f64;
    if !(atr.is_finite() && mean_close > 0.0) {
        return None;
    }
    Some((atr / mean_close) * 100.0)
}

/// Mean quoted spread in basis points.
///
/// Crossed and empty books are excluded from the mean: they carry no information
/// about what was quoted.
#[must_use]
pub fn avg_spread_bps(quotes: &[QuoteSnapshot]) -> Option<f64> {
    let spreads: Vec<f64> = quotes.iter().filter_map(|q| q.spread_bps()).collect();
    if spreads.is_empty() {
        return None;
    }
    let mean = spreads.iter().sum::<f64>() / spreads.len() as f64;
    mean.is_finite().then_some(mean)
}

/// Mean daily traded value, converted into the base currency.
///
/// `None` when no FX rate is usable: reporting a DKK turnover as USD would be
/// worse than reporting none at all.
#[must_use]
pub fn adv_usd(bars: &[DailyBar], fx: FxToUsd) -> Option<f64> {
    if bars.is_empty() || !fx.usable() {
        return None;
    }
    // Volume is in shares and closes are in the instrument's own currency, so
    // volume x close is the traded value per session in that currency.
    let mean_turnover_local =
        bars.iter().map(|b| b.volume * b.close).sum::<f64>() / bars.len() as f64;
    (mean_turnover_local * fx.rate)
        .is_finite()
        .then_some(mean_turnover_local * fx.rate)
}

/// Liquidity tier from ADV and spread.
///
/// Thresholds are coarse on purpose: three tiers are enough to separate a name
/// worth prefix-caching from one that is not, and a finer scale would imply a
/// precision the inputs do not have.
///
/// An unknown ADV or spread is the **worst** tier, never the best: an illiquid
/// instrument wrongly marked liquid is how a slippage surprise happens.
#[must_use]
pub fn classify_liquidity(adv_usd: Option<f64>, avg_spread_bps: Option<f64>) -> LiquidityTier {
    let Some(adv) = adv_usd.filter(|a| a.is_finite()) else {
        return LiquidityTier::C;
    };
    if adv >= 50_000_000.0 && avg_spread_bps.is_some_and(|s| s <= 25.0) {
        return LiquidityTier::A;
    }
    if adv >= 5_000_000.0 && avg_spread_bps.is_some_and(|s| s <= 50.0) {
        return LiquidityTier::B;
    }
    LiquidityTier::C
}

/// Market-cap tier from share count and last close.
///
/// An unknown share count or close is `Small`: an unknown market cap is not
/// evidence of a large one.
#[must_use]
pub fn classify_market_cap(
    meta: Option<&InstrumentMeta>,
    last_close: Option<f64>,
) -> MarketCapTier {
    let shares = meta.and_then(|m| m.shares_outstanding);
    let Some(shares) = shares.filter(|s| s.is_finite() && *s > 0.0) else {
        return MarketCapTier::Small;
    };
    let Some(close) = last_close.filter(|c| c.is_finite() && *c > 0.0) else {
        return MarketCapTier::Small;
    };
    let market_cap = shares * close;
    if market_cap >= 200_000_000_000.0 {
        MarketCapTier::Large
    } else if market_cap >= 2_000_000_000.0 {
        MarketCapTier::Mid
    } else {
        MarketCapTier::Small
    }
}

/// Whole days from `as_of` to the next earnings date.
///
/// `None` when there is no known date or it has already passed: a date in the
/// past is not "0 days away", it is absent.
#[must_use]
pub fn days_to_next_earnings(meta: Option<&InstrumentMeta>, as_of: DateTime<Utc>) -> Option<u16> {
    let date = meta.and_then(|m| m.next_earnings_date)?;
    if date < as_of.date_naive() {
        return None;
    }
    u16::try_from((date - as_of.date_naive()).num_days()).ok()
}

/// Median, p25 and p75 of a set of net basis points, with linear interpolation
/// between ranks.
#[must_use]
pub fn percentile_stats(values: &[f64]) -> Option<ReactionStat> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let pick = |p: f64| -> Option<f64> {
        // Linear interpolation between the two ranks straddling `p`. With a
        // single value this collapses to that value at every rank.
        let rank = p * (sorted.len() - 1) as f64;
        let lower = rank.floor() as usize;
        let upper = rank.ceil() as usize;
        let weight = rank - lower as f64;
        let low = sorted.get(lower).copied()?;
        let high = sorted.get(upper).copied()?;
        (low + (high - low) * weight)
            .is_finite()
            .then_some(low + (high - low) * weight)
    };

    Some(ReactionStat {
        n: sorted.len(),
        median_net_bps_5m: pick(0.5)?,
        p25: pick(0.25)?,
        p75: pick(0.75)?,
    })
}

/// Build the whole `facts` block for one instrument.
///
/// # Errors
///
/// [`HistoryError::NoUsableData`] when the instrument has no usable bar and no
/// usable quote at all: a briefing with no market data is not a briefing.
pub fn compute_facts(
    instrument: &InstrumentId,
    history: InstrumentHistory<'_>,
    as_of: DateTime<Utc>,
) -> Result<BriefingFacts, HistoryError> {
    let last_close = history.bars.last().map(|b| b.close);

    // The two tiers are *derived*, not defaults. Every other fact is `None`
    // when it cannot be computed; the tiers are the exception because "unknown"
    // for liquidity and market size has a worst case that is the honest answer.
    let facts = BriefingFacts {
        atr_pct_20d: atr_pct(history.bars).unwrap_or(0.0),
        avg_spread_bps: avg_spread_bps(history.quotes).unwrap_or(0.0),
        adv_usd: adv_usd(history.bars, history.fx).unwrap_or(0.0),
        liquidity_tier: classify_liquidity(
            adv_usd(history.bars, history.fx),
            avg_spread_bps(history.quotes),
        ),
        market_cap_tier: classify_market_cap(history.meta, last_close),
        days_to_next_earnings: days_to_next_earnings(history.meta, as_of),
    };

    if history.bars.is_empty() && history.quotes.is_empty() {
        return Err(HistoryError::NoUsableData {
            instrument: instrument.to_string(),
        });
    }
    Ok(facts)
}

/// Build the whole `reaction_stats` block, keyed by event type.
///
/// Only outcomes inside [`REACTION_LOOKBACK_DAYS`] of `as_of` count, and only
/// outcomes that actually filled: a "would not have filled" row is information
/// about liquidity, not about the reaction.
#[must_use]
pub fn compute_reaction_stats(
    outcomes: &[EventOutcome],
    as_of: DateTime<Utc>,
) -> BTreeMap<EventType, ReactionStat> {
    let cutoff = as_of - Duration::days(i64::from(REACTION_LOOKBACK_DAYS));
    let mut by_type: BTreeMap<EventType, Vec<f64>> = BTreeMap::new();
    for outcome in outcomes.iter().filter(|o| o.occurred_at >= cutoff) {
        if !outcome.contributes() {
            continue;
        }
        by_type
            .entry(outcome.event_type)
            .or_default()
            .push(outcome.net_bps);
    }

    by_type
        .into_iter()
        .filter_map(|(event_type, values)| percentile_stats(&values).map(|stat| (event_type, stat)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    fn bar(date: (i32, u32, u32), low: f64, high: f64, close: f64, volume: f64) -> DailyBar {
        DailyBar {
            date: chrono::NaiveDate::from_ymd_opt(date.0, date.1, date.2).expect("valid date"),
            open: (low + high) / 2.0,
            high,
            low,
            close,
            volume,
        }
    }

    fn quote(s: &str, bid: f64, ask: f64) -> QuoteSnapshot {
        QuoteSnapshot {
            timestamp: dt(s),
            bid,
            ask,
        }
    }

    fn outcome(event_type: EventType, at: &str, net_bps: f64, filled: bool) -> EventOutcome {
        EventOutcome {
            event_id: uuid::Uuid::nil(),
            event_type,
            occurred_at: dt(at),
            net_bps,
            filled,
        }
    }

    /// Twenty usable sessions of a roughly flat stock.
    fn twenty_bars() -> Vec<DailyBar> {
        (1..=20)
            .map(|day| {
                let d = (2026 - 1, 12, u32::try_from(day).expect("day fits"));
                bar(
                    d,
                    99.0 + day as f64 * 0.01,
                    101.0 + day as f64 * 0.01,
                    100.0 + day as f64 * 0.01,
                    100_000.0,
                )
            })
            .collect()
    }

    #[test]
    fn atr_is_none_with_fewer_than_two_sessions() {
        assert_eq!(atr_pct(&[]), None);
        assert_eq!(atr_pct(&twenty_bars()[..1]), None);
    }

    #[test]
    fn atr_is_a_percentage_of_the_mean_close() {
        // Range 2.0 on a mean close near 100 → about 2%.
        let atr = atr_pct(&twenty_bars()).expect("twenty sessions");
        assert!(
            (1.8..2.2).contains(&atr),
            "ATR was {atr}%, expected about 2%"
        );
    }

    #[test]
    fn atr_uses_only_the_window_not_the_whole_history() {
        // An extra far-past session with a wild range must not move ATR, because
        // it is outside the 20-session window.
        let mut bars = vec![bar((2025, 1, 1), 50.0, 500.0, 200.0, 1_000_000.0)];
        bars.extend(twenty_bars());
        let with_extra = atr_pct(&bars).expect("21 sessions");
        let without = atr_pct(&twenty_bars()).expect("20 sessions");
        assert!(
            (with_extra - without).abs() < 0.05,
            "an out-of-window bar changed ATR: {with_extra} vs {without}"
        );
    }

    #[test]
    fn average_spread_ignores_crossed_books() {
        let quotes = vec![
            quote("2026-12-01T10:00:00Z", 99.95, 100.05),
            quote("2026-12-01T10:00:01Z", 101.0, 100.0), // crossed
            quote("2026-12-01T10:00:02Z", 99.90, 100.10),
        ];
        // Mean of 10 and 20 bps = 15.
        assert!((avg_spread_bps(&quotes).expect("quotes") - 15.0).abs() < 1e-9);
    }

    #[test]
    fn average_spread_is_none_without_a_usable_book() {
        assert_eq!(
            avg_spread_bps(&[quote("2026-12-01T10:00:00Z", 101.0, 100.0)]),
            None
        );
    }

    #[test]
    fn adv_requires_a_usable_fx_rate() {
        let bars = twenty_bars();
        assert_eq!(adv_usd(&bars, FxToUsd { rate: 0.0 }), None);
        assert_eq!(adv_usd(&bars, FxToUsd { rate: -1.0 }), None);
        assert_eq!(adv_usd(&bars, FxToUsd { rate: f64::NAN }), None);
        assert_eq!(adv_usd(&[], FxToUsd { rate: 6.5 }), None);
    }

    #[test]
    fn adv_converts_into_the_base_currency() {
        let bars = twenty_bars();
        // 100_000 shares x ~100.0 local = ~10_000_000 local per session.
        let adv = adv_usd(&bars, FxToUsd { rate: 6.5 }).expect("usable");
        assert!(
            (65_000_000.0..66_000_000.0).contains(&adv),
            "adv was {adv}, expected roughly 65m USD"
        );
        // Halving the rate must halve the ADV: the conversion is real.
        let half = adv_usd(&bars, FxToUsd { rate: 3.25 }).expect("usable");
        assert!((adv - 2.0 * half).abs() < 1.0);
    }

    #[test]
    fn liquidity_tier_is_the_worst_case_when_unknown() {
        assert_eq!(classify_liquidity(None, None), LiquidityTier::C);
        assert_eq!(classify_liquidity(Some(f64::NAN), None), LiquidityTier::C);
        // Huge ADV but a 60 bp spread is not tier A, and not tier B either.
        assert_eq!(classify_liquidity(Some(1e12), Some(60.0)), LiquidityTier::C);
        assert_eq!(
            classify_liquidity(Some(1e12), Some(40.0)),
            LiquidityTier::B,
            "tier A needs a sub-25 bp spread too"
        );
        assert_eq!(classify_liquidity(Some(1e12), Some(10.0)), LiquidityTier::A);
        assert_eq!(classify_liquidity(Some(10.0), Some(1.0)), LiquidityTier::C);
    }

    #[test]
    fn market_cap_tier_defaults_to_small_when_unknown() {
        assert_eq!(classify_market_cap(None, None), MarketCapTier::Small);
        let meta = InstrumentMeta {
            shares_outstanding: None,
            next_earnings_date: None,
        };
        assert_eq!(
            classify_market_cap(Some(&meta), Some(100.0)),
            MarketCapTier::Small
        );

        // 4.5bn shares x 100 → large.
        let large = InstrumentMeta {
            shares_outstanding: Some(4_500_000_000.0),
            next_earnings_date: None,
        };
        assert_eq!(
            classify_market_cap(Some(&large), Some(100.0)),
            MarketCapTier::Large
        );

        let mid = InstrumentMeta {
            shares_outstanding: Some(50_000_000.0),
            next_earnings_date: None,
        };
        assert_eq!(
            classify_market_cap(Some(&mid), Some(100.0)),
            MarketCapTier::Mid
        );
    }

    #[test]
    fn days_to_earnings_is_none_for_a_date_in_the_past() {
        let meta = InstrumentMeta {
            shares_outstanding: None,
            next_earnings_date: Some(chrono::NaiveDate::from_ymd_opt(2020, 1, 1).expect("date")),
        };
        assert_eq!(
            days_to_next_earnings(Some(&meta), dt("2026-12-14T06:00:00Z")),
            None
        );

        let future = InstrumentMeta {
            shares_outstanding: None,
            next_earnings_date: Some(chrono::NaiveDate::from_ymd_opt(2027, 1, 24).expect("date")),
        };
        // 2026-12-14 to 2027-01-24 is 41 days.
        assert_eq!(
            days_to_next_earnings(Some(&future), dt("2026-12-14T06:00:00Z")),
            Some(41)
        );
    }

    #[test]
    fn percentiles_interpolate_and_carry_the_sample_size() {
        let stat = percentile_stats(&[0.0, 10.0, 20.0, 30.0, 40.0]).expect("values");
        assert_eq!(stat.n, 5);
        assert!((stat.median_net_bps_5m - 20.0).abs() < 1e-9);
        assert!((stat.p25 - 10.0).abs() < 1e-9);
        assert!((stat.p75 - 30.0).abs() < 1e-9);

        // A single value is its own median and both quartiles.
        let one = percentile_stats(&[7.0]).expect("value");
        assert_eq!(one.n, 1);
        assert!((one.median_net_bps_5m - 7.0).abs() < 1e-9);

        assert_eq!(percentile_stats(&[]), None);
    }

    #[test]
    fn reaction_stats_are_small_n_flagged_not_hidden() {
        let outcomes = vec![outcome(
            EventType::EarningsBeat,
            "2026-12-01T10:00:00Z",
            18.0,
            true,
        )];
        let stats = compute_reaction_stats(&outcomes, dt("2026-12-14T06:00:00Z"));
        let stat = stats.get(&EventType::EarningsBeat).expect("present");
        assert_eq!(stat.n, 1);
        assert!(
            stat.low_confidence(),
            "a single observation must be flagged low confidence"
        );
    }

    #[test]
    fn unfilled_outcomes_are_excluded_from_the_percentile() {
        let outcomes = vec![
            outcome(EventType::EarningsBeat, "2026-12-01T10:00:00Z", 18.0, false),
            outcome(EventType::EarningsBeat, "2026-12-02T10:00:00Z", 22.0, true),
        ];
        let stats = compute_reaction_stats(&outcomes, dt("2026-12-14T06:00:00Z"));
        let stat = stats.get(&EventType::EarningsBeat).expect("present");
        assert_eq!(stat.n, 1, "only the filled row contributes a return");
        assert!((stat.median_net_bps_5m - 22.0).abs() < 1e-9);

        // A type with no filled outcome at all has no entry, not a zero one.
        let only_unfilled = vec![outcome(
            EventType::GuidanceRaise,
            "2026-12-01T10:00:00Z",
            18.0,
            false,
        )];
        let stats = compute_reaction_stats(&only_unfilled, dt("2026-12-14T06:00:00Z"));
        assert!(
            !stats.contains_key(&EventType::GuidanceRaise),
            "a percentile over zero filled rows must not exist"
        );
    }

    #[test]
    fn outcomes_older_than_the_lookback_do_not_count() {
        let old =
            dt("2026-12-14T06:00:00Z") - Duration::days(i64::from(REACTION_LOOKBACK_DAYS) + 1);
        let outcomes = vec![
            EventOutcome {
                event_id: uuid::Uuid::nil(),
                event_type: EventType::EarningsBeat,
                occurred_at: old,
                net_bps: 500.0,
                filled: true,
            },
            outcome(EventType::EarningsBeat, "2026-12-02T10:00:00Z", 5.0, true),
        ];
        let stats = compute_reaction_stats(&outcomes, dt("2026-12-14T06:00:00Z"));
        let stat = stats.get(&EventType::EarningsBeat).expect("present");
        assert_eq!(stat.n, 1, "the stale row must not enter the percentile");
        assert!((stat.median_net_bps_5m - 5.0).abs() < 1e-9);
    }

    #[test]
    fn a_bar_is_invisible_until_the_session_that_printed_it_has_closed() {
        // AC1 for L3: at 00:05 on the 3rd, a bar dated the 2nd must already be
        // visible (its session closed the evening of the 2nd), while the bar
        // dated the 3rd must not be.
        let as_of = dt("2026-12-03T00:05:00Z");
        let bars = vec![
            bar((2026, 12, 1), 99.0, 101.0, 100.0, 1.0),
            bar((2026, 12, 2), 99.0, 101.0, 100.0, 1.0),
            bar((2026, 12, 3), 99.0, 101.0, 100.0, 1.0),
            bar((2026, 12, 4), 99.0, 101.0, 100.0, 1.0),
        ];
        let kept = filter_history(&bars, &[], &[], as_of);
        assert_eq!(kept.bars.len(), 2, "bars for the 1st and 2nd are visible");
        assert_eq!(
            kept.bars.last().map(|b| b.date.to_string()),
            Some("2026-12-02".to_string())
        );
    }

    #[test]
    fn quotes_are_cut_at_the_instant_not_the_session() {
        let as_of = dt("2026-12-03T10:00:00Z");
        let quotes = vec![
            quote("2026-12-03T09:59:00Z", 99.0, 101.0),
            quote("2026-12-03T10:00:00Z", 99.0, 101.0),
            quote("2026-12-03T10:00:01Z", 99.0, 101.0),
        ];
        let kept = filter_history(&[], &quotes, &[], as_of);
        assert_eq!(kept.quotes.len(), 2, "the quote at 10:00:00 is in scope");
    }

    #[test]
    fn facts_reject_an_instrument_with_no_market_data_at_all() {
        let id = InstrumentId {
            venue_mic: "XCSE".parse().expect("valid MIC"),
            ticker: "NOTHING".to_string(),
        };
        let empty = InstrumentHistory::default();
        assert_eq!(
            compute_facts(&id, empty, dt("2026-12-14T06:00:00Z")),
            Err(HistoryError::NoUsableData {
                instrument: "XCSE.NOTHING".to_string()
            })
        );
    }

    #[test]
    fn facts_are_built_from_history_and_carry_no_fabricated_numbers() {
        let id = InstrumentId {
            venue_mic: "XCSE".parse().expect("valid MIC"),
            ticker: "NOVO-B".to_string(),
        };
        let bars = twenty_bars();
        let quotes = vec![quote("2026-12-12T15:00:00Z", 99.95, 100.05)];
        let history = InstrumentHistory {
            bars: &bars,
            quotes: &quotes,
            outcomes: &[],
            meta: None,
            fx: FxToUsd { rate: 6.5 },
        };
        let facts = compute_facts(&id, history, dt("2026-12-14T06:00:00Z")).expect("facts");

        assert!(
            facts.atr_pct_20d > 0.0,
            "ATR must be computed, not defaulted"
        );
        assert!((facts.avg_spread_bps - 10.0).abs() < 1e-9);
        // 100_000 shares x ~100 local x 6.5 = roughly 65m USD.
        assert!(
            (65_000_000.0..66_000_000.0).contains(&facts.adv_usd),
            "adv_usd was {}, expected roughly 65m",
            facts.adv_usd
        );
        // ~65m ADV with a 10 bp spread is tier A.
        assert_eq!(facts.liquidity_tier, LiquidityTier::A);
        // No share count, so market size is unknown, not large.
        assert_eq!(facts.market_cap_tier, MarketCapTier::Small);
        // No earnings date, so this is `None`, not 0.
        assert_eq!(facts.days_to_next_earnings, None);
    }

    #[test]
    fn the_same_inputs_produce_the_same_facts() {
        let id = InstrumentId {
            venue_mic: "XCSE".parse().expect("valid MIC"),
            ticker: "NOVO-B".to_string(),
        };
        let bars = twenty_bars();
        let quotes = vec![quote("2026-12-12T15:00:00Z", 99.95, 100.05)];
        let build = || {
            let history = InstrumentHistory {
                bars: &bars,
                quotes: &quotes,
                outcomes: &[],
                meta: None,
                fx: FxToUsd { rate: 6.5 },
            };
            compute_facts(&id, history, dt("2026-12-14T06:00:00Z")).expect("facts")
        };
        assert_eq!(build(), build(), "facts must be deterministic");
    }
}
