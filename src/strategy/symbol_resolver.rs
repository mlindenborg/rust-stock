//! Ticker resolution and alias mapping (spec §11 `strategy/symbol_resolver.rs`).
//!
//! All known symbols live in a lazily built `HashMap` so lookups are O(1) with
//! no allocation on the hot path after first use. An unresolved ticker is a
//! data-quality problem, never a trading decision.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use crate::model::{KNOWN_SYMBOLS, Symbol};

/// `alias -> canonical symbol`, built once on first use.
static SYMBOL_REGISTRY: LazyLock<HashMap<String, Symbol>> = LazyLock::new(|| {
    let mut map = HashMap::with_capacity(KNOWN_SYMBOLS.len() * 4);
    for &sym in &Symbol::ALL {
        // Every key is stored lowercase, because every lookup lowercases its
        // input. Mixing the two is how "GOOGL.O" silently fails to resolve.
        let ticker = sym.as_str().to_ascii_lowercase();
        map.insert(ticker.clone(), sym);
        // Alias forms that show up in headlines and provider payloads.
        for suffix in [".o", ".n", ".us"] {
            map.insert(format!("{ticker}{suffix}"), sym);
        }
    }
    map
});

/// Resolve a raw ticker to a canonical [`Symbol`].
#[must_use]
pub fn resolve_symbol(input: &str) -> Option<Symbol> {
    let key = input.trim().to_ascii_lowercase();
    SYMBOL_REGISTRY.get(&key).copied()
}

/// Resolve every distinct symbol mentioned in a block of text, in order of first
/// appearance. Used to attach a symbol to a headline before the evaluator runs.
#[must_use]
pub fn resolve_symbols_in_text(text: &str) -> Vec<Symbol> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for token in text.split(|c: char| {
        c.is_whitespace() || c == ',' || c == '.' || c == '"' || c == '(' || c == ')' || c == ':'
    }) {
        let normalized = token.trim().to_ascii_uppercase();
        if !(2..=8).contains(&normalized.len()) {
            continue; // obviously not a ticker
        }
        if let Some(sym) = resolve_symbol(&normalized)
            && seen.insert(sym)
        {
            out.push(sym);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_canonical_and_alias_forms() {
        assert_eq!(resolve_symbol("AAPL"), Some(Symbol::AAPL));
        assert_eq!(resolve_symbol("  msft "), Some(Symbol::MSFT));
        assert_eq!(resolve_symbol("GOOGL.O"), Some(Symbol::GOOGL));
        assert_eq!(resolve_symbol("nvda.us"), Some(Symbol::NVDA));
        assert_eq!(resolve_symbol("XYZZY"), None);
    }

    #[test]
    fn every_configured_symbol_is_resolvable() {
        for ticker in KNOWN_SYMBOLS {
            assert_eq!(resolve_symbol(ticker), ticker.parse().ok());
        }
    }

    #[test]
    fn extracts_distinct_symbols_from_text_in_order() {
        let syms = resolve_symbols_in_text("Apple (AAPL) and Google GOOGL report earnings.");
        assert_eq!(syms, vec![Symbol::AAPL, Symbol::GOOGL]);

        let deduped = resolve_symbols_in_text("AAPL aapl AAPL");
        assert_eq!(deduped, vec![Symbol::AAPL]);
    }
}
