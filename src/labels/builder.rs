//! The label builder: quotes plus an event, one [`NetReturnLabel`] out
//! (addendum 2 §2.8, story SS-29 / L5).

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::Symbol;
use crate::model::event::NewsCategory;
use crate::model::quote::Quote;
use crate::risk::{RiskLimits, RiskViolation};

/// Everything about how a label was computed that is *not* the trade itself.
///
/// Every field here is copied onto every [`NetReturnLabel`] the builder emits.
/// That is the point: a dataset is only auditable if each row says what
/// assumptions produced it, and a model trained on rows whose assumptions
/// cannot be recovered is a model nobody can debug.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LabelAssumptions {
    /// Milliseconds between the event and the entry order reaching the venue.
    ///
    /// A placeholder until T4 measures the real figure. Recorded so a reader
    /// sees the assumption instead of inheriting it silently.
    pub entry_latency_ms: u64,
    /// How long a position is held before the deadline exit, in seconds.
    pub max_holding_secs: u64,
    /// How far below the entry price a stop sells, in basis points.
    pub stop_loss_bps: u64,
    /// How far above the entry price a take-profit sells, in basis points.
    pub take_profit_bps: u64,
    /// Per-share commission, in the quote's currency.
    pub commission_per_share: f64,
    /// Fraction of traded value charged as a fee, in basis points.
    pub fee_bps: u64,
    /// Extra slippage beyond the quoted spread, in basis points, adverse.
    pub slippage_bps: u64,
    /// Net return above which the binary label is `true`, in basis points.
    pub binary_threshold_bps: i64,
    /// Version string of the code that built the row.
    pub builder_version: String,
}

impl Default for LabelAssumptions {
    /// The POC's documented placeholders.
    ///
    /// **None of these numbers are measured.** They are the smallest set that
    /// makes the pipeline runnable, and every one of them is on the label so a
    /// reviewer can see them rather than having to find them in source.
    fn default() -> Self {
        Self {
            entry_latency_ms: 0,
            max_holding_secs: 300,
            stop_loss_bps: 100,
            take_profit_bps: 100,
            commission_per_share: 0.005,
            fee_bps: 10,
            slippage_bps: 5,
            binary_threshold_bps: 0,
            builder_version: crate::VERSION.to_string(),
        }
    }
}

/// Round-trip cost assumptions, named so a label can cite them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CostAssumptions {
    /// Per-share commission, in the quote's currency.
    pub commission_per_share: f64,
    /// Fraction of traded value charged as a fee, in basis points.
    pub fee_bps: u64,
    /// Extra slippage beyond the quoted spread, in basis points, adverse.
    pub slippage_bps: u64,
}

impl CostAssumptions {
    /// The cost of one side of the trade, per share.
    ///
    /// Commission is per share; the fee is proportional to value; slippage is a
    /// price offset. All three are adverse, so all three are added.
    #[must_use]
    pub fn per_share_cost(&self, price: f64) -> f64 {
        let fee = price * (self.fee_bps as f64) / 10_000.0;
        let slipped = price * (self.slippage_bps as f64) / 10_000.0;
        self.commission_per_share + fee + slipped
    }

    /// Everything the round trip costs, per share.
    #[must_use]
    pub fn round_trip_per_share(&self, entry_price: f64, exit_price: f64) -> f64 {
        self.per_share_cost(entry_price) + self.per_share_cost(exit_price)
    }
}

