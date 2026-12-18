//! Strategy config reaches the evaluator (SS-52).
//!
//! The defect: `Evaluator::new()` hardcoded `EvaluatorThresholds::default()` and
//! `EventFilter::default()`, and the only two callers of `with_thresholds` both
//! passed `default()`. `config/strategy.toml` therefore had **no effect at all**
//! on qualification, and a calibration sweep meant a rebuild.
//!
//! What is proven here:
//!
//! 1. **Two configs produce different decisions on the same event** (AC1). This
//!    is the whole of AC1 and it is proved on a real event through a real
//!    evaluator, not by inspecting the struct.
//! 2. The two bump settings are **separately named and independently
//!    configurable** (AC2), so changing one does not move the other.
//! 3. The shipped config's thresholds are the ones the gates actually use.

use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::model::Quote;
use rust_news_trading_poc::strategy::{Evaluator, EvaluatorThresholds};
use uuid::Uuid;

/// A strongly-positive earnings event, which qualifies under the shipped config.
fn qualifying(symbol: &str) -> rust_news_trading_poc::model::NewsEvent {
    rust_news_trading_poc::model::NewsEvent {
        id: Uuid::new_v4(),
        symbol: symbol.parse().expect("registered symbol"),
        published_at: chrono::Utc::now(),
        source: "test".into(),
        headline: "company beats earnings expectations".into(),
        body_summary: String::new(),
        sentiment: rust_news_trading_poc::model::Sentiment::Positive,
        sentiment_score: 0.9,
        category: rust_news_trading_poc::model::NewsCategory::Earnings,
        confidence: 0.95,
        synthetic: false,
    }
}

/// Tight quote around `price`, with `previous_close` equal to that price — a
/// flat book, so `ask_move_pct` is 0 and the chase gate cannot fire.
fn quote(symbol: &str, price: f64) -> Quote {
    Quote {
        symbol: symbol.parse().expect("registered symbol"),
        bid_price: price - 0.05,
        ask_price: price + 0.05,
        bid_size: 1_000,
        ask_size: 1_000,
        previous_close: Some(price),
        timestamp: chrono::Utc::now(),
    }
}

/// A quote whose ask is `move_pct` above its previous close.
///
/// Separate from [`quote`] because the default helper deliberately books a flat
/// market: setting `previous_close` to the quote's own level makes `ask_move_pct`
/// 0, which is right for the qualification tests and useless for the chase gate.
fn moved_quote(symbol: &str, price: f64, move_pct: f64) -> Quote {
    let previous_close = price / (1.0 + move_pct / 100.0);
    Quote {
        symbol: symbol.parse().expect("registered symbol"),
        bid_price: price - 0.05,
        ask_price: price + 0.05,
        bid_size: 1_000,
        ask_size: 1_000,
        previous_close: Some(previous_close),
        timestamp: chrono::Utc::now(),
    }
}

/// Load the shipped config, with `[strategy]` overridden by `edit`.
fn config_with(edit: impl FnOnce(&mut AppConfig)) -> AppConfig {
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");
    edit(&mut config);
    config
}

/// AC1: two configs produce different decisions on the same event.
///
/// The shipped config accepts this event; a config whose sentiment floor is
/// above the event's score must refuse it. Nothing else about the event changes,
/// so the only thing that can account for the difference is the config being
/// read.
#[test]
fn two_configs_produce_different_decisions_on_the_same_event() {
    let event = qualifying("NOVO-B");
    let tight = quote("NOVO-B", 90.0);

    let shipped = Evaluator::from_config(&config_with(|_| {}));
    let strict = Evaluator::from_config(&config_with(|config| {
        // The event's score is 0.9, so anything above it refuses.
        config.strategy.min_abs_sentiment = 0.95;
    }));

    let accepted = shipped.evaluate(&event, Some(&tight), None);
    let refused = strict.evaluate(&event, Some(&tight), None);

    assert!(
        accepted.is_buy(),
        "the shipped config accepts: {accepted:?}"
    );
    assert!(
        !refused.is_buy(),
        "a config with a higher floor must refuse: {refused:?}"
    );
    assert_ne!(
        accepted.reason(),
        refused.reason(),
        "the two decisions must carry different reasons"
    );
}

/// AC1 on the confidence gate, to prove the wiring is not sentiment-specific.
#[test]
fn config_reaches_the_confidence_gate() {
    let mut event = qualifying("NOVO-B");
    // 0.8 is above the shipped 0.7 floor but below a raised one.
    event.confidence = 0.8;
    let tight = quote("NOVO-B", 90.0);

    let shipped = Evaluator::from_config(&config_with(|_| {}));
    let strict = Evaluator::from_config(&config_with(|config| {
        config.strategy.min_confidence = 0.9;
    }));

    assert!(shipped.evaluate(&event, Some(&tight), None).is_buy());
    assert!(
        !strict.evaluate(&event, Some(&tight), None).is_buy(),
        "the confidence floor must be read from config"
    );
}

