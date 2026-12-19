//! The sandbox injector: fake tickers and headlines with controls, confined to
//! the simulator (story SS-40 / W4).
//!
//! ## Why this exists
//!
//! The owner's original ask — a virtual exchange with fake tickers you can poke
//! at — had no interface. W4 is what makes the POC demonstrable to a human in
//! minutes, and it is how a scorer is exercised without waiting for real news.
//!
//! ## The four rules this module is built around
//!
//! 1. **Sandbox goes through the same path as live.** An injected event becomes
//!    a real [`NewsEvent`] and is evaluated by the same strategy and scored by
//!    the same backend as a real one. There is no separate sandbox decision
//!    path, because a separate path would prove nothing.
//! 2. **Refused when live is armed, or when the broker is not the simulator.**
//!    Both are 403s decided *before* anything is submitted, so confinement is a
//!    decision rather than a hope.
//! 3. **Every synthetic row is tagged, and every surface that consumes evidence
//!    excludes it.** The tag lives on [`NewsEvent::synthetic`] and defaults to
//!    `false`, which is what makes it safe: an untagged event is real.
//! 4. **It is the only write action in the whole system.** SS-43's
//!    route-enumeration test enforces that, and it fails if a second writer is
//!    ever added.
//!
//! ## What is deliberately not here
//!
//! **No live-engine wiring.** There is no public method that feeds a single
//! event into a *running* `Engine` — `process_news_event` is private and
//! `Engine::run` takes whole feeds. So the "produces a decision and a simulated
//! fill" acceptance criterion is driven through `Engine::run` with an in-memory
//! feed carrying the synthetic event, which *is* the same path a real event
//! takes. Making the route inject into a running engine is a follow-up that
//! needs an injection channel on `Engine`, and it is named rather than implied.
//!
//! Also not here: persistence of synthetic instruments across restarts, editing
//! real briefings, and any control that is not in the ticket's list.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::{NewsCategory, NewsEvent, Sentiment, Symbol};

/// The prefix every synthetic instrument's ticker must carry.
///
/// It is a *requirement*, enforced on parse: a synthetic instrument without it
/// could be mistaken for a real one, and the whole point of the prefix is that a
/// human reading a ticker knows what they are looking at.
pub const SYNTHETIC_PREFIX: &str = "SYN-";

/// The maximum ATR percent a synthetic instrument may declare.
///
/// A sanity bound, not a policy: a synthetic instrument is a test fixture, and a
/// 500% daily range is a typo rather than a stress case.
pub const MAX_ATR_PCT: f64 = 25.0;

/// The maximum average spread a synthetic instrument may declare, in bps.
pub const MAX_SPREAD_BPS: f64 = 500.0;

/// The maximum news delay a control may request, in milliseconds.
///
/// It bounds how long a request can ask the harness to wait, not how long the
/// harness *is* allowed to wait: a delay beyond the event's own freshness window
/// would make the decision deterministic-reject, which is a different test.
pub const MAX_NEWS_DELAY_MS: u64 = 60_000;

/// A synthetic instrument, defined inline in the request.
///
/// Not persisted, because a synthetic instrument is a fixture for one test and a
/// registry of them would outlive its usefulness. `num` is the ticker's
/// identifying part, so a request builds `SYN-` plus whatever the caller says.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyntheticInstrument {
    /// The identifying part of the ticker, without the prefix.
    pub ticker: String,
    /// The display name.
    pub name: String,
    /// The liquidity tier, free text: `hot`, `mid`, `cold`.
    pub liquidity_tier: String,
    /// Average true range over 20 days, percent.
    pub atr_pct_20d: f64,
    /// Mean quoted spread, basis points.
    pub avg_spread_bps: f64,
}

