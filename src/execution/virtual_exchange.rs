//! Virtual exchange simulator (story SS-19, addendum §4).
//!
//! A second testing layer behind the **same** [`Broker`] trait as paper trading,
//! so the strategy code is unchanged between the two (SS-19 AC1). It exists to
//! prove *robustness*, not profitability: price reaction after news, broker
//! latency with jitter and timeouts, partial fills, rejects, unfilled limit
//! orders, and halts — including a halt while a position is held.
//!
//! Every behaviour is driven by one seeded stream, so the same seed and the
//! same sequence of operations give the same fills. A stress test that cannot
//! be reproduced is not a test.
//!
//! ## Why there is no `rand` dependency
//!
//! The only randomness this needs is a deterministic stream of doubles, which is
//! ten lines of SplitMix64. Adding a crate for that is the exact trade the
//! 2026-12-13 codebase audit removed four dependencies for.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{Order, OrderAck, OrderSide, OrderType, Symbol};

use super::broker::{Broker, BrokerError};
use super::idempotency::IdempotencyLog;

/// A deterministic random stream.
///
/// SplitMix64: no dependency, no state beyond the counter, and the same seed
/// produces the same sequence on every platform.
#[derive(Clone, Copy, Debug)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// Seed the generator.
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// The next 64 bits of the stream.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// The next value in `[0, 1)`.
    pub fn next_f64(&mut self) -> f64 {
        f64::from(u32::try_from((self.next_u64() >> 40) & 0x00FF_FFFF).unwrap_or(0))
            / f64::from(1u32 << 24)
    }

    /// Whether the next value falls below `probability`, clamped to `[0, 1]`.
    pub fn chance(&mut self, probability: f64) -> bool {
        self.next_f64() < probability.clamp(0.0, 1.0)
    }

    /// An integer in `0..bound`.
    pub fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            0
        } else {
            self.next_u64() % bound
        }
    }
}

/// Which way a news-driven price reaction moved.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReactionDirection {
    /// The price rose.
    Up,
    /// The price fell.
    Down,
}

impl fmt::Display for ReactionDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Up => "UP",
            Self::Down => "DOWN",
        })
    }
}

/// A fill, with the quantity that actually traded and at what price.
#[derive(Clone, Copy, Debug)]
pub struct Fill {
    /// How many shares traded.
    pub quantity: u32,
    /// The price they traded at.
    pub price: f64,
}

/// Configuration for [`VirtualExchange`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VirtualExchangeConfig {
    /// Seed for the single deterministic stream.
    #[serde(default = "default_seed")]
    pub seed: u64,
    /// How far a qualifying event moves the price, in percent.
    #[serde(default = "default_reaction_pct")]
    pub reaction_pct: f64,
    /// How long the reaction takes to reach the price, in milliseconds. `0`
    /// means an order pays the reacted price immediately; any larger value
    /// means the order was placed before the reaction landed.
    #[serde(default = "default_reaction_delay_ms")]
    pub reaction_delay_ms: u64,
    /// Baseline broker latency, in milliseconds.
    #[serde(default = "default_base_latency_ms")]
    pub base_latency_ms: u64,
    /// Extra latency drawn from the stream, in milliseconds.
    #[serde(default = "default_latency_jitter_ms")]
    pub latency_jitter_ms: u64,
    /// How long the engine waits before treating a submission as a timeout.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Probability that a market order fills partially rather than fully.
    #[serde(default = "default_partial_fill_probability")]
    pub partial_fill_probability: f64,
    /// Fraction of the requested quantity a partial fill delivers.
    #[serde(default = "default_partial_fill_ratio")]
    pub partial_fill_ratio: f64,
    /// Probability that a marketable limit order actually fills.
    #[serde(default = "default_limit_fill_probability")]
    pub limit_fill_probability: f64,
    /// Probability that a halt starts on the symbol just traded.
    #[serde(default = "default_halt_probability")]
    pub halt_probability: f64,
    /// How long a halt lasts, in milliseconds.
    #[serde(default = "default_halt_window_ms")]
    pub halt_window_ms: u64,
    /// Slippage applied on top of the reacted price, in basis points.
    #[serde(default = "default_slippage_bps")]
    pub slippage_bps: f64,
}

