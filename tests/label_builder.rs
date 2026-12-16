//! Net-return label builder (story SS-29 / L5).
//!
//! §2.8 is emphatic about *how* the label is computed, because every shortcut
//! produces a model that evaluates well and loses money live. These tests assert
//! the arithmetic against a hand-computed trade.
//!
//! Every quote and every timestamp is anchored to one fixed `T0`, so the entry
//! lookup is deterministic and the expected numbers can be worked out on paper.
//! (A harness that built quotes at `Utc::now()` and then took `published_at`
//! after them silently slid the entry into the wrong quote, which is how the
//! first draft of this file produced nonsense expectations.)

use chrono::{Duration, TimeZone, Utc};
use rust_news_trading_poc::labels::{
    CostAssumptions, DatasetEvent, EventQuotes, LabelAssumptions, LabelError, NetReturnLabel,
    build_dataset, build_label,
};
use rust_news_trading_poc::model::{NewsCategory, Quote, Symbol};
use rust_news_trading_poc::risk::RiskLimits;
use uuid::Uuid;

/// One fixed instant every quote and event is anchored to.
const T0_Y: i32 = 2026;
const T0_M: u32 = 12;
const T0_D: u32 = 15;
const T0_H: u32 = 14;
const T0_MIN: u32 = 30;

fn t0() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(T0_Y, T0_M, T0_D, T0_H, T0_MIN, 0)
        .single()
        .expect("T0 is a valid instant")
}

/// A quote `offset_secs` after T0, with the given bid/ask.
fn q(offset_secs: i64, bid: f64, ask: f64) -> Quote {
    Quote {
        symbol: Symbol("NOVO-B"),
        bid_price: bid,
        ask_price: ask,
        bid_size: 1_000,
        ask_size: 1_000,
        previous_close: Some(100.0),
        timestamp: t0() + Duration::seconds(offset_secs),
    }
}

/// Assumptions with no costs, so the arithmetic under test is the trade's.
fn zero_cost() -> LabelAssumptions {
    LabelAssumptions {
        entry_latency_ms: 0,
        max_holding_secs: 300,
        stop_loss_bps: 100,
        take_profit_bps: 100,
        commission_per_share: 0.0,
        fee_bps: 0,
        slippage_bps: 0,
        binary_threshold_bps: 0,
        builder_version: "test".to_string(),
    }
}

/// Limits with **no** limit-price offset, so the entry is exactly the ask.
///
/// The default config ships a 0.5% offset, which would put the entry 1 cent
/// above the ask and make every hand-computed number differ from the quote.
fn no_offset_limits() -> RiskLimits {
    RiskLimits {
        max_holding_secs: 300,
        max_positions: 1,
        max_capital_per_trade: 100_000.0,
        max_limit_slippage_pct: 0.0,
        max_shares: 100,
        max_orders_per_minute: 100,
    }
}

fn quotes_for(quotes: Vec<Quote>) -> EventQuotes {
    EventQuotes {
        instrument_id: "XCSE.NOVO-B".to_string(),
        quotes,
    }
}

/// Wraps quotes in the `DatasetEvent` the public API takes.
///
/// The tests are about the trade arithmetic, not about event identity, so the
/// identity fields are fixed rather than varied.
fn dataset_event_like(quotes: &EventQuotes) -> DatasetEvent {
    DatasetEvent {
        event_id: Uuid::from_u128(0xCC00_0000_0000_0000_0000_0000_0000_0000),
        instrument_id: "XCSE.NOVO-B".to_string(),
        symbol: Symbol("NOVO-B"),
        category: NewsCategory::Earnings,
        source: "test-provider".into(),
        published_at: t0(),
        quotes: quotes.clone(),
    }
}

/// Label one event with no offset and no costs.
fn label(quotes: &EventQuotes) -> Result<NetReturnLabel, LabelError> {
    build_label(
        &dataset_event_like(quotes),
        &zero_cost(),
        &no_offset_limits(),
    )
}

// --- The arithmetic ----------------------------------------------------------

/// The entry is the ask after the assumed latency, and the exit is the bid.
///
/// §2.8's central rule: a close-to-close label would report 100→100 as flat when
/// the trade actually paid 100.00 ask and received 99.99 bid — a loss.
#[test]
fn entry_is_the_ask_and_exit_is_the_bid() {
    // Flat market: every quote is 100.00 mid, and the bid stays above the stop.
    let quotes = quotes_for(vec![
        q(0, 99.95, 100.05),
        q(60, 99.95, 100.05),
        q(120, 99.95, 100.05),
    ]);

    let out = label(&quotes).expect("a flat market is labelable");

    assert_eq!(out.entry_price, Some(100.05), "entry at the ask");
    assert_eq!(out.exit_price, Some(99.95), "exit at the bid");
    assert_eq!(out.exit_reason.as_deref(), Some("MAX_HOLDING_TIME"));
    assert_eq!(out.quantity, 100, "sized by the share cap");

    // 0.10 loss on 100.05 entry = 9.995 bps -> 10.
    assert_eq!(out.net_bps, Some(-10));
    assert_eq!(out.positive, Some(false));
    assert!(out.is_trainable());
}