impl SyntheticInstrument {
    /// Whether this instrument declares every field it needs to be usable.
    ///
    /// A synthetic instrument with no tier is not a thin fixture, it is a
    /// useless one, so the request is refused rather than defaulted.
    pub fn validate(&self) -> Result<(), SandboxError> {
        if self.ticker.trim().is_empty() {
            return Err(SandboxError::EmptyTicker);
        }
        if self.name.trim().is_empty() {
            return Err(SandboxError::EmptyName);
        }
        if self.liquidity_tier.trim().is_empty() {
            return Err(SandboxError::EmptyLiquidityTier);
        }
        if !self.atr_pct_20d.is_finite() || self.atr_pct_20d < 0.0 {
            return Err(SandboxError::AtrOutOfRange {
                value: self.atr_pct_20d,
            });
        }
        if self.atr_pct_20d > MAX_ATR_PCT {
            return Err(SandboxError::AtrOutOfRange {
                value: self.atr_pct_20d,
            });
        }
        if !self.avg_spread_bps.is_finite() || self.avg_spread_bps < 0.0 {
            return Err(SandboxError::SpreadOutOfRange {
                value: self.avg_spread_bps,
            });
        }
        if self.avg_spread_bps > MAX_SPREAD_BPS {
            return Err(SandboxError::SpreadOutOfRange {
                value: self.avg_spread_bps,
            });
        }
        Ok(())
    }

    /// The full synthetic ticker, prefix included.
    #[must_use]
    pub fn full_ticker(&self) -> String {
        format!("{SYNTHETIC_PREFIX}{}", self.ticker.trim())
    }
}

/// Which existing instrument an injection targets.
///
/// One request either defines a synthetic instrument and uses it, or uses an
/// existing one. Both-on-one-request is refused, because "which instrument am
/// I even trading" is not a question a fixture gets to leave ambiguous.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum InstrumentTarget {
    /// Define a synthetic instrument inline and trade it.
    Synthetic(SyntheticInstrument),
    /// Trade an instrument already in the universe.
    Existing {
        /// The venue-qualified ticker, e.g. `XCSE.NOVO-B`.
        id: String,
    },
}

/// The controls an injection may carry.
///
/// Every one applies to the simulator only. A `broker_latency_ms` requested
/// while the broker is a real venue is refused rather than silently ignored,
/// because a control that does nothing is worse than a missing one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SandboxControls {
    /// Mean quoted spread the synthetic quote should use, in bps.
    pub spread_bps: Option<f64>,
    /// How far the price should move from the last one, in percent.
    pub price_move_pct: Option<f64>,
    /// How long the harness should hold the event before scoring it, in ms.
    pub news_delay_ms: Option<u64>,
    /// How long the simulator should take to answer a submit, in ms.
    pub broker_latency_ms: Option<u64>,
}

impl SandboxControls {
    /// Whether any control actually changes the simulator's behaviour.
    ///
    /// A request with no controls is legitimate — an injection is a fixture,
    /// not always a fault injection — so this is reported rather than enforced.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spread_bps.is_none()
            && self.price_move_pct.is_none()
            && self.news_delay_ms.is_none()
            && self.broker_latency_ms.is_none()
    }

    /// Apply every bound the ticket's controls imply.
    pub fn validate(&self) -> Result<(), SandboxError> {
        if let Some(spread_bps) = self.spread_bps
            && (!spread_bps.is_finite() || spread_bps < 0.0 || spread_bps > MAX_SPREAD_BPS)
        {
            return Err(SandboxError::SpreadOutOfRange { value: spread_bps });
        }
        if let Some(move_pct) = self.price_move_pct
            && (!move_pct.is_finite() || move_pct.abs() > 100.0)
        {
            return Err(SandboxError::PriceMoveOutOfRange { value: move_pct });
        }
        if let Some(delay_ms) = self.news_delay_ms
            && delay_ms > MAX_NEWS_DELAY_MS
        {
            return Err(SandboxError::NewsDelayOutOfRange {
                value: delay_ms,
                max: MAX_NEWS_DELAY_MS,
            });
        }
        Ok(())
    }
}