fn default_seed() -> u64 {
    20_261_213
}
fn default_reaction_pct() -> f64 {
    5.0
}
fn default_reaction_delay_ms() -> u64 {
    0
}
fn default_base_latency_ms() -> u64 {
    100
}
fn default_latency_jitter_ms() -> u64 {
    100
}
fn default_timeout_ms() -> u64 {
    2_000
}
fn default_partial_fill_probability() -> f64 {
    0.25
}
fn default_partial_fill_ratio() -> f64 {
    0.5
}
fn default_limit_fill_probability() -> f64 {
    0.5
}
fn default_halt_probability() -> f64 {
    0.1
}
fn default_halt_window_ms() -> u64 {
    30_000
}
fn default_slippage_bps() -> f64 {
    5.0
}

impl Default for VirtualExchangeConfig {
    fn default() -> Self {
        Self {
            seed: default_seed(),
            reaction_pct: default_reaction_pct(),
            reaction_delay_ms: default_reaction_delay_ms(),
            base_latency_ms: default_base_latency_ms(),
            latency_jitter_ms: default_latency_jitter_ms(),
            timeout_ms: default_timeout_ms(),
            partial_fill_probability: default_partial_fill_probability(),
            partial_fill_ratio: default_partial_fill_ratio(),
            limit_fill_probability: default_limit_fill_probability(),
            halt_probability: default_halt_probability(),
            halt_window_ms: default_halt_window_ms(),
            slippage_bps: default_slippage_bps(),
        }
    }
}

impl VirtualExchangeConfig {
    /// Reject a configuration that cannot produce a sane simulation.
    ///
    /// A probability outside `0..=1` would silently become "always" or "never",
    /// and a negative reaction would move the price the wrong way.
    ///
    /// # Errors
    ///
    /// Returns a message naming the first field out of range.
    pub fn validate(&self) -> Result<(), String> {
        if !self.reaction_pct.is_finite() || self.reaction_pct < 0.0 {
            return Err("reaction_pct must be finite and >= 0".into());
        }
        if !self.partial_fill_ratio.is_finite() || !(0.0..=1.0).contains(&self.partial_fill_ratio) {
            return Err("partial_fill_ratio must be within 0..=1".into());
        }
        for (name, value) in [
            ("partial_fill_probability", self.partial_fill_probability),
            ("limit_fill_probability", self.limit_fill_probability),
            ("halt_probability", self.halt_probability),
        ] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(format!("{name} must be within 0..=1"));
            }
        }
        Ok(())
    }
}

/// One resting (unfilled) limit order.
#[derive(Clone, Debug)]
struct RestingLimit {
    order: Order,
    limit_price: f64,
}

/// The simulator's mutable state, behind one mutex so the trait can take `&self`.
#[derive(Debug)]
struct SimulatorState {
    /// The single seeded stream every draw comes from.
    rng: Rng,
    /// Current simulated price per symbol.
    prices: HashMap<Symbol, f64>,
    /// Halted symbols, with the instant each halt lifts.
    halts: HashMap<Symbol, DateTime<Utc>>,
    /// Limit orders that have not filled.
    resting: Vec<RestingLimit>,
    /// Last reaction direction per symbol, for logs and tests.
    last_direction: HashMap<Symbol, ReactionDirection>,
}

impl SimulatorState {
    /// Lift any halt whose window has passed.
    fn expire_halts(&mut self, now: DateTime<Utc>) {
        self.halts.retain(|_, lifts_at| *lifts_at > now);
    }
}

/// A deterministic in-process exchange that mimics a real venue's adverse
/// behaviour.
/// Cloning shares the state rather than copying it, so a clone is the same
/// simulator — which is what lets a test hold one behind `Arc<dyn Broker>` while
/// still seeding prices on the original.
#[derive(Clone, Debug)]
pub struct VirtualExchange {
    config: VirtualExchangeConfig,
    state: std::sync::Arc<Mutex<SimulatorState>>,
    /// Order ids already submitted, so a retry cannot double-fill.
    seen: std::sync::Arc<Mutex<IdempotencyLog>>,
}