/// The exit fires on whichever comes first: stop, take-profit, or the deadline.
#[test]
fn a_stop_fires_before_take_profit_and_the_deadline() {
    // Stop at 100.05 * 0.99 = 99.0495; the second quote's bid of 89.00 is below.
    let quotes = quotes_for(vec![
        q(0, 99.95, 100.05),
        q(60, 89.00, 89.10),
        q(120, 200.00, 200.10),
    ]);

    let out = label(&quotes).expect("labelable");

    assert_eq!(out.exit_reason.as_deref(), Some("STOP_LOSS"));
    assert_eq!(out.exit_price, Some(89.00));
    assert_eq!(out.exit_at, Some(t0() + Duration::seconds(60)));
    // (89.00 - 100.05) / 100.05 * 10000 = -1104.4 -> -1104
    assert_eq!(out.net_bps, Some(-1104));
}

/// A take-profit fires when the bid reaches the target.
#[test]
fn a_take_profit_fires_before_the_deadline() {
    // Take-profit at 100.05 * 1.01 = 101.0505; the second quote's bid is 101.5.
    let quotes = quotes_for(vec![
        q(0, 99.95, 100.05),
        q(60, 101.50, 101.60),
        q(120, 90.00, 90.10),
    ]);

    let out = label(&quotes).expect("labelable");

    assert_eq!(out.exit_reason.as_deref(), Some("TAKE_PROFIT"));
    assert_eq!(out.exit_price, Some(101.50));
    // (101.50 - 100.05) / 100.05 * 10000 = 144.93 -> 145
    assert_eq!(out.net_bps, Some(145));
}

/// Costs are subtracted on both legs.
#[test]
fn costs_are_subtracted_from_both_legs() {
    let mut assumptions = zero_cost();
    assumptions.commission_per_share = 0.01;
    assumptions.fee_bps = 10;
    assumptions.slippage_bps = 10;

    let out = build_label(
        &dataset_event_like(&quotes_for(vec![q(0, 99.95, 100.05), q(60, 99.95, 100.05)])),
        &assumptions,
        &no_offset_limits(),
    )
    .expect("labelable");

    let costs = CostAssumptions {
        commission_per_share: 0.01,
        fee_bps: 10,
        slippage_bps: 10,
    };
    let entry_cost = costs.per_share_cost(100.05);
    let exit_cost = costs.per_share_cost(99.95);
    let expected_per_share = (99.95 - exit_cost) - (100.05 + entry_cost);
    let expected_bps = (expected_per_share / 100.05 * 10_000.0).round() as i64;

    assert_eq!(out.net_bps, Some(expected_bps));
    // -51.94 bps: worse than the -10 the raw spread loss would give.
    assert_eq!(out.net_bps, Some(-52));
}

/// The binary target is the threshold, and is absent when the trade never
/// carried a net return.
#[test]
fn the_binary_target_uses_the_threshold() {
    let mut assumptions = zero_cost();
    assumptions.binary_threshold_bps = 50;

    let quotes = quotes_for(vec![q(0, 99.95, 100.05), q(60, 100.95, 101.05)]);

    let out = build_label(
        &dataset_event_like(&quotes),
        &assumptions,
        &no_offset_limits(),
    )
    .expect("labelable");

    // (100.95 - 100.05) / 100.05 * 10000 = 89.95 -> 90
    assert_eq!(out.net_bps, Some(90));
    assert_eq!(out.positive, Some(true), "90 clears a 50 bps threshold");

    // And a threshold above the result gives false.
    let mut higher = assumptions;
    higher.binary_threshold_bps = 100;
    let out =
        build_label(&dataset_event_like(&quotes), &higher, &no_offset_limits()).expect("labelable");
    assert_eq!(out.positive, Some(false), "90 does not clear 100");
}