/// One injection request, as it arrives on the wire.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InjectionRequest {
    /// Which instrument this injection trades.
    pub instrument: InstrumentTarget,
    /// The headline. This is what the keyword gate and the scorer read.
    pub headline: String,
    /// Optional lead text, which becomes the event's body summary.
    #[serde(default)]
    pub lead_text: Option<String>,
    /// Direction and strength of the sentiment attached to the event.
    #[serde(default = "default_sentiment")]
    pub sentiment: Sentiment,
    #[serde(default = "default_score")]
    pub sentiment_score: f64,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    #[serde(default = "default_category")]
    pub category: NewsCategory,
    /// The controls, when the request carries any.
    #[serde(default)]
    pub controls: SandboxControls,
    /// An optional synthetic quote, so a request can pin the book.
    #[serde(default)]
    pub quote: Option<SyntheticQuote>,
}

fn default_sentiment() -> Sentiment {
    Sentiment::Positive
}
fn default_score() -> f64 {
    0.9
}
fn default_confidence() -> f64 {
    0.9
}
fn default_category() -> NewsCategory {
    NewsCategory::Earnings
}

/// A quote the request pins for the injected event.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyntheticQuote {
    pub bid_price: f64,
    pub ask_price: f64,
    /// How old the quote is, in milliseconds.
    pub age_ms: u64,
}

impl InjectionRequest {
    /// Validate the request without building anything.
    ///
    /// Called before the authorization checks so a malformed request is a 400
    /// and an unauthorized one is a 403. They are different failures and a
    /// caller should be able to tell them apart.
    pub fn validate(&self) -> Result<(), SandboxError> {
        if self.headline.trim().is_empty() {
            return Err(SandboxError::EmptyHeadline);
        }
        if let Some(lead) = &self.lead_text
            && lead.trim().is_empty()
        {
            return Err(SandboxError::EmptyLeadText);
        }
        if !self.sentiment_score.is_finite() || !(-1.0..=1.0).contains(&self.sentiment_score) {
            return Err(SandboxError::ScoreOutOfRange {
                value: self.sentiment_score,
            });
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(SandboxError::ConfidenceOutOfRange {
                value: self.confidence,
            });
        }
        if let Some(quote) = &self.quote {
            if !quote.bid_price.is_finite() || quote.bid_price <= 0.0 {
                return Err(SandboxError::QuoteOutOfRange {
                    field: "bid_price",
                    value: quote.bid_price,
                });
            }
            if !quote.ask_price.is_finite() || quote.ask_price <= 0.0 {
                return Err(SandboxError::QuoteOutOfRange {
                    field: "ask_price",
                    value: quote.ask_price,
                });
            }
            if quote.ask_price < quote.bid_price {
                return Err(SandboxError::QuoteCrossed {
                    bid: quote.bid_price,
                    ask: quote.ask_price,
                });
            }
        }
        match &self.instrument {
            InstrumentTarget::Synthetic(instrument) => {
                if !instrument.full_ticker().starts_with(SYNTHETIC_PREFIX) {
                    // Unreachable by construction, but asserted so a future
                    // change to `full_ticker` cannot silently drop the prefix.
                    return Err(SandboxError::MissingPrefix);
                }
                instrument.validate()?;
            }
            InstrumentTarget::Existing { id } => {
                if id.trim().is_empty() {
                    return Err(SandboxError::EmptyTicker);
                }
            }
        }
        self.controls.validate()?;
        Ok(())
    }

    /// The ticker this injection trades, as the strategy will see it.
    #[must_use]
    pub fn ticker(&self) -> String {
        match &self.instrument {
            InstrumentTarget::Synthetic(instrument) => instrument.full_ticker(),
            InstrumentTarget::Existing { id } => id.trim().to_string(),
        }
    }

    /// Build the event this request stands for.
    ///
    /// The result is a real [`NewsEvent`], tagged synthetic, with the sandbox
    /// named as its source. It is not a sandbox-specific type: the strategy and
    /// the scorer see exactly what a real event looks like, which is the point.
    ///
    /// # Errors
    ///
    /// Returns [`SandboxError`] when the request is invalid. See
    /// [`InjectionRequest::validate`].
    pub fn build_news_event(&self, id: uuid::Uuid) -> Result<NewsEvent, SandboxError> {
        self.validate()?;
        Ok(NewsEvent {
            id,
            symbol: self.symbol()?,
            published_at: chrono::Utc::now(),
            source: "sandbox-injector".into(),
            headline: self.headline.clone(),
            body_summary: self.lead_text.clone().unwrap_or_default(),
            sentiment: self.sentiment,
            sentiment_score: self.sentiment_score,
            category: self.category,
            confidence: self.confidence,
            synthetic: true,
        })
    }

