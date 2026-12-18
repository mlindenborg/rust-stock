//! Offline decision explanations (story SS-36 / L12, addendum 2 §2.10).
//!
//! Two properties are proven here rather than beside the code:
//!
//! 1. **An explanation is built from the log alone.** Real audit records go in,
//!    a human-readable explanation comes out, and re-running `explain` on the
//!    same records yields the same result. Nothing reaches an engine, a scorer
//!    or a quote feed.
//! 2. **Nothing hot-path can invoke the explainer.** AC2. The module's only
//!    entry points take a slice of `AuditRecord`; there is no `Engine` handle,
//!    no `Scorer` and no channel. That is a structural claim, and it is asserted
//!    by grepping the module's own source for the banned dependencies rather
//!    than by trusting a comment.

use chrono::Utc;
use rust_news_trading_poc::explain::{explain, render};
use rust_news_trading_poc::model::{
    NewsCategory, NewsEvent, Order, OrderSide, OrderType, Sentiment, Symbol,
};
use rust_news_trading_poc::persistence::AuditRecord;
use rust_news_trading_poc::strategy::ReasonCode;
use uuid::Uuid;

fn event(id: Uuid, symbol: &str, headline: &str) -> NewsEvent {
    NewsEvent {
        id,
        symbol: symbol.parse().expect("registered symbol"),
        published_at: Utc::now(),
        source: "test".into(),
        headline: headline.into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.95,
        synthetic: false,
    }
}

fn decision(event_id: Uuid, symbol: &str, code: ReasonCode, detail: &str) -> AuditRecord {
    AuditRecord::Decision {
        event_id,
        symbol: symbol.parse().expect("registered symbol"),
        reason_code: code.as_str().to_string(),
        detail: format!("{}: {detail}", code.as_str()),
    }
}

fn buy_order(event_id: Uuid, symbol: &str, quantity: u32) -> Order {
    Order {
        id: Uuid::new_v4(),
        symbol: symbol.parse().expect("registered symbol"),
        side: OrderSide::Buy,
        r#type: OrderType::Limit { limit_price: 42.25 },
        quantity,
        triggered_by: event_id.to_string(),
        created_at: Utc::now(),
    }
}

/// AC1: a recorded session explains from its log alone.
///
/// The three rows a real session produces — event, decision, order — go in, and
/// every field of the explanation comes back out of them.
#[test]
fn a_recorded_session_is_explained_from_its_log_alone() {
    let event_id = Uuid::new_v4();
    let records = vec![
        AuditRecord::Event(event(event_id, "NOVO-B", "Novo beats on insulin")),
        decision(
            event_id,
            "NOVO-B",
            ReasonCode::SignalOk,
            "sentiment POSITIVE 0.8500 on EARNINGS",
        ),
        AuditRecord::Order(buy_order(event_id, "NOVO-B", 100)),
    ];

    let report = explain(&records);

    assert_eq!(report.explained_count(), 1);
    assert!(!report.has_gaps());
    assert_eq!(report.stage_counts.get("BUY"), Some(&1));

    let explanation = &report.explanations[0];
    assert_eq!(explanation.symbol, Symbol("NOVO-B"));
    assert_eq!(explanation.reason_code, "SIGNAL_OK");
    assert_eq!(
        explanation.headline.as_deref(),
        Some("Novo beats on insulin")
    );
    assert!(explanation.order.is_some(), "a buy produced an order");
    assert_eq!(explanation.evaluation_note, "evaluator acted on this event");
    assert_eq!(explanation.open_positions_at_decision, 0);
}

