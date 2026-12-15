//! The risk governor: one owner of every limit that competes for capital
//! (story SS-22, addendum §3.4).
//!
//! Before this existed the engine had `RiskLimits`, which is a *per-order* check:
//! shares, notional, slippage. Nothing owned the quantities that only exist when
//! several signals compete at once — how much cash is committed, how much gross
//! exposure is open, how many positions may be opened today, and how much
//! realised P&L may be lost before trading stops. The most visible symptom was
//! that `max_positions` was read from config and then never enforced, so a
//! second qualifying event in the same instant silently *replaced* the first
//! position: the position was dropped without ever being sold.
//!
//! ## Why `reserve` and `release` rather than a check
//!
//! A check asks "is this order too big" and lets the caller decide. That is not
//! enough under contention: two orders individually inside the cap can together
//! breach it, and whichever one loses that race must know it lost. So the
//! governor *takes* the capital when an order is submitted and gives it back
//! when the order does not fill, fills smaller than asked, or the position is
//! closed. A reservation that is never released is a leak the report can see,
//! which is what makes the accounting auditable rather than merely careful.
//!
//! ## Deliberately not in here
//!
//! No clock of its own. The caller passes `now` for the day roll, so a test can
//! run the same governor across a day boundary without sleeping.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDate, Utc};

use crate::config::GovernorConfig;

/// Why the governor refused to let capital be committed.
///
/// The reason is stable text on purpose: it is what a competing-signal report
/// shows, and it is what an operator needs to see to know *which* limit a burst
/// actually hit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DenialReason {
    /// `max_positions` is already open.
    MaxPositions,
    /// Opening another position today would exceed `max_positions_per_day`.
    PositionsPerDay { requested: u32, allowed: u32 },
    /// Realised P&L today is already at or past the daily loss limit.
    DailyLoss { realised: f64, limit: f64 },
    /// Not enough uncommitted buying power remains for this notional.
    BuyingPower { requested: f64, available: f64 },
    /// Not enough uncommitted gross-exposure room remains for this notional.
    Exposure { requested: f64, available: f64 },
}

impl DenialReason {
    /// The stable machine-readable code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxPositions => "MAX_POSITIONS",
            Self::PositionsPerDay { .. } => "POSITIONS_PER_DAY",
            Self::DailyLoss { .. } => "DAILY_LOSS_LIMIT",
            Self::BuyingPower { .. } => "BUYING_POWER",
            Self::Exposure { .. } => "GROSS_EXPOSURE",
        }
    }

    /// A short human-readable reason for a report line.
    #[must_use]
    pub fn detail(self) -> String {
        match self {
            Self::MaxPositions => "max_positions already open".to_string(),
            Self::PositionsPerDay { requested, allowed } => {
                format!("position {requested} of the day exceeds the {allowed} per-day cap")
            }
            Self::DailyLoss { realised, limit } => {
                format!("realised {realised:.2} is past the daily loss limit {limit:.2}")
            }
            Self::BuyingPower {
                requested,
                available,
            } => format!(
                "notional {requested:.2} exceeds the {available:.2} of uncommitted buying power"
            ),
            Self::Exposure {
                requested,
                available,
            } => {
                format!("notional {requested:.2} exceeds the {available:.2} of exposure room")
            }
        }
    }
}

impl std::fmt::Display for DenialReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What the governor is holding right now, for a report or an audit record.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GovernorSnapshot {
    /// Cash committed to open positions, in the base currency.
    pub reserved_cash: f64,
    /// Gross notional of open positions, in the base currency.
    pub gross_exposure: f64,
    /// Positions opened so far today, whether open or already closed.
    pub positions_opened_today: u32,
    /// Realised P&L accumulated today, in the base currency.
    pub realised_pnl_today: f64,
    /// Sum of every reservation ever released. Equals `reserved_cash` plus
    /// whatever has already been settled, and it is how a leak is spotted:
    /// `reserved_cash + released_cash` must equal everything ever reserved.
    pub released_cash: f64,
}