    /// The symbol the event carries.
    ///
    /// A synthetic instrument's ticker is not in the universe registry, so it
    /// cannot be resolved through [`Symbol::from_registered`] — and a fake
    /// ticker that resolved *through the registry* would be a fake ticker that
    /// trades.
    ///
    /// So a synthetic ticker is leaked to obtain the `&'static str` that
    /// [`Symbol`] requires. That is the same trade `model::intern::SymbolTable`
    /// already makes for the real universe, and it is bounded: one small
    /// allocation per distinct synthetic ticker, for the lifetime of the
    /// process, from a test harness that is not a long-running service. It is
    /// documented here rather than hidden because a leak that looks like an
    /// accident is worse than one that is a choice.
    fn symbol(&self) -> Result<Symbol, SandboxError> {
        let ticker = self.ticker();
        match Symbol::from_registered(&ticker) {
            Some(symbol) => Ok(symbol),
            None => {
                // An existing instrument the registry does not know is a real
                // error. A synthetic one is expected to be unknown.
                if ticker.starts_with(SYNTHETIC_PREFIX) {
                    let leaked: &'static str = Box::leak(ticker.into_boxed_str());
                    Ok(Symbol(leaked))
                } else {
                    Err(SandboxError::UnknownTicker { ticker })
                }
            }
        }
    }
}

impl fmt::Display for InjectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} on {}", self.headline.trim(), self.ticker())
    }
}

/// What may go wrong building or authorising an injection.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum SandboxError {
    #[error("a headline is required")]
    EmptyHeadline,

    #[error("lead text was supplied but is only whitespace")]
    EmptyLeadText,

    #[error("a synthetic instrument needs a ticker")]
    EmptyTicker,

    #[error("a synthetic instrument needs a name")]
    EmptyName,

    #[error("a synthetic instrument needs a liquidity tier")]
    EmptyLiquidityTier,

    #[error("a synthetic ticker must start with {SYNTHETIC_PREFIX}")]
    MissingPrefix,

    #[error("unknown ticker: {ticker}")]
    UnknownTicker { ticker: String },

    #[error("sentiment score {value} is outside -1.0 ..= 1.0")]
    ScoreOutOfRange { value: f64 },

    #[error("confidence {value} is outside 0.0 ..= 1.0")]
    ConfidenceOutOfRange { value: f64 },

    #[error("atr_pct_20d {value} is outside 0.0 ..= {MAX_ATR_PCT}")]
    AtrOutOfRange { value: f64 },

    #[error("avg_spread_bps {value} is outside 0.0 ..= {MAX_SPREAD_BPS}")]
    SpreadOutOfRange { value: f64 },

    #[error("price_move_pct {value} is outside -100.0 ..= 100.0")]
    PriceMoveOutOfRange { value: f64 },

    #[error("news_delay_ms {value} exceeds the {max} ms ceiling")]
    NewsDelayOutOfRange { value: u64, max: u64 },

    #[error("quote {field} {value} is not a positive price")]
    QuoteOutOfRange { field: &'static str, value: f64 },

    #[error("quote is crossed: bid {bid} is above ask {ask}")]
    QuoteCrossed { bid: f64, ask: f64 },
}

/// Why an injection may not proceed.
///
/// Every variant is a refusal, and every refusal is an HTTP status a caller can
/// read and act on. There is no "allowed with a warning" variant: a control
/// that half-applies is how a sandbox escapes its box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InjectionRefusal {
    /// Live mode is armed. The sandbox does not exist when real money can move.
    LiveArmed,
    /// The configured broker is not the simulator, so confinement cannot hold.
    BrokerNotVirtual,
    /// The request carried no token, or the wrong one.
    BadToken,
    /// The `Host` header does not name the bound address.
    BadHost,
    /// The `Origin` header does not name the bound address.
    BadOrigin,
}