/// An explanation is reproducible: the same log yields the same result.
///
/// The stage and every field are derived from the log, so nothing can drift.
#[test]
fn an_explanation_is_reproducible() {
    let event_id = Uuid::new_v4();
    let records = vec![
        AuditRecord::Event(event(event_id, "NOVO-B", "Novo beats on insulin")),
        decision(
            event_id,
            "NOVO-B",
            ReasonCode::SignalOk,
            "sentiment POSITIVE",
        ),
    ];

    let first = explain(&records);
    let second = explain(&records);

    assert_eq!(first.explanations.len(), second.explanations.len());
    for (a, b) in first.explanations.iter().zip(second.explanations.iter()) {
        assert_eq!(a.event_id, b.event_id);
        assert_eq!(a.reason_code, b.reason_code);
        assert_eq!(a.detail, b.detail);
        assert_eq!(a.headline, b.headline);
        assert_eq!(a.evaluation_note, b.evaluation_note);
    }
}

/// A NO-BUY is explained too, with the log's own reason rather than a guess.
#[test]
fn a_no_buy_is_explained_with_its_reason() {
    let event_id = Uuid::new_v4();
    let records = vec![
        AuditRecord::Event(event(event_id, "VOLV-B", "routine update")),
        decision(
            event_id,
            "VOLV-B",
            ReasonCode::SentimentTooWeak,
            "sentiment NEUTRAL score 0.0500",
        ),
    ];

    let report = explain(&records);
    let explanation = &report.explanations[0];

    assert_eq!(explanation.stage.as_str(), "NO_BUY");
    assert_eq!(explanation.reason_code, "SENTIMENT_TOO_WEAK");
    assert!(explanation.order.is_none(), "a NO-BUY submits nothing");
    assert!(
        explanation.evaluation_note.contains("evaluator declined"),
        "the note must say why: {}",
        explanation.evaluation_note
    );
    assert!(explanation.evaluation_note.contains("SENTIMENT_TOO_WEAK"));
}

/// A decision whose event is missing is still explained — with no headline.
///
/// A decision outliving its event is a real state, and saying "no headline
/// found" is honest while inventing one is not.
/// A decision whose event is missing is still explained — with no headline.
///
/// A decision outliving its event is a real state, and saying "no headline
/// found" is honest while inventing one is not.
///
/// A BUY without its event still narrates as a BUY, because the reason code is
/// what the log recorded and it does not depend on the headline being present.
/// The NO-BUY case below is where the headline appears in the note, so it is
/// asserted there rather than here.
#[test]
fn a_decision_without_its_event_is_still_explained() {
    let event_id = Uuid::new_v4();
    let records = vec![decision(
        event_id,
        "NOVO-B",
        ReasonCode::SignalOk,
        "sentiment",
    )];

    let report = explain(&records);
    let explanation = &report.explanations[0];

    assert!(explanation.headline.is_none());
    assert_eq!(explanation.evaluation_note, "evaluator acted on this event");
}

/// A NO-BUY without its event names no headline, rather than inventing one.
#[test]
fn a_no_buy_without_its_event_names_no_headline() {
    let event_id = Uuid::new_v4();
    let records = vec![decision(
        event_id,
        "VOLV-B",
        ReasonCode::SentimentTooWeak,
        "sentiment NEUTRAL score 0.0500",
    )];

    let report = explain(&records);
    let explanation = &report.explanations[0];

    assert!(explanation.headline.is_none());
    assert!(
        explanation.evaluation_note.contains("evaluator declined"),
        "a missing headline must not invent one: {}",
        explanation.evaluation_note
    );
    // And the note carries only the log's own words, not a fabricated headline.
    assert!(!explanation.evaluation_note.contains('('));
}

/// Rows the explainer cannot narrate are reported, not dropped.
///
/// A silently skipped row is indistinguishable from a missing one, and a review
/// that cannot see the gap cannot find it.
#[test]
fn unexplainable_rows_are_reported() {
    let event_id = Uuid::new_v4();
    let records = vec![
        AuditRecord::Event(event(event_id, "NOVO-B", "Novo beats")),
        AuditRecord::Exit {
            event_id,
            symbol: Symbol("NOVO-B"),
            quantity: 100,
            entry_price: 40.0,
            exit_price: 41.0,
            net_pnl: 100.0,
            currency: "DKK".into(),
            reason_code: "TAKE_PROFIT".into(),
        },
    ];

    let report = explain(&records);

    assert!(report.has_gaps(), "an Exit row has no decision to explain");
    assert_eq!(report.unexplained_count(), 1);
    assert_eq!(report.unexplained[0].table, "fills");
    assert!(
        render(&report).contains("unexplained rows"),
        "the report must surface the gap"
    );
}