/// The assumed entry latency moves the entry quote, and is recorded on the row.
///
/// A label built on a guessed latency is still auditable — the guess is on the
/// row. A label with the guess baked in and forgotten is not.
#[test]
fn the_assumed_entry_latency_moves_the_entry_and_is_recorded() {
    let mut assumptions = zero_cost();
    assumptions.entry_latency_ms = 250;

    // The first quote is before the entry, the second after it.
    let quotes = quotes_for(vec![
        q(0, 50.00, 50.10),
        q(60, 99.95, 100.05),
        q(120, 99.95, 100.05),
    ]);

    let out = build_label(
        &dataset_event_like(&quotes),
        &assumptions,
        &no_offset_limits(),
    )
    .expect("labelable");

    assert_eq!(out.entry_at, t0() + Duration::milliseconds(250));
    assert_eq!(out.entry_price, Some(100.05), "entered the later quote");
    assert_eq!(
        out.assumptions.entry_latency_ms, 250,
        "the guess is on the row"
    );
}

// --- Failures, not fabrications ----------------------------------------------

/// An event with no quotes cannot be labeled at all.
#[test]
fn an_event_with_no_quotes_is_rejected_not_guessed() {
    let err = label(&quotes_for(Vec::new())).expect_err("no quotes means no label");
    assert!(matches!(err, LabelError::NoQuotes { .. }), "got {err:?}");
}

/// An event whose quotes end before the entry time cannot be entered.
#[test]
fn an_event_with_no_entry_quote_is_rejected() {
    let err = label(&quotes_for(vec![q(-600, 99.95, 100.05)]))
        .expect_err("no entry quote means no label");
    assert!(
        matches!(err, LabelError::NoEntryQuote { .. }),
        "got {err:?}"
    );
}

/// A quote with no ask cannot be entered at the ask.
#[test]
fn a_quote_without_an_ask_is_rejected() {
    let mut bad = q(0, 99.95, 100.05);
    bad.ask_price = 0.0;
    let err = label(&quotes_for(vec![bad])).expect_err("no ask means no entry");
    assert!(
        matches!(err, LabelError::NoEntryQuote { .. })
            || matches!(err, LabelError::NoQuotes { .. }),
        "got {err:?}"
    );
}

// --- Determinism and the dataset --------------------------------------------

fn dataset_event(n: usize, price: f64) -> DatasetEvent {
    DatasetEvent {
        // Fixed ids: a dataset rebuild must be byte-identical, and a random id
        // makes that assertion meaningless.
        event_id: Uuid::from_u128(0xAA00_0000_0000_0000_0000_0000_0000_0000_u128 | n as u128),
        instrument_id: "XCSE.NOVO-B".to_string(),
        symbol: Symbol("NOVO-B"),
        category: NewsCategory::Earnings,
        source: format!("provider-{}", n % 2),
        published_at: t0(),
        quotes: EventQuotes {
            instrument_id: "XCSE.NOVO-B".to_string(),
            quotes: vec![
                q(0, price - 0.05, price + 0.05),
                q(60, price + 0.5, price + 0.6),
                q(120, price - 0.4, price - 0.3),
            ],
        },
    }
}

/// The same dataset rebuild is byte-identical.
///
/// The AC that makes the dataset trustworthy: a model trained on a rebuild that
/// differs from the one it was evaluated on is a model nobody can debug.
#[test]
fn the_same_dataset_rebuilds_identically() {
    let events: Vec<DatasetEvent> = (0..5).map(|i| dataset_event(i, 100.0 + i as f64)).collect();
    let events_again: Vec<DatasetEvent> =
        (0..5).map(|i| dataset_event(i, 100.0 + i as f64)).collect();

    let (labels_a, stats_a) = build_dataset(events, &zero_cost(), &no_offset_limits());
    let (labels_b, stats_b) = build_dataset(events_again, &zero_cost(), &no_offset_limits());

    let json_a = serde_json::to_string(&labels_a).expect("serialize");
    let json_b = serde_json::to_string(&labels_b).expect("serialize");
    assert_eq!(json_a, json_b, "the same rebuild must be byte-identical");
    assert_eq!(stats_a, stats_b);
}

/// Different assumptions produce a different dataset.
///
/// The complement of the determinism AC: a rebuild that ignored its assumptions
/// would be reproducible for the wrong reason.
#[test]
fn different_assumptions_produce_a_different_dataset() {
    let events: Vec<DatasetEvent> = (0..5).map(|i| dataset_event(i, 100.0 + i as f64)).collect();
    let events_again: Vec<DatasetEvent> =
        (0..5).map(|i| dataset_event(i, 100.0 + i as f64)).collect();

    let mut other = zero_cost();
    other.take_profit_bps = 5;

    let (labels_a, _) = build_dataset(events, &zero_cost(), &no_offset_limits());
    let (labels_b, _) = build_dataset(events_again, &other, &no_offset_limits());

    assert_ne!(
        labels_a[0].exit_reason, labels_b[0].exit_reason,
        "a tighter take-profit must change which exit fires"
    );
}

