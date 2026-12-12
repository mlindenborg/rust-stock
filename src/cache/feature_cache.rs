//! Precomputed feature cache (spec §11, §19).
//!
//! Holds the overnight engine's output: immutable, point-in-time snapshots per
//! ticker. The live path only ever *reads* these, which is what guarantees no
//! look-ahead bias: a record is published once, stamped with the `as_of` time it
//! describes, and never mutated afterwards.

use std::collections::HashMap;
use std::sync::RwLock;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::Symbol;

/// One immutable snapshot produced by the overnight pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FeatureRecord {
    pub symbol: Symbol,
    /// The instant the record describes (point-in-time key).
    pub as_of: DateTime<Utc>,
    /// When it was computed — used for freshness, never for trading.
    pub computed_at: DateTime<Utc>,
    pub features: Vec<(String, f64)>,
}

impl FeatureRecord {
    #[must_use]
    pub fn get(&self, key: &str) -> Option<f64> {
        self.features
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| *v)
    }

    /// Age of the record in seconds, as of `now`.
    #[must_use]
    pub fn age_secs(&self, now: &DateTime<Utc>) -> f64 {
        (*now - self.computed_at).num_seconds() as f64
    }
}

/// Read-mostly cache of feature snapshots.
#[derive(Debug, Default)]
pub struct FeatureCache {
    records: RwLock<HashMap<Symbol, FeatureRecord>>,
}

impl FeatureCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Publish a snapshot, replacing any older one for the symbol.
    pub fn publish(&self, record: FeatureRecord) {
        self.records
            .write()
            .expect("feature cache poisoned")
            .insert(record.symbol, record);
    }

    pub fn get(&self, symbol: Symbol) -> Option<FeatureRecord> {
        self.records
            .read()
            .expect("feature cache poisoned")
            .get(&symbol)
            .cloned()
    }

    /// Fetch only if the record is not older than `max_age_secs`.
    #[must_use]
    pub fn get_if_fresh(
        &self,
        symbol: Symbol,
        now: &DateTime<Utc>,
        max_age_secs: u64,
    ) -> Option<FeatureRecord> {
        let record = self.get(symbol)?;
        if record.age_secs(now) > max_age_secs as f64 {
            return None;
        }
        Some(record)
    }

    pub fn len(&self) -> usize {
        self.records.read().expect("feature cache poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Symbol;

    fn record(symbol: Symbol, feat: (&str, f64)) -> FeatureRecord {
        FeatureRecord {
            symbol,
            as_of: Utc::now(),
            computed_at: Utc::now(),
            features: vec![(feat.0.to_string(), feat.1)],
        }
    }

    #[test]
    fn publishes_and_reads_snapshots() {
        let cache = FeatureCache::new();
        assert!(cache.is_empty());
        cache.publish(record(Symbol::AAPL, ("pe_ratio", 28.5)));

        let fetched = cache.get(Symbol::AAPL).expect("record must be present");
        assert_eq!(fetched.get("pe_ratio"), Some(28.5));
        assert_eq!(fetched.get("missing"), None);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn republishing_replaces_the_previous_snapshot() {
        let cache = FeatureCache::new();
        cache.publish(record(Symbol::AAPL, ("pe_ratio", 28.5)));
        cache.publish(record(Symbol::AAPL, ("pe_ratio", 31.0)));
        assert_eq!(cache.get(Symbol::AAPL).unwrap().get("pe_ratio"), Some(31.0));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn stale_records_are_not_returned() {
        let cache = FeatureCache::new();
        let mut stale = record(Symbol::MSFT, ("beta", 1.1));
        stale.computed_at = Utc::now() - chrono::Duration::hours(48);
        cache.publish(stale);

        let now = Utc::now();
        assert!(cache.get_if_fresh(Symbol::MSFT, &now, 3_600).is_none());
        assert!(cache.get_if_fresh(Symbol::MSFT, &now, 172_800).is_some());
    }
}
