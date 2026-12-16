//! The model registry (addendum 2 section 2.8, story SS-32 / L8).
//!
//! Every trained head gets a registry entry naming everything that produced it.
//! A model whose provenance cannot be recovered is a model nobody can debug.

use serde::{Deserialize, Serialize};

/// Everything that identifies one trained model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelVersion {
    pub name: String,
    pub version: String,
}

/// A registry entry: the model and everything about the run that made it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub model: ModelVersion,
    pub base_model: String,
    pub lora_rank: u32,
    pub head: String,
    pub tokenizer: String,
    pub prompt_template: String,
    pub briefing_schema: String,
    pub briefing_set: String,
    pub dataset_snapshot: String,
    pub config: String,
}

/// The registry: a versioned list of entries.
#[derive(Debug, Default)]
pub struct ModelRegistry {
    entries: Vec<RegistryEntry>,
}

/// Why a registry operation failed.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum RegistryError {
    #[error("model {name} version {version} is already registered")]
    Duplicate { name: String, version: String },
    #[error("model {name} has no version")]
    MissingVersion { name: String },
}

impl ModelRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, entry: RegistryEntry) -> Result<(), RegistryError> {
        if entry.model.version.trim().is_empty() {
            return Err(RegistryError::MissingVersion {
                name: entry.model.name.clone(),
            });
        }
        if self.entries.iter().any(|e| e.model == entry.model) {
            return Err(RegistryError::Duplicate {
                name: entry.model.name.clone(),
                version: entry.model.version.clone(),
            });
        }
        self.entries.push(entry);
        Ok(())
    }

    #[must_use]
    pub fn entries(&self) -> &[RegistryEntry] {
        &self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, version: &str) -> RegistryEntry {
        RegistryEntry {
            model: ModelVersion {
                name: name.to_string(),
                version: version.to_string(),
            },
            base_model: "test-base".to_string(),
            lora_rank: 8,
            head: "ridge".to_string(),
            tokenizer: "test-tok".to_string(),
            prompt_template: "v1".to_string(),
            briefing_schema: "1".to_string(),
            briefing_set: "set-1".to_string(),
            dataset_snapshot: "snap-1".to_string(),
            config: "seed-42".to_string(),
        }
    }

    #[test]
    fn an_entry_registers_and_is_listed() {
        let mut reg = ModelRegistry::new();
        reg.register(entry("scorer", "1.0.0")).expect("register");
        assert_eq!(reg.entries().len(), 1);
    }

    #[test]
    fn a_version_is_required() {
        let mut reg = ModelRegistry::new();
        let err = reg.register(entry("scorer", "  ")).expect_err("no version");
        assert!(
            matches!(err, RegistryError::MissingVersion { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn a_duplicate_version_is_refused() {
        let mut reg = ModelRegistry::new();
        reg.register(entry("scorer", "1.0.0")).expect("first");
        let err = reg.register(entry("scorer", "1.0.0")).expect_err("dupe");
        assert!(
            matches!(err, RegistryError::Duplicate { .. }),
            "got {err:?}"
        );
    }
}