impl InjectionRefusal {
    /// The HTTP status this refusal maps to.
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::LiveArmed | Self::BrokerNotVirtual | Self::BadToken => 403,
            Self::BadHost | Self::BadOrigin => 403,
        }
    }

    /// The one-line reason, for the response body.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::LiveArmed => "refusing sandbox injection while live trading is armed",
            Self::BrokerNotVirtual => {
                "refusing sandbox injection: the broker backend is not the virtual exchange"
            }
            Self::BadToken => "refusing sandbox injection: missing or incorrect token",
            Self::BadHost => "refusing sandbox injection: Host does not match the bound address",
            Self::BadOrigin => {
                "refusing sandbox injection: Origin does not match the bound address"
            }
        }
    }
}

impl fmt::Display for InjectionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.reason())
    }
}

/// What the sandbox needs to know about the engine it is protecting.
///
/// The route reads these from the running process and passes them in, rather
/// than reaching into a config it should not own: the decisions live here so
/// they are testable without a server, a broker, or a config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// Whether live trading is armed (spec §10).
    pub live_armed: bool,
    /// Whether the configured broker is the virtual exchange.
    pub broker_is_virtual: bool,
    /// The per-process token a request must carry. Read from `POC_SANDBOX_TOKEN`
    /// at startup; when unset, every injection is refused as `BadToken`.
    pub token: String,
}

impl SandboxPolicy {
    /// Authorise a request against this policy.
    ///
    /// **Confinement first, authentication second.** A request that cannot be
    /// confined is refused even when its token is right, because the token
    /// proves who is asking and the confinement proves it is safe to answer.
    ///
    /// The checks are ordered so the *most important* refusal is the one a
    /// caller sees: a sandbox request against an armed live engine reports
    /// `LiveArmed`, not `BadToken`, even when both are true.
    pub fn authorise(
        &self,
        supplied_token: &str,
        host: &str,
        origin: &str,
        bind: &str,
    ) -> Result<(), InjectionRefusal> {
        if self.live_armed {
            return Err(InjectionRefusal::LiveArmed);
        }
        if !self.broker_is_virtual {
            return Err(InjectionRefusal::BrokerNotVirtual);
        }
        // An empty token means sandbox injection is not configured; refuse all
        // injections rather than matching an empty bearer value.
        if self.token.is_empty() || supplied_token != self.token {
            return Err(InjectionRefusal::BadToken);
        }
        if !host_matches(host, bind) {
            return Err(InjectionRefusal::BadHost);
        }
        if !host_matches(origin, bind) {
            return Err(InjectionRefusal::BadOrigin);
        }
        Ok(())
    }
}

