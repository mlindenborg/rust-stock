//! Document source registry (story SS-65 / D2).
//!
//! Nothing can be stored or displayed until we know which document sources
//! exist and what their terms allow. This module is that registry: it answers
//! "is this source approved, for this use" with a recorded verdict rather than
//! an assumption, and it fails closed on anything it cannot answer.
//!
//! ## Why terms are a verdict, not a boolean
//!
//! A source is rarely usable for everything. A feed we may read, store and
//! quote from may not be usable for model training, and a paid API may be
//! usable for display but not for training. A single allowed flag would force
//! either the weakest source or a lie, so each use is recorded separately and
//! the refusal names the use that was refused.
//!
//! ## Why startup refuses rather than warns
//!
//! An unapproved source that starts anyway is an archive full of documents we
//! may not hold, discovered months later. The refusal is the point: it is
//! cheap at startup and expensive afterwards.
pub mod registry;
pub mod terms;
pub mod validation;

pub use registry::{SourceCoverage, SourceRegistry};
pub use terms::{AccessMethod, SourceConfig, TermsVerdict, Usage};
pub use validation::{SourceValidationError, permit, validate_source};