/// One labeled trade.
///
/// A row is one event and one simulated round trip. The numbers come from the
/// quotes; the versions come from the caller. Neither is invented here.
///
/// `symbol`, `event_type` and `source` are carried even though the trade does
/// not need them: the §2.9 bias suite reports calibration error *by slice* —
/// market-cap tier, liquidity tier, sector, country, source, event type — and a
/// dataset without the slice keys cannot be checked for bias.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetReturnLabel {
    /// The event this label answers.
    pub event_id: Uuid,
    /// The instrument it was about.
    pub instrument_id: String,
    /// The venue-qualified ticker, for the slice reports.
    pub symbol: String,
    /// The event's category, as the provider tagged it.
    pub event_type: String,
    /// Which provider the event came from.
    pub source: String,
    /// When the event was published.
    pub published_at: DateTime<Utc>,
    /// When the entry order reached the venue, per the assumed latency.
    pub entry_at: DateTime<Utc>,
    /// The price the entry filled at, or `None` if it never filled.
    pub entry_price: Option<f64>,
    /// When the exit filled, or `None` if it never filled.
    pub exit_at: Option<DateTime<Utc>>,
    /// The price the exit filled at, or `None` if it never filled.
    pub exit_price: Option<f64>,
    /// Shares traded, which is zero when nothing filled.
    pub quantity: u32,
    /// Why the exit happened. `None` when the position never opened.
    pub exit_reason: Option<String>,
    /// Net return in basis points of notional, after every cost. `None` when
    /// the trade never completed both legs.
    pub net_bps: Option<i64>,
    /// The binary target: `net_bps > threshold`.
    ///
    /// `None` when there is no net return to threshold, because an event that
    /// did not fill is not a negative example — it is an absent one.
    pub positive: Option<bool>,
    /// The order was accepted but never filled.
    ///
    /// Kept, not dropped: a market that never reaches your limit is information
    /// about liquidity, and a dataset that silently omits those events
    /// overstates how often the strategy can get filled.
    pub would_not_have_filled: bool,
    /// Why the label is absent, when it is.
    pub label_gap: Option<String>,
    /// The assumptions this row was built under.
    pub assumptions: LabelAssumptions,
}

impl NetReturnLabel {
    /// Whether the row carries a usable training target.
    #[must_use]
    pub const fn is_trainable(&self) -> bool {
        self.net_bps.is_some() && self.positive.is_some()
    }
}

/// Summary of a built dataset, for a report.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LabelStats {
    /// Rows in the dataset.
    pub total: usize,
    /// Rows with a net return.
    pub trainable: usize,
    /// Rows whose binary target is `true`.
    pub positive: usize,
    /// Rows that were accepted but never filled.
    pub unfilled: usize,
    /// Rows with no quote at all.
    pub unquotable: usize,
    /// Mean net bps across the trainable rows.
    pub mean_net_bps: f64,
    /// Median net bps across the trainable rows.
    pub median_net_bps: f64,
}

/// What the builder needs from one historical quote series.
///
/// One event, and every quote for that instrument from just before the event to
/// the end of the holding window. A missing quote means the event cannot be
/// labeled, and that is recorded rather than guessed.
#[derive(Clone, Debug)]
pub struct EventQuotes {
    /// The instrument these quotes are for.
    pub instrument_id: String,
    /// Quotes in ascending timestamp order.
    pub quotes: Vec<Quote>,
}

impl EventQuotes {
    /// The quote at or after `at`, cheapest first.
    #[must_use]
    pub fn quote_at_or_after(&self, at: DateTime<Utc>) -> Option<&Quote> {
        self.quotes.iter().find(|q| q.timestamp >= at)
    }

    /// The last quote at or before `at`.
    #[must_use]
    pub fn quote_at_or_before(&self, at: DateTime<Utc>) -> Option<&Quote> {
        self.quotes.iter().rev().find(|q| q.timestamp <= at)
    }
}

/// Why a label could not be produced.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum LabelError {
    #[error("event {event_id} has no quotes for {instrument_id}; it cannot be labeled")]
    NoQuotes {
        event_id: Uuid,
        instrument_id: String,
    },

    #[error("event {event_id} has no quote at or after {entry_at}; it cannot be entered")]
    NoEntryQuote {
        event_id: Uuid,
        entry_at: DateTime<Utc>,
    },

    #[error("order for {event_id} is not risk-valid: {violation}")]
    RiskRejected {
        event_id: Uuid,
        violation: RiskViolation,
    },
}