/// AC1 on the category allowlist, to prove the filter is wired too.
#[test]
fn config_reaches_the_category_allowlist() {
    let event = qualifying("NOVO-B");
    let tight = quote("NOVO-B", 90.0);

    // Shipping without "earnings" allowed: the event's own category is refused.
    let no_earnings = Evaluator::from_config(&config_with(|config| {
        config.strategy.allowed_categories = vec!["guidance".into()];
    }));

    assert!(
        !no_earnings.evaluate(&event, Some(&tight), None).is_buy(),
        "a category allowlist that omits the event's category must refuse it"
    );
}

/// AC2: the two bump settings are separately named and independently settable.
///
/// They are two unrelated numbers that used to share the name
/// `max_price_bump_pct`. One is how far **above the ask** a buy limit may sit
/// (`[risk]`); the other is how far a symbol may already have moved before the
/// evaluator refuses to chase it (`[strategy]`). Changing either one must leave
/// the other alone — the conflation is what made this an AC.
#[test]
fn the_two_bump_settings_are_independent() {
    let config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    // They are distinct fields on distinct sections.
    let limits = rust_news_trading_poc::risk::RiskLimits::from_config(&config.risk);
    assert_eq!(limits.max_limit_slippage_pct, 0.5);
    assert_eq!(config.strategy.max_price_bump_pct, 3.0);
    // And the naming says which is which.
    assert_ne!(
        limits.max_limit_slippage_pct, config.strategy.max_price_bump_pct,
        "the two settings must not share a value by accident"
    );

    // Moving the pricing tolerance does not move the chase gate.
    let mut moved = config.clone();
    moved.risk.max_limit_slippage_pct = 2.0;
    assert_eq!(moved.strategy.max_price_bump_pct, 3.0);

    // And the reverse.
    let mut moved = config.clone();
    moved.strategy.max_price_bump_pct = 9.0;
    assert_eq!(moved.risk.max_limit_slippage_pct, 0.5);

    // The evaluator reads the chase gate, and only that one.
    let chase = Evaluator::from_config(&moved);
    assert_eq!(chase.thresholds().max_price_bump_pct, 9.0);
    // The limits struct keeps its own value for the limit-price calculation.
    assert_eq!(
        rust_news_trading_poc::risk::RiskLimits::from_config(&moved.risk).max_limit_slippage_pct,
        0.5
    );
}

/// The chase gate actually fires from config.
///
/// A quote already 5% above its previous close trips the shipped 3% gate. Raising
/// the gate past 5% must let the same quote through — proving the number is the
/// one on the hot path and not just stored.
#[test]
fn the_chase_gate_fires_from_the_configured_value() {
    let event = qualifying("NOVO-B");
    // Ask 5.6% above the previous close: past the shipped 3% gate.
    let moved = moved_quote("NOVO-B", 95.0, 5.6);
    // The helper rounds, so the actual move is a little off the target; what
    // matters is that it sits between the two gates under test.
    let move_pct = moved.ask_move_pct().expect("a previous close is set");
    assert!(
        (3.0..10.0).contains(&move_pct),
        "the move must be past the 3% gate and inside the 10% one, got {move_pct}"
    );

    let shipped = Evaluator::from_config(&config_with(|_| {}));
    let relaxed = Evaluator::from_config(&config_with(|config| {
        config.strategy.max_price_bump_pct = 10.0;
    }));

    assert!(
        !shipped.evaluate(&event, Some(&moved), None).is_buy(),
        "a 5.6% move must trip the 3% chase gate"
    );
    assert!(
        relaxed.evaluate(&event, Some(&moved), None).is_buy(),
        "a 10% tolerance must let the same quote through"
    );
}

/// The requested size is read from config, and stays a request.
///
/// `max_shares` on a decision is what the evaluator *asks for*; the `[risk]`
/// cap is what clamps it. Both are configurable, and the risk cap still wins —
/// which is why they must not be read as one setting.
#[test]
fn the_requested_size_is_configurable_and_still_capped_by_risk() {
    let event = qualifying("NOVO-B");
    let tight = quote("NOVO-B", 90.0);

    let evaluator = Evaluator::from_config(&config_with(|config| {
        config.strategy.max_shares = 25;
    }));
    let decision = evaluator.evaluate(&event, Some(&tight), None);
    let rust_news_trading_poc::model::RuleDecision::Buy { max_shares, .. } = decision else {
        panic!("the event qualifies: {decision:?}");
    };
    assert_eq!(max_shares, 25, "the evaluator asks for the configured size");

    // The risk cap is unchanged and still clamps it.
    let limits = rust_news_trading_poc::risk::RiskLimits::from_config(&config_with(|_| {}).risk);
    assert_eq!(limits.clamp_shares(max_shares), 25, "25 is inside the cap");
    assert_eq!(limits.clamp_shares(500), 100, "the cap still clamps");
}

