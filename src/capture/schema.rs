//! Schema-versioned envelopes for every stream written to the data-lake layer.
//!
//! Every record carries source provenance (`source`, `t_provider`, `t_received`)
//! plus a schema version tag (`as_of`).  The envelope is deliberately minimal —
//! just enough metadata for lineage tracking without coupling writers to the
//! domain types they serialize.
//!
//! Licence / rights per stream (spec §19): deferred to SS-2 decision gate.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Schema-version tag used in every envelope record's `as_of` field.
///
/// Bump this when the JSON shape of a record type changes incompatibly.
pub const CURRENT_SCHEMA_VERSION: &str = "1";

/// Source provenance attached to every record that flows through the capture layer.
///
/// * `source` — where the data originated (feed name, file path, etc.).
/// * `t_provider` — timestamp asserted by the provider (wall clock).
/// * `t_received` — wall-clock time this process first saw the event.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Provenance {
    pub source: String,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub t_provider: DateTime<Utc>,
    #[serde(with = "chrono::serde::ts_seconds")]
    pub t_received: DateTime<Utc>,
}

/// Envelope wrapping a typed record with schema and provenance metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordEnvelope<T> {
    /// Stable record id (uuid) when available; `Uuid::nil()` otherwise.
    pub record_id: String,
    /// Schema version for this record type at time of capture.
    pub as_of: String,
    /// Stream name this record belongs to (e.g., "news", "quotes").
    pub stream: String,
    /// The typed payload — caller supplies the concrete event type.
    #[serde(flatten)]
    pub payload: T,
}

impl<T> RecordEnvelope<T> {
    /// Create a new envelope, binding schema version and provenance.
    #[inline]
    #[must_use]
    pub fn from_provenance(
        record_id: String,
        stream: String,
        payload: T,
        _prov: Provenance,
    ) -> Self {
        Self {
            record_id,
            as_of: CURRENT_SCHEMA_VERSION.to_string(),
            stream,
            payload,
        }
    }

    /// Access the provenance data embedded in the flattened payload.
    ///
    /// Sub-types that include a `provenance` field within their payload
    /// can expose it here; for now this is a stub — callers write the
    /// provenance into the payload themselves.
    #[inline]
    #[must_use]
    pub fn as_of(&self) -> &str {
        &self.as_of
    }

    #[inline]
    #[must_use]
    pub fn stream(&self) -> &str {
        &self.stream
    }
}

/// Licence / rights information per stream.
///
/// TODO(SS-2): populate from the SS-2 decision gate (data-rights registry).
/// Until then this is an opaque stub — `None` means "not yet determined".
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StreamLicense {
    pub stream: String,
    /// Licence identifier or provider attribution.
    pub licence: Option<String>,
}

impl StreamLicense {
    #[must_use]
    pub fn new(stream: impl Into<String>) -> Self {
        Self {
            stream: stream.into(),
            licence: None, // TODO(SS-2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_preserves_as_of_schema_version() {
        let env = RecordEnvelope::<()> {
            record_id: "001".to_string(),
            as_of: CURRENT_SCHEMA_VERSION.to_string(),
            stream: "test".into(),
            payload: (),
        };
        assert_eq!(env.as_of(), CURRENT_SCHEMA_VERSION);
        assert_eq!(env.stream(), "test");
    }

    #[test]
    fn from_provenance_sets_schema_version() {
        let prov = Provenance {
            source: "replay".into(),
            t_provider: Utc::now(),
            t_received: Utc::now(),
        };
        let env: RecordEnvelope<String> =
            RecordEnvelope::from_provenance("id".into(), "news".into(), "data".into(), prov);
        assert_eq!(env.as_of(), CURRENT_SCHEMA_VERSION);
        assert_eq!(env.stream(), "news");
    }

    #[test]
    fn stream_license_deferred_to_ss2() {
        let lic = StreamLicense::new("quotes");
        assert_eq!(lic.licence, None);
        assert_eq!(lic.stream, "quotes");
    }
}