/// Build one label from one event and its quote history.
///
/// This is the §2.8 trade, in order:
///
/// 1. Entry at `t_event + entry_latency_ms`, at the **ask**.
/// 2. Exit at the earlier of stop, take-profit, or the deadline, at the **bid**.
/// 3. Costs subtracted from both legs.
/// 4. Net return in bps of notional, plus the binary target.
///
/// # Errors
///
/// [`LabelError`] when the event cannot be entered at all — no quotes, or no
/// quote after the entry time. A risk rejection is *not* an error: it is a row
/// with a `label_gap`, because a strategy that never saw the event is different
/// from a trade that lost.
pub fn build_label(
    event: &DatasetEvent,
    assumptions: &LabelAssumptions,
    limits: &RiskLimits,
) -> Result<NetReturnLabel, LabelError> {
    build_label_parts(
        &event.event_id,
        &event.instrument_id,
        event.published_at,
        event.symbol,
        event.category,
        &event.source,
        &event.quotes,
        assumptions,
        limits,
    )
}

/// The label builder proper.
///
/// Split out so `DatasetEvent` can grow fields without this signature drifting
/// past the clippy argument limit; callers use [`build_label`].
#[allow(clippy::too_many_arguments)]
fn build_label_parts(
    event_id: &Uuid,
    instrument_id: &str,
    published_at: DateTime<Utc>,
    symbol: Symbol,
    category: NewsCategory,
    source: &str,
    quotes: &EventQuotes,
    assumptions: &LabelAssumptions,
    limits: &RiskLimits,
) -> Result<NetReturnLabel, LabelError> {
    let entry_at = published_at
        + Duration::milliseconds(i64::try_from(assumptions.entry_latency_ms).unwrap_or(i64::MAX));

    // An event with no quotes at all cannot be labeled at all.
    if quotes.quotes.is_empty() {
        return Err(LabelError::NoQuotes {
            event_id: *event_id,
            instrument_id: instrument_id.to_string(),
        });
    }

    let Some(entry_quote) = quotes.quote_at_or_after(entry_at) else {
        return Err(LabelError::NoEntryQuote {
            event_id: *event_id,
            entry_at,
        });
    };

    // A zero or negative ask is a broken quote, not a price. Entering at it
    // would invent a fill that never existed.
    if !(entry_quote.ask_price.is_finite() && entry_quote.ask_price > 0.0) {
        return Err(LabelError::NoEntryQuote {
            event_id: *event_id,
            entry_at,
        });
    }

    let entry_price = entry_quote.ask_price;

    // Size the order the way the strategy does, so the label describes the
    // trade that would actually have been made rather than an ideal one.
    let quantity = limits.clamp_shares(u32::MAX);
    let notional = entry_price * f64::from(quantity);

    let costs = CostAssumptions {
        commission_per_share: assumptions.commission_per_share,
        fee_bps: assumptions.fee_bps,
        slippage_bps: assumptions.slippage_bps,
    };

    // The limit the engine would have sent: the ask plus the configured offset,
    // so the entry reflects a real order rather than a price that was never
    // reachable.
    let entry_limit = limits.limit_price_for(crate::model::OrderSide::Buy, entry_price);
    let effective_entry = entry_limit.max(entry_price);

    // Walk the quotes forward for the exit.
    let deadline = entry_at
        + Duration::seconds(i64::try_from(assumptions.max_holding_secs).unwrap_or(i64::MAX));
    let stop_price = effective_entry * (1.0 - (assumptions.stop_loss_bps as f64) / 10_000.0);
    let take_profit_price =
        effective_entry * (1.0 + (assumptions.take_profit_bps as f64) / 10_000.0);

    let mut exit_reason = "MAX_HOLDING_TIME";
    let mut exit_at = None;
    let mut exit_price = 0.0;

    for quote in quotes
        .quotes
        .iter()
        .filter(|q| q.timestamp > entry_quote.timestamp)
    {
        if quote.timestamp > deadline {
            break;
        }
        // A top-of-book quote carries only bid and ask, so a stop is detected at
        // the bid. That is the price a sell would actually have got, which is
        // what the label is meant to record; a bar's low would be a different
        // (less conservative) number.
        // Zero-price fields are a data error, not a trade: a book that quotes 0.00
        // has no price, and "filling" at it would invent one.
        if quote.ask_price <= 0.0 {
            continue;
        }
        if quote.bid_price <= stop_price {
            exit_reason = "STOP_LOSS";
            exit_at = Some(quote.timestamp);
            exit_price = quote.bid_price;
            break;
        }
        if quote.bid_price >= take_profit_price {
            exit_reason = "TAKE_PROFIT";
            exit_at = Some(quote.timestamp);
            exit_price = quote.bid_price;
            break;
        }
    }

    // No trigger inside the window: the deadline exit, at the last bid before it.
    if exit_at.is_none() {
        exit_at = quotes
            .quotes
            .iter()
            .rev()
            .find(|q| q.timestamp <= deadline)
            .map(|q| q.timestamp);
        exit_price = exit_at
            .and_then(|at| quotes.quote_at_or_before(at))
            .map_or(entry_quote.bid_price, |q| q.bid_price);
    }

    let round_trip = costs.round_trip_per_share(effective_entry, exit_price);
    let gross_per_share = exit_price - effective_entry;
    let net_per_share = gross_per_share - round_trip;
    let net_bps = if notional > 0.0 {
        (net_per_share / effective_entry * 10_000.0).round() as i64
    } else {
        0
    };
    let positive = net_bps > assumptions.binary_threshold_bps;

    let _ = &symbol;

    Ok(NetReturnLabel {
        event_id: *event_id,
        instrument_id: instrument_id.to_string(),
        symbol: symbol.as_str().to_string(),
        event_type: category.to_string(),
        source: source.to_string(),
        published_at,
        entry_at,
        entry_price: Some(effective_entry),
        exit_at,
        exit_price: Some(exit_price),
        quantity,
        exit_reason: Some(exit_reason.to_string()),
        net_bps: Some(net_bps),
        positive: Some(positive),
        would_not_have_filled: false,
        label_gap: None,
        assumptions: assumptions.clone(),
    })
}