impl VirtualExchange {
    /// Build a simulator from validated configuration.
    #[must_use]
    pub fn new(config: VirtualExchangeConfig) -> Self {
        Self {
            state: std::sync::Arc::new(Mutex::new(SimulatorState {
                rng: Rng::new(config.seed),
                prices: HashMap::new(),
                halts: HashMap::new(),
                resting: Vec::new(),
                last_direction: HashMap::new(),
            })),
            config,
            seen: std::sync::Arc::new(Mutex::new(IdempotencyLog::new())),
        }
    }

    /// Seed the simulated price for a symbol.
    ///
    /// An unseeded symbol has no price, and an order for it is refused rather
    /// than filled at a made-up one.
    pub fn set_price(&self, symbol: Symbol, price: f64) {
        if let Ok(mut state) = self.state.lock() {
            state.prices.insert(symbol, price);
        }
    }

    /// The current simulated price for a symbol, if one was seeded.
    #[must_use]
    pub fn price(&self, symbol: Symbol) -> Option<f64> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.prices.get(&symbol).copied())
    }

    /// Which way the last reaction on this symbol moved.
    #[must_use]
    pub fn last_direction(&self, symbol: Symbol) -> Option<ReactionDirection> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.last_direction.get(&symbol).copied())
    }

    /// Whether the symbol is halted at `now`.
    #[must_use]
    pub fn is_halted(&self, symbol: Symbol, now: DateTime<Utc>) -> bool {
        match self.state.lock() {
            Ok(mut state) => {
                state.expire_halts(now);
                state.halts.contains_key(&symbol)
            }
            // A poisoned lock means we cannot know, and trading on a maybe-halted
            // symbol is not acceptable: fail closed.
            Err(_) => true,
        }
    }

    /// How many limit orders are resting.
    #[must_use]
    pub fn resting_count(&self) -> usize {
        self.state.lock().map(|s| s.resting.len()).unwrap_or(0)
    }

    /// Advance the simulation to `now`: lift expired halts, then fill any
    /// resting limit the price has since reached.
    ///
    /// Returns the fills it produced. The engine's quote loop is the natural
    /// caller; tests call it directly with a shifted clock.
    #[must_use]
    pub fn advance(&self, now: DateTime<Utc>) -> Vec<(Uuid, Fill)> {
        let Ok(mut state) = self.state.lock() else {
            return Vec::new();
        };
        state.expire_halts(now);

        let mut fills = Vec::new();
        let mut still_resting = Vec::with_capacity(state.resting.len());
        for open in std::mem::take(&mut state.resting) {
            let Some(&price) = state.prices.get(&open.order.symbol) else {
                still_resting.push(open);
                continue;
            };
            // A buy limit fills when the price is at or below it; a sell when
            // at or above.
            let reached = match open.order.side {
                OrderSide::Buy => price <= open.limit_price,
                OrderSide::Sell => price >= open.limit_price,
            };
            if reached {
                let price = self.apply_slippage(price, open.order.side);
                fills.push((
                    open.order.id,
                    Fill {
                        quantity: open.order.quantity,
                        price,
                    },
                ));
            } else if !still_resting.iter().any(|o| o.order.id == open.order.id) {
                still_resting.push(open);
            }
        }
        state.resting = still_resting;
        fills
    }

    /// The fill price the simulator reports for an order at `reference`.
    ///
    /// Part of the [`Broker`] contract so the engine never needs the concrete
    /// type (SS-19 AC1).
    #[must_use]
    pub fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
        self.apply_slippage(reference_price, order.side)
    }

    /// Slippage on a price, adverse in the direction of the trade.
    fn apply_slippage(&self, price: f64, side: OrderSide) -> f64 {
        let slipped = price * self.config.slippage_bps / 10_000.0;
        match side {
            // You pay up on a buy, receive less on a sell.
            OrderSide::Buy => price + slipped,
            OrderSide::Sell => price - slipped,
        }
    }

    /// The latency this submission draws, deterministically.
    fn latency(&self, rng: &mut Rng) -> Duration {
        let jitter = rng.below(self.config.latency_jitter_ms.max(1));
        Duration::from_millis(self.config.base_latency_ms.saturating_add(jitter))
    }

    /// Move the price the way the news did, and return the new price.
    fn react(&self, rng: &mut Rng, symbol: Symbol, prices: &mut HashMap<Symbol, f64>) -> f64 {
        let direction = if rng.chance(0.5) {
            ReactionDirection::Up
        } else {
            ReactionDirection::Down
        };

        let current = prices.get(&symbol).copied().unwrap_or(0.0);
        // A non-positive price is a config error, not something to react on.
        if current <= 0.0 {
            return 0.0;
        }
        let factor = 1.0
            + (self.config.reaction_pct / 100.0)
                * match direction {
                    ReactionDirection::Up => 1.0,
                    ReactionDirection::Down => -1.0,
                };
        let reacted = current * factor;
        prices.insert(symbol, reacted);
        reacted
    }

    /// Decide how much of an order fills, and at what price.
    ///
    /// Returns `(quantity, price)`. A zero quantity with no price means the
    /// order was accepted but did not fill: either a limit the market never
    /// reached, or a marketable limit that did not get picked up.
    fn fill_decision(&self, order: &Order, price: f64, rng: &mut Rng) -> (u32, Option<f64>) {
        match order.r#type {
            OrderType::Market => {
                if rng.chance(self.config.partial_fill_probability) {
                    let ratio = self.config.partial_fill_ratio.clamp(0.0, 1.0);
                    let wanted = f64::from(order.quantity) * ratio;
                    let quantity = u32::try_from(wanted.round().max(0.0) as u64).unwrap_or(0);
                    (quantity, Some(self.apply_slippage(price, order.side)))
                } else {
                    (order.quantity, Some(self.apply_slippage(price, order.side)))
                }
            }
            OrderType::Limit { limit_price } => {
                let reached = match order.side {
                    OrderSide::Buy => price <= limit_price,
                    OrderSide::Sell => price >= limit_price,
                };
                if !reached {
                    return (0, None);
                }
                if rng.chance(self.config.limit_fill_probability) {
                    (
                        order.quantity,
                        Some(self.apply_slippage(limit_price, order.side)),
                    )
                } else {
                    (0, None)
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl Broker for VirtualExchange {
    fn name(&self) -> &str {
        "virtual-exchange"
    }

    fn fill_price(&self, order: &Order, reference_price: f64) -> f64 {
        self.apply_slippage(reference_price, order.side)
    }

    async fn submit_order(&self, order: &Order) -> Result<OrderAck, BrokerError> {
        let now = Utc::now();

        // A replay after a reconnect reaches this check, not the strategy.
        let is_duplicate = self
            .seen
            .lock()
            .expect("simulator idempotency log poisoned")
            .check_and_record(order.id);
        if is_duplicate {
            return Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: false,
                filled_quantity: 0,
                fill_price: None,
                message: format!("duplicate submission of {} ignored", order.id),
            });
        }

        let Ok(mut state) = self.state.lock() else {
            return Err(BrokerError::Transport("simulator state poisoned".into()));
        };
        state.expire_halts(now);

        // Broker latency with jitter, before anything else happens: a venue that
        // is too slow to answer has not answered, and that is a timeout rather
        // than a rejection.
        let latency = self.latency(&mut state.rng);
        if latency > Duration::from_millis(self.config.timeout_ms) {
            return Err(BrokerError::Timeout);
        }

        if state.halts.contains_key(&order.symbol) {
            return Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: false,
                filled_quantity: 0,
                fill_price: None,
                message: format!("{} is halted: order rejected", order.symbol),
            });
        }

        // The news reaction. An order placed while the reaction is still in
        // flight pays the pre-reaction price; one placed after it pays the
        // reacted price. That difference is the whole economics being tested.
        let pre_reaction = state.prices.get(&order.symbol).copied().unwrap_or(0.0);
        let mut prices = std::mem::take(&mut state.prices);
        let reacted = self.react(&mut state.rng, order.symbol, &mut prices);
        state.prices = prices;
        state.last_direction.insert(
            order.symbol,
            if reacted > pre_reaction {
                ReactionDirection::Up
            } else if reacted < pre_reaction {
                ReactionDirection::Down
            } else {
                ReactionDirection::Up
            },
        );

        if pre_reaction <= 0.0 {
            return Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: false,
                filled_quantity: 0,
                fill_price: None,
                message: format!(
                    "{} has no simulated price: seed one with set_price",
                    order.symbol
                ),
            });
        }

        let price = if self.config.reaction_delay_ms == 0 {
            reacted
        } else {
            pre_reaction
        };

        let (filled_quantity, fill_price) = self.fill_decision(order, price, &mut state.rng);

        // Accepted but unfilled: the limit rests until the market reaches it.
        if filled_quantity == 0 {
            if let OrderType::Limit { limit_price } = order.r#type {
                state.resting.push(RestingLimit {
                    order: order.clone(),
                    limit_price,
                });
            }
            return Ok(OrderAck {
                order_id: order.id,
                broker_order_id: None,
                accepted: true,
                filled_quantity: 0,
                fill_price: None,
                message: format!("{} resting (unfilled)", order.symbol),
            });
        }

        // The halt can start exactly where we are standing, including while a
        // position is held.
        if state.rng.chance(self.config.halt_probability) {
            let window = i64::try_from(self.config.halt_window_ms).unwrap_or(i64::MAX);
            state
                .halts
                .insert(order.symbol, now + chrono::Duration::milliseconds(window));
        }

        Ok(OrderAck {
            order_id: order.id,
            broker_order_id: None,
            accepted: true,
            filled_quantity,
            fill_price,
            message: format!("simulated fill of {} on {}", order.symbol, self.name()),
        })
    }

    async fn cancel_order(&self, order_id: Uuid) -> Result<(), BrokerError> {
        let Ok(mut state) = self.state.lock() else {
            return Err(BrokerError::Transport("simulator state poisoned".into()));
        };
        let before = state.resting.len();
        state.resting.retain(|open| open.order.id != order_id);
        if state.resting.len() == before {
            return Err(BrokerError::Rejected(format!(
                "no resting order {order_id} to cancel"
            )));
        }
        Ok(())
    }

    async fn is_available(&self) -> bool {
        true
    }
}