/// The single in-memory owner of every limit that competes for capital.
///
/// Not `Clone` on purpose: two copies could each reserve against the same
/// buying power and both would believe the accounting.
#[derive(Debug)]
pub struct RiskGovernor {
    config: GovernorConfig,
    reserved_cash: f64,
    gross_exposure: f64,
    released_cash: f64,
    /// Positions opened on the day currently being counted.
    positions_opened_today: u32,
    /// The day `positions_opened_today` belongs to.
    day: NaiveDate,
    realised_pnl_today: f64,
    /// How many times each denial has fired, for the §3.5 deny-count report.
    denials: HashMap<&'static str, u64>,
}

impl RiskGovernor {
    /// Build a governor from the `[risk_governor]` config section.
    #[must_use]
    pub fn new(config: GovernorConfig) -> Self {
        Self {
            config,
            reserved_cash: 0.0,
            gross_exposure: 0.0,
            released_cash: 0.0,
            positions_opened_today: 0,
            day: Utc::now().date_naive(),
            realised_pnl_today: 0.0,
            denials: HashMap::new(),
        }
    }

    /// The limits this governor enforces.
    #[must_use]
    pub const fn config(&self) -> &GovernorConfig {
        &self.config
    }

    /// Roll the per-day counters when `now` falls on a new day.
    ///
    /// Called by the engine each iteration rather than on a timer, so a burst
    /// that straddles midnight resets exactly where it should and a test can
    /// drive the same governor across a boundary with one call.
    pub fn roll_day(&mut self, now: DateTime<Utc>) {
        let today = now.date_naive();
        if today != self.day {
            self.day = today;
            self.positions_opened_today = 0;
            self.realised_pnl_today = 0.0;
        }
    }

    /// Buy buying-power room that is not already committed, in base currency.
    fn available_buying_power(&self) -> f64 {
        (self.config.buying_power - self.reserved_cash).max(0.0)
    }

    /// Gross-exposure room that is not already committed, in base currency.
    fn available_exposure(&self) -> f64 {
        (self.config.max_gross_exposure - self.gross_exposure).max(0.0)
    }

    /// Reserve `notional` for a buy that is about to be submitted.
    ///
    /// `open_positions` is the caller's own count and `max_positions` is the cap
    /// it is measured against, both passed in so the governor never keeps a
    /// second, drifting copy of a limit that `[risk]` already owns. A reservation
    /// that succeeds *must* be given back through [`RiskGovernor::release`] or
    /// [`RiskGovernor::settle_close`]: nothing here releases on a timer or on
    /// drop.
    ///
    /// # Errors
    ///
    /// Returns the first limit that would be breached, in a fixed order, and
    /// records the denial for the §3.5 report.
    pub fn reserve(
        &mut self,
        notional: f64,
        open_positions: usize,
        max_positions: u32,
    ) -> Result<(), DenialReason> {
        let deny = |reason: DenialReason, this: &mut Self| {
            *this.denials.entry(reason.as_str()).or_insert(0) += 1;
            Err(reason)
        };

        // 1. Positions. The cheapest and most common denial in a burst, and the
        // one that used to be silently ignored.
        if open_positions as u32 >= max_positions {
            return deny(DenialReason::MaxPositions, self);
        }

        // 2. The daily position budget. Opening, not holding: a close frees the
        // slot but not the day's entry.
        let requested = self.positions_opened_today.saturating_add(1);
        if requested > self.config.max_positions_per_day {
            return deny(
                DenialReason::PositionsPerDay {
                    requested,
                    allowed: self.config.max_positions_per_day,
                },
                self,
            );
        }

        // 3. Realised loss. Checked on realised P&L only: an unrealised mark
        // moving against you is not a loss, and stopping on one would stop on
        // ordinary market noise.
        if self.realised_pnl_today <= -self.config.daily_loss_limit {
            return deny(
                DenialReason::DailyLoss {
                    realised: self.realised_pnl_today,
                    limit: self.config.daily_loss_limit,
                },
                self,
            );
        }

        // 4. Cash. Denied when the uncommitted balance cannot cover it, so two
        // simultaneous buys cannot both believe they fit.
        let available = self.available_buying_power();
        if notional > available {
            return deny(
                DenialReason::BuyingPower {
                    requested: notional,
                    available,
                },
                self,
            );
        }

        // 5. Exposure. Separate from cash because a position's exposure is what
        // is at risk, which is not the same as the cash behind it.
        let available = self.available_exposure();
        if notional > available {
            return deny(
                DenialReason::Exposure {
                    requested: notional,
                    available,
                },
                self,
            );
        }

        self.reserved_cash += notional;
        self.gross_exposure += notional;
        self.positions_opened_today = requested;
        Ok(())
    }

