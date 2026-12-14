//! Instrument reference cache (spec §11, §19).
//!
//! Static knowledge about a ticker — its display name and exchange — is loaded
//! once at startup and never changes during a session. Keeping it behind one
//! lock means the hot path reads it with a shared (read) guard only.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::config::InstrumentConfig;
use crate::model::Symbol;

/// One row of `config/instruments.toml`.
#[derive(Clone, Debug, PartialEq)]
pub struct InstrumentInfo {
    pub symbol: Symbol,
    pub name: String,
    pub exchange: String,
    pub currency: String,
}

/// Read-mostly cache of instrument reference data.
#[derive(Debug, Default)]
pub struct InstrumentCache {
    by_symbol: RwLock<HashMap<Symbol, InstrumentInfo>>,
}

impl InstrumentCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Populate the cache from the `[[instruments]]` tables in
    /// `config/instruments.toml`. Returns how many rows were stored.
    ///
    /// Unknown tickers are skipped with a warning rather than aborting startup:
    /// one bad row must not take the whole feed down.
    pub fn load(&self, instruments: &[InstrumentConfig]) -> usize {
        let mut map = self.by_symbol.write().expect("instrument cache poisoned");
        let mut loaded = 0;
        for cfg in instruments {
            match cfg.symbol.parse::<Symbol>() {
                Ok(symbol) => {
                    map.insert(
                        symbol,
                        InstrumentInfo {
                            symbol,
                            name: cfg.name.clone(),
                            exchange: cfg.exchange.clone(),
                            currency: cfg.currency.clone(),
                        },
                    );
                    loaded += 1;
                }
                Err(err) => {
                    tracing::warn!(symbol = %cfg.symbol, %err, "skipping unknown instrument")
                }
            }
        }
        loaded
    }

    pub fn get(&self, symbol: Symbol) -> Option<InstrumentInfo> {
        self.by_symbol
            .read()
            .expect("instrument cache poisoned")
            .get(&symbol)
            .cloned()
    }

    pub fn len(&self) -> usize {
        self.by_symbol
            .read()
            .expect("instrument cache poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Symbols in insertion order, so startup logs are stable.
    pub fn symbols(&self) -> Vec<Symbol> {
        let mut syms: Vec<Symbol> = self
            .by_symbol
            .read()
            .expect("instrument cache poisoned")
            .keys()
            .copied()
            .collect();
        syms.sort_by_key(|s| s.as_str());
        syms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(symbol: &str) -> InstrumentConfig {
        InstrumentConfig {
            symbol: symbol.into(),
            name: format!("{symbol} Inc."),
            exchange: "XCSE".into(),
            currency: "DKK".into(),
            isin: None,
            source: Some("test".into()),
            as_of: Some("2026-01-05T00:00:00Z".into()),
            allow: true,
            exclusion_reason: None,
            min_price: 0.0,
            min_avg_daily_volume: 0.0,
            tick_size: None,
            lot_size: None,
            instrument_type: crate::model::instrument::InstrumentType::Equity,
            calendar_id: None,
            aliases: vec![],
            corporate_action: crate::model::instrument::CorporateActionState::None,
        }
    }

    #[test]
    fn loads_configured_instruments_and_skips_unknown_tickers() {
        let cache = InstrumentCache::new();
        assert!(cache.is_empty());

        let loaded = cache.load(&[row("NOVO-B"), row("DSV"), row("NOTATICKER")]);
        assert_eq!(loaded, 2);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.symbols(), vec![Symbol("DSV"), Symbol("NOVO-B")]);

        let info = cache.get(Symbol("NOVO-B")).expect("AAPL must be cached");
        assert_eq!(info.name, "NOVO-B Inc.");
        assert_eq!(info.currency, "DKK");
        assert!(cache.get(Symbol("ORSTED")).is_none());
    }
}