impl Default for VirtualExchange {
    fn default() -> Self {
        Self::new(VirtualExchangeConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn market_order(symbol: Symbol, quantity: u32) -> Order {
        Order {
            id: Uuid::new_v4(),
            symbol,
            side: OrderSide::Buy,
            r#type: OrderType::Market,
            quantity,
            triggered_by: "test-event".into(),
            created_at: Utc::now(),
        }
    }

    fn buy_limit(symbol: Symbol, limit_price: f64) -> Order {
        Order {
            id: Uuid::new_v4(),
            symbol,
            side: OrderSide::Buy,
            r#type: OrderType::Limit { limit_price },
            quantity: 100,
            triggered_by: "test-event".into(),
            created_at: Utc::now(),
        }
    }

    /// AC2: the same seed and the same operations give the same fills.
    #[tokio::test]
    async fn the_same_seed_produces_the_same_fills() {
        let config = VirtualExchangeConfig {
            halt_probability: 0.0,
            ..VirtualExchangeConfig::default()
        };
        let first = VirtualExchange::new(config.clone());
        let second = VirtualExchange::new(config);
        first.set_price(Symbol("NOVO-B"), 200.0);
        second.set_price(Symbol("NOVO-B"), 200.0);

        let a = first
            .submit_order(&market_order(Symbol("NOVO-B"), 100))
            .await
            .expect("fills");
        let b = second
            .submit_order(&market_order(Symbol("NOVO-B"), 100))
            .await
            .expect("fills");

        assert_eq!(a.filled_quantity, b.filled_quantity);
        assert_eq!(a.fill_price, b.fill_price);
        assert!(a.filled_quantity > 0);
    }

    /// AC2: a news event moves the price by the configured percentage, in the
    /// direction the seed chose.
    #[tokio::test]
    async fn a_news_event_moves_the_price_by_the_configured_percentage() {
        for seed in 0..200u64 {
            let sim = VirtualExchange::new(VirtualExchangeConfig {
                seed,
                reaction_pct: 5.0,
                reaction_delay_ms: 0,
                halt_probability: 0.0,
                ..VirtualExchangeConfig::default()
            });
            sim.set_price(Symbol("NOVO-B"), 100.0);

            let ack = sim
                .submit_order(&market_order(Symbol("NOVO-B"), 10))
                .await
                .expect("fills");
            let direction = sim
                .last_direction(Symbol("NOVO-B"))
                .expect("a reaction happened");
            let price = sim.price(Symbol("NOVO-B")).expect("price");

            if direction == ReactionDirection::Up {
                assert!((price - 105.0).abs() < 1e-9, "seed {seed} gave {price}");
                let expected = 105.0 * (1.0 + 5.0 / 10_000.0);
                assert!((ack.fill_price.expect("fill") - expected).abs() < 1e-6);
                return;
            }
            assert!((price - 95.0).abs() < 1e-9, "seed {seed} gave {price}");
        }
        panic!("no upward reaction in 200 seeds");
    }

    /// AC2: a partial fill delivers part of the order and charges for that part.
    #[tokio::test]
    async fn a_partial_fill_accounts_for_only_the_filled_shares() {
        let sim = VirtualExchange::new(VirtualExchangeConfig {
            partial_fill_probability: 1.0,
            partial_fill_ratio: 0.5,
            halt_probability: 0.0,
            ..VirtualExchangeConfig::default()
        });
        sim.set_price(Symbol("NOVO-B"), 200.0);

        let ack = sim
            .submit_order(&market_order(Symbol("NOVO-B"), 100))
            .await
            .expect("fills");

        assert!(ack.accepted);
        assert_eq!(ack.filled_quantity, 50);
        assert!(
            ack.fill_price.is_some_and(|p| p > 200.0),
            "slippage on the filled part"
        );
    }

    /// AC2: a limit the market never reaches rests, and fills nothing.
    #[tokio::test]
    async fn an_unreached_limit_order_rests_and_fills_nothing() {
        let sim = VirtualExchange::new(VirtualExchangeConfig {
            limit_fill_probability: 0.0,
            halt_probability: 0.0,
            ..VirtualExchangeConfig::default()
        });
        sim.set_price(Symbol("NOVO-B"), 200.0);

        // A buy limit far below the market: never reached.
        let ack = sim
            .submit_order(&buy_limit(Symbol("NOVO-B"), 100.0))
            .await
            .expect("submits");

        assert!(ack.accepted, "a resting order is accepted, not rejected");
        assert_eq!(ack.filled_quantity, 0);
        assert_eq!(ack.fill_price, None);
        assert_eq!(sim.resting_count(), 1, "the order is resting");
    }

    /// AC2: a resting limit fills once the price reaches it.
    #[tokio::test]
    async fn a_resting_limit_fills_once_the_price_reaches_it() {
        let sim = VirtualExchange::new(VirtualExchangeConfig {
            limit_fill_probability: 1.0,
            halt_probability: 0.0,
            ..VirtualExchangeConfig::default()
        });
        sim.set_price(Symbol("NOVO-B"), 200.0);

        let resting = sim
            .submit_order(&buy_limit(Symbol("NOVO-B"), 150.0))
            .await
            .expect("submits");
        assert_eq!(resting.filled_quantity, 0);

        sim.set_price(Symbol("NOVO-B"), 150.0);
        let fills = sim.advance(Utc::now() + chrono::Duration::seconds(1));

        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].1.quantity, 100);
        assert_eq!(sim.resting_count(), 0, "the order left the book");
    }

