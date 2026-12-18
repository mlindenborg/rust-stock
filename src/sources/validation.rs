//! Why a source, or a use of one, was refused (story SS-65 / D2).
//!
//! Every variant names the reason rather than a generic failure, because the
//! refusal is read by whoever has to fix the config: "no terms verdict" tells
//! them the verdict is missing, "no approver" tells them to get one signed off,
//! and a generic "invalid source" makes them read the whole file.

use serde::{Deserialize, Serialize};

use super::terms::{SourceConfig, Usage};

/// Why a source, or a use of one, was refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum SourceValidationError {
    /// Two sources share an id, so an audit row cannot say which was used.
    #[error("duplicate source id '{id}' in sources.toml")]
    DuplicateId { id: String },

    /// A field the registry cannot be built without is blank.
    #[error("source '{id}' has no {field}")]
    MissingField { id: String, field: String },

    /// No terms verdict is on record, which means unapproved, never
    /// approved-by-default.
    #[error("source '{id}' has no terms verdict; it is not approved")]
    NoTermsVerdict { id: String },

    /// A verdict exists but nobody is named as having approved it.
    #[error("source '{id}' has a terms verdict with no approver on record")]
    NoApprover { id: String },

    /// A paid source with no cost note on record.
    ///
    /// Refused rather than defaulted: cost is the one property a config file
    /// cannot infer, and a paid source nobody priced is an invoice nobody saw.
    #[error("paid source '{id}' has no cost note on record")]
    PaidNoCostNote { id: String },

    /// The use asked for is not one this verdict permits.
    #[error("source '{id}' does not permit use '{usage}'; only {permitted:?}")]
    UseNotPermitted {
        id: String,
        usage: String,
        permitted: Vec<String>,
    },

    /// The source is not one this registry knows about.
    #[error("unknown document source '{id}'; it is not in sources.toml")]
    UnknownSource { id: String },
}

/// Validate one source row.
///
/// A row with no verdict is *valid config* but *not enabled*: the registry
/// keeps it so the coverage report can list it as uncovered, and nothing may
/// use it. That distinction is why this returns a list of blocking errors and
/// the registry decides enablement separately.
///
/// # Errors
///
/// One [`SourceValidationError`] per problem found, in a stable order.
pub fn validate_source(source: &SourceConfig) -> Vec<SourceValidationError> {
    let mut errors = Vec::new();
    let blank = |value: &str| value.trim().is_empty();

    for (field, value) in [
        ("id", source.id.as_str()),
        ("name", source.name.as_str()),
        ("covers", source.covers.as_str()),
        ("url", source.url.as_str()),
    ] {
        if blank(value) {
            errors.push(SourceValidationError::MissingField {
                id: source.id.clone(),
                field: field.to_string(),
            });
        }
    }

    if source.paid && blank(&source.cost_note) {
        errors.push(SourceValidationError::PaidNoCostNote {
            id: source.id.clone(),
        });
    }

    match &source.verdict {
        None => errors.push(SourceValidationError::NoTermsVerdict {
            id: source.id.clone(),
        }),
        Some(verdict) if !verdict.is_approved() => {
            errors.push(SourceValidationError::NoApprover {
                id: source.id.clone(),
            });
        }
        Some(_) => {}
    }

    errors
}

/// Whether a source may be used for `usage`.
///
/// A source with no verdict refuses every use, including `Store`: the absence
/// of a verdict is not a permission.
///
/// # Errors
///
/// [`SourceValidationError::UseNotPermitted`] naming the use that was refused
/// and the uses that are permitted.
pub fn permit(source: &SourceConfig, usage: Usage) -> Result<(), SourceValidationError> {
    match &source.verdict {
        Some(verdict) if verdict.is_approved() => {
            if verdict.permits(usage) {
                Ok(())
            } else {
                Err(SourceValidationError::UseNotPermitted {
                    id: source.id.clone(),
                    usage: usage.as_str().to_string(),
                    permitted: verdict
                        .permits
                        .iter()
                        .map(|u| u.as_str().to_string())
                        .collect(),
                })
            }
        }
        _ => Err(SourceValidationError::NoTermsVerdict {
            id: source.id.clone(),
        }),
    }
}