/// The shipped config's values are the ones the evaluator actually uses.
///
/// This is the guard against the original defect returning: if `new()` ever wins
/// again, these values stop matching and the sweep is silently dead.
/// The shipped config's values are the ones the evaluator actually uses.
///
/// The guard against the original defect returning is not that the values differ
/// from the defaults — the shipped `[strategy]` legitimately reproduces them,
/// which is why it looked wired up in the first place. It is that **editing
/// config changes what the gates use**. If `Evaluator::new()` ever wins again,
/// this stops holding.
#[test]
fn the_shipped_config_is_what_the_evaluator_uses() {
    let config = config_with(|_| {});
    let evaluator = Evaluator::from_config(&config);

    assert_eq!(
        evaluator.thresholds(),
        EvaluatorThresholds {
            min_abs_sentiment: config.strategy.min_abs_sentiment,
            max_price_bump_pct: config.strategy.max_price_bump_pct,
            max_shares: config.strategy.max_shares,
        },
        "the evaluator's thresholds must come from config, not from defaults"
    );

    // Editing the config must move the thresholds, which a hardcoded default
    // cannot do. This is the anti-vacuity half: matching values prove nothing.
    let mut edited = config.clone();
    edited.strategy.min_abs_sentiment = 0.11;
    edited.strategy.max_price_bump_pct = 7.0;
    edited.strategy.max_shares = 42;
    assert_eq!(
        Evaluator::from_config(&edited).thresholds(),
        EvaluatorThresholds {
            min_abs_sentiment: 0.11,
            max_price_bump_pct: 7.0,
            max_shares: 42,
        },
        "a configured edit must reach the evaluator"
    );
}

/// A bad `[strategy]` section fails startup rather than silently disabling every
/// event. An empty allowlist is the dangerous one: nothing could ever qualify,
/// which looks exactly like a feed that never sends anything.
#[test]
fn an_unusable_strategy_section_fails_validation() {
    let mut config = config_with(|_| {});
    config.strategy.allowed_categories = Vec::new();
    assert!(
        config.validate().is_err(),
        "an empty category allowlist must not pass validation"
    );

    let mut config = config_with(|_| {});
    config.strategy.min_confidence = 1.5;
    assert!(config.validate().is_err(), "confidence must be 0..=1");

    let mut config = config_with(|_| {});
    config.strategy.max_price_bump_pct = 0.0;
    assert!(
        config.validate().is_err(),
        "a zero chase gate would refuse every move"
    );
}

/// The keyword gate is ON by default and reads the shipped list (SS-58).
///
/// Spec §7 requires headline tokens to be present for an event to qualify.
/// Before SS-58 the gate was off: `EventFilter::default()` carried an empty
/// keyword list, and an empty list means "any headline qualifies". That is what
/// this test now pins the opposite of.
///
/// The keywords come from the top-level `news_keywords` when
/// `[strategy].keywords` is empty, which is the historical home of the list and
/// where the shipped tokens live. SS-52 left that list mis-nested in the TOML
/// so it never even deserialized - dead config twice over - and SS-58 both
/// moved it and wired it.
#[test]
fn the_shipped_keyword_gate_is_on_by_default() {
    let event = qualifying("NOVO-B");
    let tight = quote("NOVO-B", 90.0);
    let shipped = Evaluator::from_config(&config_with(|_| {}));

    // The headline carries "earnings", so it must still qualify.
    assert!(
        event.headline.to_lowercase().contains("earnings"),
        "this test needs a headline with a token: {}",
        event.headline
    );
    assert!(
        shipped.evaluate(&event, Some(&tight), None).is_buy(),
        "a headline containing a shipped token must qualify"
    );

    // A headline with no token must now be refused. This is the change.
    let mut unrelated = event.clone();
    unrelated.headline = "a completely unrelated announcement".into();
    let decision = shipped.evaluate(&unrelated, Some(&tight), None);
    assert!(
        !decision.is_buy(),
        "with the gate on, a headline with no token must be refused: {decision:?}"
    );
    assert!(
        decision.reason().starts_with("KEYWORD_MISSING"),
        "the refusal must be the keyword gate, got: {}",
        decision.reason()
    );
}

/// `[strategy].keywords` wins over the top-level list when set, so a sweep can
/// override the shipped tokens without editing them.
#[test]
fn a_configured_keyword_list_overrides_the_shipped_one() {
    let event = qualifying("NOVO-B");
    let tight = quote("NOVO-B", 90.0);
    let overridden = Evaluator::from_config(&config_with(|config| {
        config.strategy.keywords = vec!["refining".into()];
    }));

    // The event headline says "expectations", not "refining", so it is refused
    // even though it carries the shipped "earnings" token.
    assert!(
        !overridden.evaluate(&event, Some(&tight), None).is_buy(),
        "the configured list must replace the shipped one"
    );
}

/// An unparseable category name is dropped, not fatal.
///
/// Refusing to start over one typo would let an unreadable row disable the whole
/// strategy; dropping it fails closed per class instead.
#[test]
fn an_unknown_category_name_is_dropped_not_fatal() {
    let config = config_with(|config| {
        config.strategy.allowed_categories = vec!["earnings".into(), "not-a-real-category".into()];
    });
    let allowed = config.strategy.allowed_categories();
    assert_eq!(
        allowed.len(),
        1,
        "the parseable category survives: {allowed:?}"
    );
}