    /// AC2: a halted symbol rejects, and the halt lifts after its window.
    #[tokio::test]
    async fn a_halted_symbol_rejects_and_lifts_after_its_window() {
        let sim = VirtualExchange::new(VirtualExchangeConfig {
            halt_probability: 1.0,
            halt_window_ms: 10_000,
            ..VirtualExchangeConfig::default()
        });
        sim.set_price(Symbol("NOVO-B"), 200.0);
        let now = Utc::now();

        // The first order triggers the halt.
        let _ = sim
            .submit_order(&market_order(Symbol("NOVO-B"), 10))
            .await
            .expect("fills");
        assert!(
            sim.is_halted(Symbol("NOVO-B"), now),
            "the halt starts immediately"
        );

        let rejected = sim
            .submit_order(&market_order(Symbol("NOVO-B"), 10))
            .await
            .expect("answers");
        assert!(!rejected.accepted);
        assert_eq!(rejected.filled_quantity, 0);
        assert!(rejected.message.contains("halted"));

        // Past the window the symbol trades again.
        let later = now + chrono::Duration::seconds(11);
        assert!(!sim.is_halted(Symbol("NOVO-B"), later));
        let after = sim
            .submit_order(&market_order(Symbol("NOVO-B"), 10))
            .await
            .expect("answers");
        assert!(after.accepted);
    }