    /// Give back a reservation made by [`RiskGovernor::reserve`].
    ///
    /// Used when the order is refused, resting without a fill, or fills for
    /// fewer shares than asked: the capital was never committed, so it is not
    /// exposure and not realised. The exposure side is released in full because
    /// a partial fill re-reserves only what actually filled.
    pub fn release(&mut self, notional: f64) {
        self.reserved_cash = (self.reserved_cash - notional).max(0.0);
        self.gross_exposure = (self.gross_exposure - notional).max(0.0);
        self.released_cash += notional;
    }

    /// Settle a closed position: release its entry reservation and record the
    /// realised P&L it produced.
    ///
    /// `net_pnl` is in the base currency, because a DKK position's loss must be
    /// comparable to a DKK limit (SS-10). The entry reservation is what was
    /// taken, so it is what is returned.
    pub fn settle_close(&mut self, entry_notional: f64, net_pnl: f64) {
        self.release(entry_notional);
        self.realised_pnl_today += net_pnl;
    }

    /// What the governor holds right now.
    #[must_use]
    pub fn snapshot(&self) -> GovernorSnapshot {
        GovernorSnapshot {
            reserved_cash: self.reserved_cash,
            gross_exposure: self.gross_exposure,
            positions_opened_today: self.positions_opened_today,
            realised_pnl_today: self.realised_pnl_today,
            released_cash: self.released_cash,
        }
    }

    /// How many times each denial has fired, sorted by code for stable output.
    #[must_use]
    pub fn deny_counts(&self) -> Vec<(&'static str, u64)> {
        let mut rows: Vec<_> = self
            .denials
            .iter()
            .map(|(code, count)| (*code, *count))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        rows
    }

    /// Total denials across every reason.
    #[must_use]
    pub fn total_denials(&self) -> u64 {
        self.denials.values().sum()
    }
}

