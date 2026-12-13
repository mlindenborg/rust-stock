//! Local caches (spec §11): static instrument reference data and the immutable
//! feature snapshots produced by the overnight pipeline (spec §19).
//!
//! `feature_cache` was removed in the 2026-12-13 codebase audit: nothing read
//! `FeatureCache`/`FeatureRecord`, and the overnight-pipeline story that needs
//! them has not been written. Add it back with its caller, not before.

pub mod instrument_cache;

pub use instrument_cache::{InstrumentCache, InstrumentInfo};