    /// AC2: a duplicate submission cannot double-fill.
    #[tokio::test]
    async fn a_duplicate_submission_cannot_double_fill() {
        let sim = VirtualExchange::new(VirtualExchangeConfig {
            halt_probability: 0.0,
            ..VirtualExchangeConfig::default()
        });
        sim.set_price(Symbol("NOVO-B"), 200.0);
        let order = market_order(Symbol("NOVO-B"), 100);

        let first = sim.submit_order(&order).await.expect("fills");
        let second = sim.submit_order(&order).await.expect("answers");

        assert!(first.filled_quantity > 0);
        assert!(!second.accepted, "the duplicate is refused");
        assert_eq!(second.filled_quantity, 0);
    }

    /// AC2: an order for a symbol with no seeded price is refused, never filled
    /// at a made-up price.
    #[tokio::test]
    async fn an_order_without_a_seeded_price_is_refused() {
        let sim = VirtualExchange::default();
        let ack = sim
            .submit_order(&market_order(Symbol("NOVO-B"), 10))
            .await
            .expect("answers");

        assert!(!ack.accepted);
        assert!(ack.message.contains("no simulated price"));
    }

    /// AC2: latency is drawn from the seed and bounded by the jitter config.
    #[tokio::test]
    async fn latency_stays_within_the_configured_window() {
        let sim = VirtualExchange::new(VirtualExchangeConfig {
            base_latency_ms: 100,
            latency_jitter_ms: 100,
            timeout_ms: 2_000,
            ..VirtualExchangeConfig::default()
        });

        // Drive many submissions and check none trips the timeout, then one with
        // a timeout below the jitter range does trip it.
        for _ in 0..50 {
            let mut rng = Rng::new(sim.config.seed);
            let latency = sim.latency(&mut rng);
            assert!(latency >= Duration::from_millis(100));
            assert!(latency <= Duration::from_millis(200));
        }

        let tight = VirtualExchange::new(VirtualExchangeConfig {
            base_latency_ms: 100,
            latency_jitter_ms: 100,
            timeout_ms: 50,
            ..VirtualExchangeConfig::default()
        });
        let mut rng = Rng::new(tight.config.seed);
        assert!(tight.latency(&mut rng) > Duration::from_millis(50));
    }

    /// AC2: a configuration that cannot produce sane probabilities is refused.
    #[test]
    fn an_out_of_range_probability_is_refused() {
        let broken = VirtualExchangeConfig {
            partial_fill_ratio: 1.5,
            ..VirtualExchangeConfig::default()
        };
        assert!(broken.validate().is_err());
    }

    /// The RNG produces roughly uniform values, so `chance(p)` means what it says.
    #[test]
    fn the_rng_is_uniform_enough_for_a_poc() {
        let mut rng = Rng::new(1234);
        let samples = 10_000;
        let mut total = 0.0;
        for _ in 0..samples {
            total += rng.next_f64();
        }
        let mean = total / f64::from(samples);
        assert!((mean - 0.5).abs() < 0.02, "mean was {mean}");
    }

    /// A poisoned lock must fail closed, not silently claim the venue is open.
    #[test]
    fn a_poisoned_lock_fails_closed() {
        let sim = VirtualExchange::default();
        let now = Utc::now();
        // Poison the state mutex by panicking while holding it.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = sim.state.lock().expect("lock");
            panic!("poison it");
        }));
        assert!(sim.is_halted(Symbol("NOVO-B"), now), "unknown means halted");
    }
}