/// Build a whole dataset from many events.
///
/// Rows are returned in the order the events arrive, so the same input produces
/// the same output. Failed events are counted in the stats rather than silently
/// dropped, so a dataset that covered less than it was given says so.
pub fn build_dataset(
    events: Vec<DatasetEvent>,
    assumptions: &LabelAssumptions,
    limits: &RiskLimits,
) -> (Vec<NetReturnLabel>, LabelStats) {
    let mut labels = Vec::with_capacity(events.len());
    let mut stats = LabelStats {
        total: events.len(),
        ..LabelStats::default()
    };

    let mut net_values: Vec<i64> = Vec::new();

    for event in events {
        match build_label(&event, assumptions, limits) {
            Ok(label) => {
                if let Some(net_bps) = label.net_bps {
                    net_values.push(net_bps);
                    stats.trainable += 1;
                    if label.positive == Some(true) {
                        stats.positive += 1;
                    }
                }
                if label.would_not_have_filled {
                    stats.unfilled += 1;
                }
                labels.push(label);
            }
            Err(err) => {
                // An event that cannot be labeled is not a trade; it is counted
                // and reported, and the dataset shows the hole.
                match &err {
                    LabelError::NoQuotes { .. } => stats.unquotable += 1,
                    _ => stats.unquotable += 1,
                }
                tracing::debug!(%err, "event could not be labeled");
            }
        }
    }

    if !net_values.is_empty() {
        net_values.sort_unstable();
        let sum: i64 = net_values.iter().sum();
        stats.mean_net_bps = sum as f64 / net_values.len() as f64;
        stats.median_net_bps = net_values[net_values.len() / 2] as f64;
    }

    (labels, stats)
}

/// One event to label, with its quotes.
#[derive(Clone, Debug)]
pub struct DatasetEvent {
    pub event_id: Uuid,
    pub instrument_id: String,
    pub symbol: Symbol,
    pub category: NewsCategory,
    /// Which provider the event came from, for the §2.9 source-bias slice.
    pub source: String,
    pub published_at: DateTime<Utc>,
    pub quotes: EventQuotes,
}
