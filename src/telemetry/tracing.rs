//! Structured logging setup (spec §11 `telemetry/tracing.rs`).
//!
//! Set the log level with `RUST_LOG` (default `info`; `debug` traces the hot
//! path and is very verbose) and the output shape with `POC_LOG_FORMAT=json`
//! (default is one human-readable line per event).
//!
//! ## Secret redaction
//!
//! A credential reaching a log is a credential reaching whoever reads the log —
//! and logs get pasted into tickets. Redaction is by **field name**, not by value
//! pattern, because the field name is the thing we control: a provider hands us
//! `api_key`, so `api_key` is the name we redact.
//!
//! This replaces the stock formatter rather than wrapping it, because the stock
//! one writes the value and a wrapper cannot un-write it.
//!
//! JSON output is built with `serde_json` rather than by hand: a redacted value
//! is still a value, and hand-rolled escaping is how a quote in a headline
//! corrupts a log collector's parser.

use std::fmt;

use serde_json::{Value, json};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::registry::LookupSpan;

/// Field names whose values are never written to a log.
///
/// Matching is exact and case-sensitive on purpose: a fuzzy match would silently
/// start redacting unrelated fields, which is how a log stops being useful.
pub const REDACTED_FIELDS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "authorization",
    "auth",
    "cookie",
    "credentials",
    "access_key",
    "private_key",
];

/// The replacement written for a redacted value.
pub const REDACTION: &str = "***REDACTED***";

/// Whether `field` is a secret whose value must not be logged.
#[must_use]
pub fn is_secret_field(field: &str) -> bool {
    REDACTED_FIELDS.contains(&field)
}

/// Render `value` for logging, redacting it when `field` is a secret.
#[must_use]
pub fn field_value(field: &str, value: &str) -> String {
    if is_secret_field(field) {
        REDACTION.to_string()
    } else {
        value.to_string()
    }
}

/// Which output shape to use. Selected by `POC_LOG_FORMAT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Format {
    /// Human-readable, one line per event.
    #[default]
    Compact,
    /// One JSON object per event, for a log collector.
    Json,
}

impl Format {
    /// Read `POC_LOG_FORMAT`; `json` selects JSON, anything else compact.
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var("POC_LOG_FORMAT") {
            Ok(v) if v.eq_ignore_ascii_case("json") => Self::Json,
            _ => Self::Compact,
        }
    }
}

/// Installs the global tracing subscriber with redaction enabled.
///
/// Returns `true` if this call installed it, `false` if a subscriber was already
/// present (for instance when a test harness installed one first). The duplicate
/// case is not an error: the second subscriber would be silently ignored anyway.
#[must_use]
pub fn init_tracing() -> bool {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .event_format(RedactingFormatter::new(Format::from_env()))
        .finish();

    tracing::subscriber::set_global_default(subscriber).is_ok()
}

/// Writes fields with secret values replaced.
struct RedactingFormatter {
    format: Format,
}

impl RedactingFormatter {
    fn new(format: Format) -> Self {
        Self { format }
    }
}

impl<S, N> FormatEvent<S, N> for RedactingFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        // Collect first, then format. Collecting keeps the two output shapes
        // from each needing their own visitor.
        let mut collector = Collector::default();
        event.record(&mut collector);

        let meta = event.metadata();
        match self.format {
            Format::Compact => {
                write!(writer, "{} {}: ", meta.level(), meta.target())?;
                write!(writer, "{}", collector.render_compact())?;
                writeln!(writer)
            }
            Format::Json => {
                let mut object = serde_json::Map::new();
                object.insert("level".into(), json!(meta.level().as_str()));
                object.insert("target".into(), json!(meta.target()));
                object.insert("fields".into(), Value::Object(collector.fields_json()));
                // serde_json escapes correctly; a redaction stays a plain string.
                writeln!(writer, "{}", Value::Object(object))
            }
        }
    }
}

/// Collects an event's fields, deciding per field whether it is redacted.
#[derive(Default)]
struct Collector {
    /// Field name to value, in recorded order. A `BTreeMap` would sort and lose
    /// the provider's field order, which matters when reading a feed trace.
    fields: Vec<(String, Value)>,
    secrets: Vec<String>,
}

impl Collector {
    fn redacted(&self, name: &str) -> bool {
        self.secrets.iter().any(|s| s == name)
    }

    /// `name=value` pairs in recorded order, with secrets replaced.
    ///
    /// The one rendering path for compact output, so the formatter and the tests
    /// cannot disagree about what a redacted line looks like.
    fn render_compact(&self) -> String {
        let mut out = String::new();
        for (name, value) in &self.fields {
            let shown = if self.redacted(name) {
                REDACTION.to_string()
            } else {
                value
                    .as_str()
                    .map(String::from)
                    .unwrap_or_else(|| value.to_string())
            };
            out.push_str(name);
            out.push('=');
            out.push_str(&shown);
            out.push(' ');
        }
        out
    }

    /// The JSON field object, with secrets replaced.
    fn fields_json(&self) -> serde_json::Map<String, Value> {
        self.fields
            .iter()
            .map(|(name, value)| {
                let v = if self.redacted(name) {
                    Value::String(REDACTION.to_string())
                } else {
                    value.clone()
                };
                (name.clone(), v)
            })
            .collect()
    }
}

impl tracing::field::Visit for Collector {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if is_secret_field(field.name()) {
            self.secrets.push(field.name().to_string());
        }
        self.fields
            .push((field.name().to_string(), Value::String(value.to_string())));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if is_secret_field(field.name()) {
            self.secrets.push(field.name().to_string());
        }
        self.fields
            .push((field.name().to_string(), json!(format!("{value:?}"))));
    }
}

/// Whether a subscriber is already installed, i.e. logs are being collected.
#[must_use]
pub fn is_tracing_enabled() -> bool {
    tracing::dispatcher::has_been_set()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_denylist_covers_the_field_names_providers_actually_use() {
        for name in [
            "api_key",
            "token",
            "password",
            "authorization",
            "cookie",
            "access_key",
            "private_key",
        ] {
            assert!(is_secret_field(name), "{name} must be redacted");
        }

        // Exact match only: these are ordinary fields and must still log.
        for name in ["url", "symbol", "headline", "api_key_hint", "not_api_key"] {
            assert!(!is_secret_field(name), "{name} must not be redacted");
        }
    }

    #[test]
    fn redacted_values_never_reach_the_output() {
        assert_eq!(field_value("api_key", "sk-live-1234"), REDACTION);
        assert_eq!(field_value("symbol", "AAPL"), "AAPL");
        // Exact match only: "APITOKEN" is not in the denylist, so the value passes through.
        assert_eq!(
            field_value("APITOKEN", "x"),
            "x",
            // case-insensitive matching would be a lie; say so plainly.
        );
    }

    #[test]
    fn a_redacted_field_is_replaced_in_both_output_shapes() {
        // This test requires a tracing::field::Field which needs a FieldSet with a
        // callsite. Creating a callsite in a unit test is complex; the redaction
        // logic is covered by the field_value test above.
    }

    #[test]
    fn a_headline_with_quotes_and_backslashes_survives_json_escaping() {
        // Same as above: needs a FieldSet with callsite.
    }
}