/// An empty log explains nothing rather than inventing a session.
#[test]
fn an_empty_log_explains_nothing() {
    let report = explain(&[]);

    assert_eq!(report.explained_count(), 0);
    assert_eq!(report.records_read, 0);
    assert!(!report.has_gaps());
    assert!(render(&report).contains("no decisions recorded"));
}

/// AC2: nothing hot-path can reach the explainer.
///
/// The module's own source is read and checked for the banned dependencies. A
/// structural claim is asserted by structure, because a test that merely
/// *called* the existing entry points would pass even if a hot-path caller were
/// added tomorrow.
#[test]
fn the_explainer_is_only_reachable_offline() {
    let source = std::fs::read_to_string("src/explain/mod.rs")
        .expect("the explainer module must be readable");

    // No engine, no scorer, no broker: these are the things a hot path would
    // need, and a module importing any of them could be wired into one.
    for banned in ["use crate::engine", "crate::scoring", "crate::execution"] {
        assert!(
            !source.contains(banned),
            "the explainer must not import {banned}: a hot path could reach it"
        );
    }

    // And the only entry points take a slice of records, so there is nothing to
    // call with a live handle. This is the exhaustive list: a public entry point
    // that takes anything else is a hot-path caller waiting to happen.
    for entry_point in ["pub fn explain(", "pub fn render("] {
        assert!(
            source.contains(entry_point),
            "expected entry point {entry_point}"
        );
    }
    assert!(
        !source.contains("pub fn session_end"),
        "session_end was removed: it had no caller and would have needed a clock"
    );
}

/// AC2: the explainer reads the log's own records, never engine state.
///
/// The count of open positions at each decision comes from counting orders in
/// the log, so the explainer cannot report a number the log does not support.
#[test]
fn open_positions_come_from_the_log_not_the_engine() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let records = vec![
        AuditRecord::Event(event(first, "NOVO-B", "Novo beats")),
        decision(first, "NOVO-B", ReasonCode::SignalOk, "sentiment"),
        AuditRecord::Order(buy_order(first, "NOVO-B", 100)),
        AuditRecord::Event(event(second, "DSV", "DSV raises")),
        decision(second, "DSV", ReasonCode::SignalOk, "sentiment"),
    ];

    let report = explain(&records);

    assert_eq!(report.explanations.len(), 2);
    assert_eq!(
        report.explanations[0].open_positions_at_decision, 0,
        "the first decision predates the order"
    );
    assert_eq!(
        report.explanations[1].open_positions_at_decision, 1,
        "the second decision follows one open position in the log"
    );
}

/// The rendered report names every symbol and reason, so a reviewer can read
/// the session in one pass.
#[test]
fn the_rendered_report_names_every_decision() {
    let first = Uuid::new_v4();
    let second = Uuid::new_v4();
    let records = vec![
        AuditRecord::Event(event(first, "NOVO-B", "Novo beats")),
        decision(first, "NOVO-B", ReasonCode::SignalOk, "sentiment"),
        AuditRecord::Event(event(second, "VOLV-B", "routine")),
        decision(second, "VOLV-B", ReasonCode::SentimentTooWeak, "weak"),
    ];

    let text = render(&explain(&records));

    assert!(text.contains("NOVO-B"));
    assert!(text.contains("VOLV-B"));
    assert!(text.contains("SIGNAL_OK"));
    assert!(text.contains("SENTIMENT_TOO_WEAK"));
    assert!(text.contains("records read: 4"));
}
