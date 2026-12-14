//! The briefing store: a lock-free snapshot the scoring path reads
//! (addendum 2 §2.7, story SS-27 / ticket L3).
//!
//! The requirement is one sentence long: *a refresh must never block or slow
//! scoring*. That rules out a `RwLock` the writer takes for the duration of a
//! rebuild, because a reader of the hot tier would wait behind a rebuild that
//! reads bars and outcomes from disk.
//!
//! So the store is an [`arc_swap::ArcSwap`] over one immutable
//! `Arc<BriefingSet>`. A reader does `store.load()` — an atomic load — and gets
//! its own `Arc` handle; the writer builds a whole new set off to the side and
//! swaps it in with a single atomic store. There is no moment where a reader
//! sees a half-built set, and no lock that a rebuild can hold.
//!
//! This is also why [`BriefingStore::load`] returns an `Arc<CompanyBriefing>`:
//! a scorer holding that handle keeps reading a consistent briefing even after
//! a refresh has replaced it, which is exactly what "the version that existed
//! at T" means for the instrument that was mid-decision.

use std::collections::BTreeMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};

use super::build::{InstrumentHistory, compute_facts, compute_reaction_stats, filter_history};
use super::contracts::{BriefingError, BriefingProvenance, BriefingText, CompanyBriefing};
use super::history::HistorySource;
use crate::model::instrument::InstrumentId;

/// One immutable generation of briefings.
///
/// A `BTreeMap` rather than a `HashMap` so that iterating briefings — for a
/// startup report or a refresh diff — is in a stable order and a golden-file
/// comparison does not depend on hash seeds.
pub type BriefingSet = BTreeMap<InstrumentId, Arc<CompanyBriefing>>;

/// Error raised while building or publishing a generation.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum BriefingStoreError {
    #[error("briefing is itself invalid: {0}")]
    Invalid(#[from] BriefingError),

    #[error("no instrument produced a usable briefing")]
    EmptyGeneration,

    #[error("briefing provenance is empty for {instrument}")]
    MissingProvenance { instrument: String },
}

/// The store the scoring path reads.
#[derive(Debug, Default)]
pub struct BriefingStore {
    inner: ArcSwap<BriefingSet>,
}

impl BriefingStore {
    /// An empty store. A scoring read against it yields nothing, which the
    /// caller must treat as "no briefing" and fail closed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Load a pre-built generation.
    ///
    /// Used at startup, where the first generation is built before the engine
    /// is allowed to run: a POC that cannot produce one briefing must refuse to
    /// start rather than trade against an empty set.
    pub fn load(&self, set: BriefingSet) {
        self.inner.store(Arc::new(set));
    }

    /// Publish a newly built generation, replacing the current one atomically.
    ///
    /// Returns the number of briefings in the new generation.
    pub fn swap(&self, set: BriefingSet) -> usize {
        let count = set.len();
        self.inner.store(Arc::new(set));
        count
    }

    /// The current generation, as one `Arc` handle.
    #[must_use]
    pub fn generation(&self) -> Arc<BriefingSet> {
        self.inner.load_full()
    }

    /// One briefing from the current generation.
    ///
    /// `None` when the instrument has no briefing. The scorer turns that into
    /// NO-BUY: an unscored event is not an unscorable event.
    #[must_use]
    pub fn get(&self, id: &InstrumentId) -> Option<Arc<CompanyBriefing>> {
        self.inner.load().get(id).map(Arc::clone)
    }

    /// How many briefings the current generation holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.load().len()
    }

    /// Whether the store is empty. A store that is empty is not "ready".
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inner.load().is_empty()
    }

    /// Identities in the current generation, in a stable order.
    #[must_use]
    pub fn ids(&self) -> Vec<InstrumentId> {
        self.inner.load().keys().cloned().collect()
    }
}

/// Builds one generation for a set of instruments.
///
/// This is the slow, async, I/O-bound half: it reads history, computes the
/// statistics, and validates every briefing. It never touches the store, so a
/// caller can build a generation, inspect it, and only then publish it — which
/// is what makes a refresh that fails *validation* a no-op rather than a
/// corrupted snapshot.
pub async fn build_generation<H: HistorySource + ?Sized>(
    history: &H,
    instruments: &[InstrumentId],
    as_of: DateTime<Utc>,
    provenance: &BriefingProvenance,
    text: &BriefingText,
) -> Result<BriefingSet, BriefingStoreError> {
    let mut set = BriefingSet::new();

    for id in instruments {
        let bars = history.bars(id).await;
        let quotes = history.quotes(id).await;
        let outcomes = history.outcomes(id).await;
        let meta = history.meta(id).await;

        let filtered = filter_history(&bars, &quotes, &outcomes, as_of);

        let facts = match compute_facts(
            id,
            InstrumentHistory {
                bars: &filtered.bars,
                quotes: &filtered.quotes,
                outcomes: &filtered.outcomes,
                meta: meta.as_ref(),
                fx: super::build::FxToUsd { rate: 6.5 },
            },
            as_of,
        ) {
            Ok(facts) => facts,
            Err(_) => {
                // An instrument with no history is skipped, not defaulted: a
                // briefing that claims zero prices is worse than no briefing.
                tracing::debug!(instrument = %id, "no usable history; skipping briefing");
                continue;
            }
        };

        let briefing = CompanyBriefing {
            isin: None,
            schema_version: super::contracts::SCHEMA_VERSION,
            instrument_id: id.clone(),
            as_of,
            facts,
            reaction_stats: compute_reaction_stats(&filtered.outcomes, as_of),
            text: text.clone(),
            provenance: provenance.clone(),
        };

        // Validation here, not at the swap: a briefing that cannot be used must
        // stop the build in a place where the failure is attributable, instead
        // of being published and discovered by the first scorer that reads it.
        briefing.validate().map_err(BriefingStoreError::Invalid)?;
        briefing
            .check_token_budget()
            .map_err(BriefingStoreError::Invalid)?;

        set.insert(id.clone(), Arc::new(briefing));
    }

    if set.is_empty() {
        return Err(BriefingStoreError::EmptyGeneration);
    }
    Ok(set)
}

/// Why a background refresh failed. Logged, never propagated to the engine:
/// a refresh that fails leaves the previous generation in place.
#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    #[error("building a generation failed: {0}")]
    Build(#[from] BriefingStoreError),
}

/// Rebuild and publish, then report how many briefings the new generation holds.
///
/// A failure is returned to the caller for logging and the store is left
/// untouched — the previous generation stays live. Dropping the last good
/// generation because today's history read failed would take scoring down for
/// an outage that has nothing to do with the data already loaded.
pub async fn refresh_generation<H: HistorySource + ?Sized>(
    store: &BriefingStore,
    history: &H,
    instruments: &[InstrumentId],
    as_of: DateTime<Utc>,
    provenance: &BriefingProvenance,
    text: &BriefingText,
) -> Result<usize, RefreshError> {
    let built = build_generation(history, instruments, as_of, provenance, text).await?;
    Ok(store.swap(built))
}

/// Stable id for a generation, for logs and replay.
///
/// Content-addressed from the identities in the generation, so a replay of the
/// same instrument set reproduces the same id. Not cryptographic and not a
/// integrity check: it exists so a log line can say "scored against generation
/// G" and a replay can name the G it is reproducing.
#[must_use]
pub fn generation_id(store: &BriefingStore) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for id in store.generation().keys() {
        hasher.update(id.to_string().as_bytes());
    }
    let digest = hasher.finalize();
    // Eight hex characters: enough to distinguish generations in a log.
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}