impl Default for RiskGovernor {
    /// Built from the default `[risk_governor]` section, the same default the
    /// config loader uses.
    fn default() -> Self {
        Self::new(GovernorConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The position cap the caller passes in: one concurrent position, the POC default.
    const MAX_POS: u32 = 1;

    /// A governor with one position and enough room to make the arithmetic
    /// readable: 10_000 buying power, 20_000 exposure room.
    fn governor() -> RiskGovernor {
        RiskGovernor::new(GovernorConfig {
            buying_power: 10_000.0,
            max_gross_exposure: 20_000.0,
            max_positions_per_day: 2,
            daily_loss_limit: 500.0,
        })
    }

    /// The governor is a state machine, so each test starts from one.
    fn reserve_ok(g: &mut RiskGovernor, notional: f64) {
        g.reserve(notional, 0, MAX_POS)
            .expect("room for this notional");
    }

    #[test]
    fn a_reservation_takes_cash_and_exposure_together() {
        let mut g = governor();
        reserve_ok(&mut g, 4_000.0);

        let snapshot = g.snapshot();
        assert_eq!(snapshot.reserved_cash, 4_000.0);
        assert_eq!(snapshot.gross_exposure, 4_000.0);
        assert_eq!(snapshot.positions_opened_today, 1);
        assert_eq!(g.total_denials(), 0);
    }

    #[test]
    fn the_position_cap_denies_a_second_concurrent_position() {
        let mut g = governor();
        reserve_ok(&mut g, 4_000.0);

        // One position is already open, and `max_positions` is 1.
        let err = g
            .reserve(1_000.0, 1, MAX_POS)
            .expect_err("a second position is denied");
        assert_eq!(err, DenialReason::MaxPositions);
        assert_eq!(g.total_denials(), 1);

        // Nothing was taken for the denied order, so the books still balance.
        assert_eq!(g.snapshot().reserved_cash, 4_000.0);
    }

    /// The bug SS-22 exists to fix: without this check the second event would
    /// have opened a position and silently dropped the first.
    #[test]
    fn a_refused_reservation_changes_nothing() {
        let mut g = governor();
        reserve_ok(&mut g, 4_000.0);
        let before = g.snapshot();

        let _ = g.reserve(6_000.0, 1, MAX_POS);

        assert_eq!(g.snapshot(), before, "a denial must not move the books");
    }

    #[test]
    fn buying_power_is_denied_against_the_uncommitted_balance() {
        let mut g = governor();
        reserve_ok(&mut g, 7_000.0);

        // 3_000 of buying power is left, so 4_000 does not fit even though no
        // position cap applies (the caller reports zero open positions).
        let err = g
            .reserve(4_000.0, 0, MAX_POS)
            .expect_err("not enough uncommitted cash");
        assert_eq!(
            err,
            DenialReason::BuyingPower {
                requested: 4_000.0,
                available: 3_000.0
            }
        );
    }

    #[test]
    fn exposure_is_a_separate_limit_from_buying_power() {
        // Buying power is plentiful but exposure is tight, so the exposure limit
        // is what fires and not the cash limit.
        let mut g = RiskGovernor::new(GovernorConfig {
            buying_power: 100_000.0,
            max_gross_exposure: 5_000.0,
            max_positions_per_day: 10,
            daily_loss_limit: 500.0,
        });

        // The caller reports no open positions and allows five, so the position
        // cap passes and the exposure limit is what fires.
        let err = g
            .reserve(6_000.0, 0, 5)
            .expect_err("exposure room is what runs out first");
        assert_eq!(
            err,
            DenialReason::Exposure {
                requested: 6_000.0,
                available: 5_000.0
            }
        );
    }

    #[test]
    fn the_daily_position_budget_counts_openings_not_holdings() {
        let mut g = governor();
        reserve_ok(&mut g, 1_000.0);
        // Close it: the position slot frees, the day's opening does not.
        g.settle_close(1_000.0, -50.0);

        // Second opening of the day is inside the cap.
        reserve_ok(&mut g, 1_000.0);
        assert_eq!(g.snapshot().positions_opened_today, 2);

        let err = g
            .reserve(1_000.0, 0, MAX_POS)
            .expect_err("the day's openings are used up");
        assert_eq!(
            err,
            DenialReason::PositionsPerDay {
                requested: 3,
                allowed: 2
            }
        );
    }

    #[test]
    fn a_loss_at_the_limit_stops_further_entries() {
        let mut g = governor();
        reserve_ok(&mut g, 1_000.0);
        g.settle_close(1_000.0, -500.0);

        let err = g
            .reserve(1_000.0, 0, MAX_POS)
            .expect_err("the loss limit is reached");
        assert_eq!(
            err,
            DenialReason::DailyLoss {
                realised: -500.0,
                limit: 500.0
            }
        );
    }

    /// An unrealised loss must not stop trading: only realised P&L counts.
    #[test]
    fn an_unrealised_loss_does_not_stop_trading() {
        let mut g = governor();
        // No close, so nothing is realised and the limit is untouched.
        let _ = g.reserve(1_000.0, 0, MAX_POS);
        assert_eq!(g.snapshot().realised_pnl_today, 0.0);
    }

    #[test]
    fn release_returns_exactly_what_was_reserved() {
        let mut g = governor();
        reserve_ok(&mut g, 4_000.0);
        g.release(4_000.0);

        let snapshot = g.snapshot();
        assert_eq!(snapshot.reserved_cash, 0.0);
        assert_eq!(snapshot.gross_exposure, 0.0);
        assert_eq!(snapshot.released_cash, 4_000.0);
    }

    /// The engine's real sequence, end to end: reserve, partial fill releases
    /// the unfilled part, then the close settles what actually filled.
    ///
    /// This is the leak check that matters. `reserved_cash` plus everything
    /// ever released must equal everything ever taken, with nothing lost or
    /// manufactured in between.
    #[test]
    fn released_plus_reserved_equals_everything_taken() {
        let mut g = governor();
        // Submitted at 4_000: the whole notional is taken.
        reserve_ok(&mut g, 4_000.0);
        // A 60% fill: 2_400 stays committed, 1_600 goes back.
        g.release(1_600.0);
        // The position closes: what filled is released and booked.
        g.settle_close(2_400.0, 120.0);

        let snapshot = g.snapshot();
        assert_eq!(
            snapshot.reserved_cash + snapshot.released_cash,
            4_000.0,
            "the books must balance against what was ever taken"
        );
        assert_eq!(snapshot.reserved_cash, 0.0, "nothing stays committed");
        assert_eq!(snapshot.gross_exposure, 0.0, "nothing stays exposed");
        assert_eq!(snapshot.released_cash, 4_000.0);
        assert_eq!(snapshot.realised_pnl_today, 120.0);
    }

    #[test]
    fn a_settle_close_records_realised_pnl_and_frees_exposure() {
        let mut g = governor();
        reserve_ok(&mut g, 4_000.0);
        g.settle_close(4_000.0, 250.0);

        let snapshot = g.snapshot();
        assert_eq!(snapshot.reserved_cash, 0.0);
        assert_eq!(snapshot.gross_exposure, 0.0);
        assert_eq!(snapshot.realised_pnl_today, 250.0);
    }

    #[test]
    fn release_cannot_drive_the_books_negative() {
        let mut g = governor();
        reserve_ok(&mut g, 1_000.0);
        // Releasing more than was taken must not manufacture capital.
        g.release(9_000.0);

        let snapshot = g.snapshot();
        assert_eq!(snapshot.reserved_cash, 0.0);
        assert_eq!(snapshot.gross_exposure, 0.0);
    }

    #[test]
    fn rolling_the_day_resets_the_daily_counters() {
        let mut g = governor();
        reserve_ok(&mut g, 1_000.0);
        g.settle_close(1_000.0, -100.0);

        let tomorrow = Utc::now() + chrono::Duration::days(1);
        g.roll_day(tomorrow);

        let snapshot = g.snapshot();
        assert_eq!(snapshot.positions_opened_today, 0);
        assert_eq!(snapshot.realised_pnl_today, 0.0);
        // Cash is untouched: a new day does not invent money.
        assert_eq!(snapshot.reserved_cash, 0.0);
    }

    /// Rolling the same day twice must not wipe the counters.
    ///
    /// The time is derived from the local calendar rather than `now + N hours`,
    /// because adding a fixed offset crosses midnight for some start times and
    /// would make this test fail only in the last hours of the day — a
    /// date-dependent failure on an unrelated change. `date_naive` on a time
    /// some hours before the day ends keeps the same day by construction.
    #[test]
    fn rolling_within_a_day_changes_nothing() {
        let mut g = governor();
        reserve_ok(&mut g, 1_000.0);

        // Three hours after midday is always the same calendar day.
        let mid_day = Utc::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .expect("midday is a valid time")
            .and_utc();
        g.roll_day(mid_day + chrono::Duration::hours(3));

        let snapshot = g.snapshot();
        assert_eq!(snapshot.positions_opened_today, 1);
        assert_eq!(snapshot.reserved_cash, 1_000.0);
    }

    #[test]
    fn deny_counts_are_reported_per_reason() {
        let mut g = governor();
        reserve_ok(&mut g, 1_000.0);
        let _ = g.reserve(1_000.0, 1, MAX_POS);
        let _ = g.reserve(1_000.0, 1, MAX_POS);
        let _ = g.reserve(99_000.0, 0, MAX_POS);

        let counts = g.deny_counts();
        assert_eq!(counts, vec![("BUYING_POWER", 1), ("MAX_POSITIONS", 2)]); // sorted by code
        assert_eq!(g.total_denials(), 3);
    }
}