/// Whether a header value names the bound address.
///
/// Accepts a bare `host:port` and the `scheme://host:port` form an `Origin`
/// uses, so an `Origin` that names the same host the request arrived on is
/// accepted rather than rejected for spelling. Anything else — a different
/// host, an empty value, a wildcard — is refused.
fn host_matches(header: &str, bind: &str) -> bool {
    let normalise = |value: &str| -> Option<String> {
        let value = value.trim();
        if value.is_empty() {
            return None;
        }
        // Strip a scheme, if the header carried one.
        let after_scheme = match value.find("://") {
            Some(index) => &value[index + 3..],
            None => value,
        };
        // Strip a port, if there is one, and any trailing slash.
        let host = after_scheme
            .split('/')
            .next()
            .unwrap_or("")
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if host.is_empty() { None } else { Some(host) }
    };

    match (normalise(header), normalise(bind)) {
        (Some(header), Some(bind)) => header == bind,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::ScenarioEvent;
    use uuid::Uuid;

    fn synthetic_request() -> InjectionRequest {
        InjectionRequest {
            instrument: InstrumentTarget::Synthetic(SyntheticInstrument {
                ticker: "test-co".into(),
                name: "Test Co".into(),
                liquidity_tier: "mid".into(),
                atr_pct_20d: 2.5,
                avg_spread_bps: 12.0,
            }),
            headline: "Test Co beats earnings expectations".into(),
            lead_text: Some("a lead".into()),
            sentiment: Sentiment::Positive,
            sentiment_score: 0.9,
            confidence: 0.9,
            category: NewsCategory::Earnings,
            controls: SandboxControls::default(),
            quote: None,
        }
    }

    fn policy() -> SandboxPolicy {
        SandboxPolicy {
            live_armed: false,
            broker_is_virtual: true,
            token: "tok".to_string(),
        }
    }

    /// A synthetic instrument must carry the prefix.
    #[test]
    fn a_synthetic_instrument_carries_the_prefix() {
        let request = synthetic_request();
        assert_eq!(request.ticker(), "SYN-test-co");
        assert!(request.ticker().starts_with(SYNTHETIC_PREFIX));
    }

    /// AC1: the built event is a real event, tagged synthetic.
    #[test]
    fn the_built_event_is_a_real_event_tagged_synthetic() {
        let request = synthetic_request();
        let event = request
            .build_news_event(Uuid::new_v4())
            .expect("a valid request builds");

        assert!(event.synthetic, "the tag is set");
        assert_eq!(event.source, "sandbox-injector");
        assert_eq!(event.headline, "Test Co beats earnings expectations");
        // It is genuinely a NewsEvent: the strategy reads these fields.
        assert!(event.is_high_signal());
    }

    /// An injection may target an existing instrument too.
    #[test]
    fn an_existing_instrument_may_be_targeted() {
        let mut request = synthetic_request();
        request.instrument = InstrumentTarget::Existing {
            id: "XCSE.NOVO-B".into(),
        };
        assert_eq!(request.ticker(), "XCSE.NOVO-B");
    }

    /// An existing instrument must actually exist.
    #[test]
    fn an_unknown_existing_instrument_is_refused() {
        let mut request = synthetic_request();
        request.instrument = InstrumentTarget::Existing {
            id: "XCSE.NO-SUCH".into(),
        };
        let error = request.build_news_event(Uuid::new_v4()).unwrap_err();
        assert!(
            matches!(error, SandboxError::UnknownTicker { .. }),
            "{error:?}"
        );
    }

    /// A synthetic instrument with no tier is refused, not defaulted.
    #[test]
    fn a_synthetic_instrument_without_a_tier_is_refused() {
        let mut request = synthetic_request();
        if let InstrumentTarget::Synthetic(instrument) = &mut request.instrument {
            instrument.liquidity_tier = "  ".into();
        }
        let error = request.build_news_event(Uuid::new_v4()).unwrap_err();
        assert!(
            matches!(error, SandboxError::EmptyLiquidityTier),
            "{error:?}"
        );
    }

    /// Out-of-range numbers are refused rather than clamped.
    #[test]
    fn out_of_range_numbers_are_refused() {
        let mut request = synthetic_request();
        request.sentiment_score = 5.0;
        assert!(matches!(
            request.build_news_event(Uuid::new_v4()).unwrap_err(),
            SandboxError::ScoreOutOfRange { .. }
        ));

        let mut request = synthetic_request();
        request.confidence = -0.1;
        assert!(matches!(
            request.build_news_event(Uuid::new_v4()).unwrap_err(),
            SandboxError::ConfidenceOutOfRange { .. }
        ));

        let mut request = synthetic_request();
        if let InstrumentTarget::Synthetic(instrument) = &mut request.instrument {
            instrument.atr_pct_20d = 99.0;
        }
        assert!(matches!(
            request.build_news_event(Uuid::new_v4()).unwrap_err(),
            SandboxError::AtrOutOfRange { .. }
        ));
    }

    /// A crossed quote is refused: it would be an arbitrage the POC invented.
    #[test]
    fn a_crossed_quote_is_refused() {
        let mut request = synthetic_request();
        request.quote = Some(SyntheticQuote {
            bid_price: 101.0,
            ask_price: 100.0,
            age_ms: 0,
        });
        assert!(matches!(
            request.build_news_event(Uuid::new_v4()).unwrap_err(),
            SandboxError::QuoteCrossed { .. }
        ));
    }

    /// An empty headline is refused before anything is built.
    #[test]
    fn an_empty_headline_is_refused() {
        let mut request = synthetic_request();
        request.headline = "   ".into();
        assert!(matches!(
            request.build_news_event(Uuid::new_v4()).unwrap_err(),
            SandboxError::EmptyHeadline
        ));
    }

    /// AC2: live armed is refused.
    #[test]
    fn a_live_armed_engine_refuses() {
        let policy = SandboxPolicy {
            live_armed: true,
            ..policy()
        };
        assert_eq!(
            policy.authorise("tok", "127.0.0.1", "http://127.0.0.1", "127.0.0.1:9090"),
            Err(InjectionRefusal::LiveArmed)
        );
    }

    /// AC2: a non-virtual broker is refused, which is the confinement.
    #[test]
    fn a_non_virtual_broker_refuses() {
        let policy = SandboxPolicy {
            broker_is_virtual: false,
            ..policy()
        };
        assert_eq!(
            policy.authorise("tok", "127.0.0.1", "http://127.0.0.1", "127.0.0.1:9090"),
            Err(InjectionRefusal::BrokerNotVirtual)
        );
    }

    /// AC3: the token, the Host and the Origin are each checked.
    #[test]
    fn a_wrong_token_host_or_origin_is_refused() {
        let policy = policy();
        let bind = "127.0.0.1:9090";

        assert_eq!(
            policy.authorise("wrong", "127.0.0.1", "http://127.0.0.1", bind),
            Err(InjectionRefusal::BadToken)
        );
        assert_eq!(
            policy.authorise("tok", "evil.example", "http://127.0.0.1", bind),
            Err(InjectionRefusal::BadHost)
        );
        assert_eq!(
            policy.authorise("tok", "127.0.0.1", "http://evil.example", bind),
            Err(InjectionRefusal::BadOrigin)
        );
        assert_eq!(
            policy.authorise("", "127.0.0.1", "http://127.0.0.1", bind),
            Err(InjectionRefusal::BadToken)
        );
    }

    /// A well-formed request is allowed, in all the header spellings a browser
    /// can produce.
    #[test]
    fn a_well_formed_request_is_allowed() {
        let policy = policy();
        let bind = "127.0.0.1:9090";

        for (host, origin) in [
            ("127.0.0.1:9090", "http://127.0.0.1:9090"),
            ("127.0.0.1", "http://127.0.0.1"),
            ("127.0.0.1:9090", "http://127.0.0.1:9090/"),
        ] {
            assert_eq!(
                policy.authorise("tok", host, origin, bind),
                Ok(()),
                "{host} / {origin}"
            );
        }
    }

    /// Confinement outranks authentication: an armed live engine reports the
    /// more important refusal even when the token is also wrong.
    #[test]
    fn confinement_outranks_authentication() {
        let policy = SandboxPolicy {
            live_armed: true,
            ..policy()
        };
        assert_eq!(
            policy.authorise(
                "wrong",
                "evil.example",
                "http://evil.example",
                "127.0.0.1:9090"
            ),
            Err(InjectionRefusal::LiveArmed)
        );
    }

    /// A control that would do nothing is not silently ignored: a broker
    /// latency against a non-virtual broker is a refusal, which is checked here
    /// as the same policy the route applies.
    #[test]
    fn broker_latency_against_a_real_broker_is_a_refusal() {
        let mut request = synthetic_request();
        request.controls.broker_latency_ms = Some(50);
        let policy = SandboxPolicy {
            broker_is_virtual: false,
            ..policy()
        };
        // The request itself is valid; the *policy* refuses it, because the
        // control would have nowhere to apply.
        assert!(request.validate().is_ok());
        assert_eq!(
            policy.authorise("tok", "127.0.0.1", "http://127.0.0.1", "127.0.0.1:9090"),
            Err(InjectionRefusal::BrokerNotVirtual)
        );
    }

    /// The controls' own bounds are enforced.
    #[test]
    fn control_bounds_are_enforced() {
        let controls = SandboxControls {
            news_delay_ms: Some(MAX_NEWS_DELAY_MS + 1),
            ..SandboxControls::default()
        };
        assert!(matches!(
            controls.validate(),
            Err(SandboxError::NewsDelayOutOfRange { .. })
        ));

        let controls = SandboxControls {
            price_move_pct: Some(500.0),
            ..SandboxControls::default()
        };
        assert!(matches!(
            controls.validate(),
            Err(SandboxError::PriceMoveOutOfRange { .. })
        ));
    }

    /// A request with no controls is legitimate: an injection is a fixture, not
    /// always a fault injection.
    #[test]
    fn a_request_with_no_controls_is_allowed() {
        assert!(SandboxControls::default().is_empty());
        assert!(synthetic_request().validate().is_ok());
    }

    /// **The safety property, and the reason the tag defaults to `false`.**
    ///
    /// An event that did not come through the sandbox must not be tagged
    /// synthetic, because every surface that excludes synthetic rows excludes
    /// them by this flag. If the default were `true`, a real feed's events
    /// would be silently dropped from training, KPI and promotion — the
    /// opposite of the bug this story exists to prevent.
    #[test]
    fn an_event_outside_the_sandbox_is_not_synthetic() {
        let real = ScenarioEvent::qualifying(
            Symbol::from_registered("NOVO-B").expect("a registered ticker"),
            "Novo Nordisk beats earnings expectations",
            350.0,
        )
        .to_news_event(Uuid::new_v4());

        assert!(
            !real.synthetic,
            "a real event must never be tagged synthetic"
        );
    }

    /// A synthetic event serialises but does not deserialise, and that is a finding
    /// rather than a bug to work around.
    ///
    /// [`Symbol`]'s hand-written `Deserialize` rejects any ticker that is not in
    /// the universe registry, which is the right default: an unregistered
    /// ticker reaching the strategy from a wire payload would be a typo
    /// trading. But a synthetic ticker *is* unregistered by definition, so a
    /// synthetic event can be written to JSON and never read back.
    ///
    /// This matters and is asserted rather than hidden: the audit trail and the
    /// JSONL capture layer write this shape, so a synthetic row would be
    /// written and then be unreadable by anything that deserialises it
    /// (`src/explain`'s audit reader, for one). The in-process path is
    /// unaffected — the engine holds a `NewsEvent`, not a string.
    #[test]
    fn a_synthetic_event_serialises_but_does_not_deserialise() {
        let request = synthetic_request();
        let event = request
            .build_news_event(Uuid::new_v4())
            .expect("a valid request builds");

        let json = serde_json::to_string(&event).expect("a synthetic event serialises");
        assert!(
            json.contains("\"synthetic\":true"),
            "the tag is on the wire: {json}"
        );

        let back = serde_json::from_str::<NewsEvent>(&json);
        assert!(
            back.is_err(),
            "and it cannot be read back, because Symbol refuses an unregistered ticker"
        );
    }

    /// A JSON payload with no `synthetic` field loads as *not* synthetic.
    ///
    /// This is the `#[serde(default)]` doing its job: every fixture written
    /// before SS-40 must still load, and the only honest reading of an absent
    /// field is "not synthetic".
    #[test]
    fn an_older_payload_without_the_field_loads_as_real() {
        let json = r#"{"id":"11111111-1111-1111-1111-111111111111","symbol":"NOVO-B","published_at":"2026-01-01T00:00:00Z","source":"replay","headline":"h","body_summary":"","sentiment":"Positive","sentiment_score":0.9,"category":"Earnings","confidence":0.9}"#;

        let event: NewsEvent = serde_json::from_str(json).expect("an older payload still loads");

        assert!(
            !event.synthetic,
            "an absent field must read as real, not synthetic"
        );
    }
}