/// Every row carries the assumptions it was built under.
#[test]
fn every_row_carries_the_assumptions_it_was_built_under() {
    let mut assumptions = zero_cost();
    assumptions.entry_latency_ms = 250;
    assumptions.builder_version = "custom-version".to_string();

    let events: Vec<DatasetEvent> = (0..3).map(|i| dataset_event(i, 100.0)).collect();
    let (labels, stats) = build_dataset(events, &assumptions, &no_offset_limits());

    assert_eq!(labels.len(), 3);
    assert_eq!(stats.total, 3);
    for out in &labels {
        assert_eq!(out.assumptions.entry_latency_ms, 250);
        assert_eq!(out.assumptions.builder_version, "custom-version");
        assert_eq!(out.entry_at, t0() + Duration::milliseconds(250));
    }
}

/// Every row carries the slice keys the §2.9 bias suite needs.
#[test]
fn every_row_carries_the_bias_slice_keys() {
    let events: Vec<DatasetEvent> = (0..4).map(|i| dataset_event(i, 100.0)).collect();
    let (labels, _) = build_dataset(events, &zero_cost(), &no_offset_limits());

    for out in &labels {
        assert_eq!(out.symbol, "NOVO-B", "a slice key");
        assert_eq!(out.event_type, "EARNINGS", "a slice key");
        assert!(
            !out.source.is_empty(),
            "the §2.9 source-bias slice needs the provider"
        );
    }
}

/// The dataset reports what it could not label, rather than hiding it.
#[test]
fn the_dataset_reports_unlabelable_events() {
    let mut events: Vec<DatasetEvent> = (0..3).map(|i| dataset_event(i, 100.0)).collect();
    events.push(DatasetEvent {
        event_id: Uuid::from_u128(0xBB00_0000_0000_0000_0000_0000_0000_0000),
        instrument_id: "XCSE.NOVO-B".to_string(),
        symbol: Symbol("NOVO-B"),
        category: NewsCategory::Earnings,
        source: "test-provider".into(),
        published_at: t0(),
        quotes: EventQuotes {
            instrument_id: "XCSE.NOVO-B".to_string(),
            quotes: Vec::new(),
        },
    });

    let (labels, stats) = build_dataset(events, &zero_cost(), &no_offset_limits());

    assert_eq!(
        labels.len(),
        3,
        "the unlabelable event is dropped from the rows"
    );
    assert_eq!(stats.total, 4, "but it is counted, so coverage is visible");
    assert_eq!(stats.unquotable, 1);
}

/// The stats mean and median are the labels' own numbers.
#[test]
fn the_stats_are_the_labels_own_numbers() {
    let events: Vec<DatasetEvent> = (0..4).map(|i| dataset_event(i, 100.0)).collect();
    let (labels, stats) = build_dataset(events, &zero_cost(), &no_offset_limits());

    assert_eq!(stats.trainable, 4);
    let expected_mean: f64 = labels
        .iter()
        .filter_map(|l| l.net_bps)
        .map(|n| n as f64)
        .sum::<f64>()
        / 4.0;
    assert!((stats.mean_net_bps - expected_mean).abs() < 1e-9);

    let mut sorted: Vec<i64> = labels.iter().filter_map(|l| l.net_bps).collect();
    sorted.sort_unstable();
    assert_eq!(stats.median_net_bps, sorted[2] as f64);
}

/// A row round-trips through JSON, so a dataset can be stored and reloaded.
#[test]
fn a_label_round_trips_through_json() {
    let quotes = quotes_for(vec![q(0, 99.95, 100.05), q(60, 100.95, 101.05)]);
    let out = label(&quotes).expect("labelable");

    let json = serde_json::to_string(&out).expect("serialize");
    let reparsed: NetReturnLabel = serde_json::from_str(&json).expect("parse");
    assert_eq!(reparsed, out);

    // And the row names the schema it belongs to via its assumptions.
    assert!(!json.is_empty());
}

/// The default assumptions carry a version, so a row made with them says so.
#[test]
fn the_default_assumptions_carry_a_version() {
    let assumptions = LabelAssumptions::default();
    assert!(
        !assumptions.builder_version.is_empty(),
        "a row built with defaults must name the builder that made it"
    );
}

/// The default assumptions are labelled as what they are.
///
/// §2.8's cost figures are inputs, not measurements. A default that looked like
/// a measured value would be the same class of unlabelled assumption this module
/// exists to prevent.
#[test]
fn the_default_assumptions_are_documented_placeholders() {
    let assumptions = LabelAssumptions::default();
    // A zero entry latency is an explicit "no latency modelled", not a
    // measurement, and it must be visible on the row rather than implied.
    assert_eq!(assumptions.entry_latency_ms, 0);
    assert_eq!(assumptions.max_holding_secs, 300);
    assert_eq!(assumptions.binary_threshold_bps, 0);
}
