//! Latest-value quote slots (story SS-51).
//!
//! The quote path used to be a queue: a forwarder task moved every quote the feed
//! produced into a 1,024-slot channel, and the engine drained that channel only
//! when a news event arrived. Two consequences (handover 2 P0-9):
//!
//! 1. **Stale quotes are served.** Nothing drains while news is quiet, so the
//!    engine evaluates an event against whatever happened to be last in the
//!    channel rather than the live book.
//! 2. **Back-pressure on the feed.** A bounded channel whose consumer is idle
//!    makes the producer wait, so a burst of quotes during a quiet news period
//!    applies pressure to the feed itself.
//!
//! A *latest-value slot* per instrument removes both. The feed task writes the
//! newest quote into the slot, always overwriting; the engine reads the slot
//! directly. Nothing queues and nothing waits.
//!
//! ## Why this is safe without the engine holding a lock
//!
//! The slots are `RwLock<HashMap<Symbol, Quote>>`, written by the feed task and
//! read by the event loop. That is the same shape as [`InstrumentCache`], which
//! already exists and is trusted, and neither task ever holds the lock across an
//! await: writers hold it only for the insert, readers only for the get. So the
//! hot path never blocks on a lock that another task is holding across I/O.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::model::{Quote, Symbol};

/// Per-instrument latest-value quote slots.
///
/// Not `Clone` on purpose: two copies could drift apart, and the whole point is
/// that there is exactly one authoritative book the engine reads.
#[derive(Debug, Default)]
pub struct QuoteSlots {
    by_symbol: RwLock<HashMap<Symbol, Quote>>,
}

impl QuoteSlots {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Store `quote` as the latest for its symbol, overwriting whatever was
    /// there.
    ///
    /// Overwriting is the entire design: an older quote has no value once a
    /// newer one exists, and the alternative (queueing them) is the defect being
    /// fixed. Returns the quote it replaced, so a caller can tell a first
    /// arrival from an update.
    pub fn publish(&self, quote: Quote) -> Option<Quote> {
        let mut slots = self.by_symbol.write().expect("quote slots poisoned");
        slots.insert(quote.symbol, quote)
    }

    /// The latest quote for `symbol`, if any.
    ///
    /// Cloned rather than borrowed: the guard would otherwise have to outlive
    /// the call, and a `Quote` is small enough that the copy is cheaper than
    /// the lifetime constraint. Same reasoning as [`InstrumentCache`].
    #[must_use]
    pub fn latest(&self, symbol: Symbol) -> Option<Quote> {
        let slots = self.by_symbol.read().expect("quote slots poisoned");
        slots.get(&symbol).cloned()
    }

    /// Every symbol currently tracked, so a sweep can visit all of them.
    #[must_use]
    pub fn symbols(&self) -> Vec<Symbol> {
        let slots = self.by_symbol.read().expect("quote slots poisoned");
        slots.keys().copied().collect()
    }

    /// How many symbols have a quote.
    #[must_use]
    pub fn len(&self) -> usize {
        let slots = self.by_symbol.read().expect("quote slots poisoned");
        slots.len()
    }

    /// Whether any symbol has a quote.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let slots = self.by_symbol.read().expect("quote slots poisoned");
        slots.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(symbol: Symbol, price: f64) -> Quote {
        Quote {
            symbol,
            bid_price: price - 0.05,
            ask_price: price + 0.05,
            bid_size: 1_000,
            ask_size: 1_000,
            previous_close: Some(price),
            timestamp: chrono::Utc::now(),
        }
    }

    /// A publish overwrites, so a burst of quotes cannot accumulate.
    ///
    /// This is the property the queue lacked: 10_000 quotes for one symbol leave
    /// exactly one slot, not a backlog that has to be drained later.
    #[test]
    fn a_burst_of_quotes_leaves_one_slot() {
        let slots = QuoteSlots::new();
        let symbol = Symbol("NOVO-B");

        for i in 0..10_000u32 {
            slots.publish(quote(symbol, 100.0 + f64::from(i)));
        }

        assert_eq!(slots.len(), 1, "one symbol, one slot");
        let latest = slots.latest(symbol).expect("the symbol is present");
        assert_eq!(
            latest.ask_price,
            100.0 + f64::from(9_999) + 0.05,
            "the newest quote wins, not the oldest"
        );
    }

    /// Distinct symbols hold distinct slots, so one busy instrument cannot
    /// evict another.
    #[test]
    fn symbols_do_not_evict_each_other() {
        let slots = QuoteSlots::new();
        slots.publish(quote(Symbol("NOVO-B"), 90.0));
        slots.publish(quote(Symbol("DSV"), 80.0));

        assert_eq!(slots.len(), 2);
        assert_eq!(
            slots.latest(Symbol("NOVO-B")).expect("present").ask_price,
            90.05
        );
        assert_eq!(
            slots.latest(Symbol("DSV")).expect("present").ask_price,
            80.05
        );
        assert!(slots.latest(Symbol("UNKNOWN")).is_none());
    }

    /// An unknown symbol is simply absent, which the engine already treats as
    /// "no quote" rather than as an error.
    #[test]
    fn an_unknown_symbol_is_absent_not_an_error() {
        let slots = QuoteSlots::new();
        assert!(slots.latest(Symbol("UNKNOWN")).is_none());
        assert!(slots.is_empty());
    }

    /// `publish` returns what it replaced, so a first arrival is distinguishable
    /// from an update without a second lookup.
    #[test]
    fn publish_reports_what_it_replaced() {
        let slots = QuoteSlots::new();
        let symbol = Symbol("NOVO-B");

        assert!(
            slots.publish(quote(symbol, 90.0)).is_none(),
            "the first publish has nothing to replace"
        );
        let replaced = slots
            .publish(quote(symbol, 91.0))
            .expect("the second publish replaces the first");
        assert_eq!(replaced.ask_price, 90.05, "it reports the older quote");
    }

    /// The engine sweeps positions, so the slots must be enumerable.
    #[test]
    fn symbols_are_enumerable_for_a_sweep() {
        let slots = QuoteSlots::new();
        slots.publish(quote(Symbol("NOVO-B"), 90.0));
        slots.publish(quote(Symbol("DSV"), 80.0));

        let mut symbols = slots.symbols();
        symbols.sort_by_key(|s| s.as_str().to_string());
        assert_eq!(
            symbols,
            vec![Symbol("DSV"), Symbol("NOVO-B")],
            "every tracked symbol is reachable"
        );
    }
}
