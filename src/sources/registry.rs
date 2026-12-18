//! The registry itself (story SS-65 / D2).
//!
//! Holds every registered source, refuses to build when two share an id, and
//! answers the one question the rest of the system asks it: may this source be
//! used for this, and if not, why.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::terms::{SourceConfig, Usage};
use super::validation::{self, SourceValidationError};

/// What the registry could and could not confirm (AC1).
///
/// Counted rather than asserted because AC1 is a coverage claim: each of the 43
/// instruments maps to at least one source, or is listed as uncovered. A number
/// nobody computes is a number nobody checked.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCoverage {
    /// Instruments in the universe.
    pub instruments: usize,
    /// Instruments with at least one usable source.
    pub covered: usize,
    /// Instruments with no source, and no claim that there should be.
    pub uncovered: usize,
    /// Instruments expected to be covered but not, which is the number AC1
    /// cares about.
    pub gaps: usize,
    /// Registered sources, by id.
    pub sources: usize,
    /// Sources that may be stored, which is the number SS-67 will act on.
    pub storable: usize,
}

impl fmt::Display for SourceCoverage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "sources: {} ({} storable), instruments: {} covered, {} uncovered, {} gaps",
            self.sources, self.storable, self.covered, self.uncovered, self.gaps
        )
    }
}

/// Every registered source, keyed by id.
#[derive(Clone, Debug, Default)]
pub struct SourceRegistry {
    sources: BTreeMap<String, SourceConfig>,
}

impl SourceRegistry {
    /// Build a registry from parsed `[[sources]]` rows.
    ///
    /// A duplicate id aborts the build: an id that names two sources makes
    /// every audit row ambiguous, and ambiguity in the audit trail is worse
    /// than a startup failure.
    ///
    /// # Errors
    ///
    /// [`SourceValidationError::DuplicateId`] for the first repeated id.
    pub fn build(rows: &[SourceConfig]) -> Result<Self, SourceValidationError> {
        let mut sources = BTreeMap::new();
        for row in rows {
            if sources.contains_key(&row.id) {
                return Err(SourceValidationError::DuplicateId { id: row.id.clone() });
            }
            sources.insert(row.id.clone(), row.clone());
        }
        Ok(Self { sources })
    }

    /// Look a source up by id.
    fn get(&self, id: &str) -> Option<&SourceConfig> {
        self.sources.get(id)
    }

    /// Whether a source may be used, and for what.
    ///
    /// # Errors
    ///
    /// [`SourceValidationError::UnknownSource`] when the id is not registered,
    /// otherwise the reason the use was refused.
    pub fn permit(&self, id: &str, usage: Usage) -> Result<(), SourceValidationError> {
        let source = self
            .get(id)
            .ok_or_else(|| SourceValidationError::UnknownSource { id: id.to_string() })?;
        validation::permit(source, usage)
    }

    /// Every blocking problem found across the registry, by id.
    ///
    /// A registry with entries here does not start: the caller decides what to
    /// do about it, but the default is to refuse rather than to warn.
    #[must_use]
    pub fn problems(&self) -> Vec<(String, SourceValidationError)> {
        let mut problems = Vec::new();
        for source in self.sources.values() {
            for error in validation::validate_source(source) {
                problems.push((source.id.clone(), error));
            }
        }
        problems
    }

    /// Coverage of `symbols`, the tickers in the universe.
    ///
    /// A ticker is covered when at least one source may be stored. `expected`
    /// is the set of tickers that must be covered: anything expected and not
    /// covered is a gap, and anything else uncovered is simply not covered
    /// rather than missing.
    #[must_use]
    pub fn coverage(&self, symbols: &[String], expected: &[String]) -> SourceCoverage {
        let storable: Vec<&SourceConfig> = self
            .sources
            .values()
            .filter(|source| validation::permit(source, Usage::Store).is_ok())
            .collect();

        let covered = symbols
            .iter()
            .filter(|symbol| storable.iter().any(|s| s.covers_matches(symbol)))
            .count();
        let gaps = expected
            .iter()
            .filter(|symbol| !storable.iter().any(|s| s.covers_matches(symbol)))
            .count();

        SourceCoverage {
            instruments: symbols.len(),
            covered,
            uncovered: symbols.len() - covered,
            gaps,
            sources: self.sources.len(),
            storable: storable.len(),
        }
    }
}
