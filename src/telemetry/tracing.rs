//! Structured logging setup (spec §11 `telemetry/tracing.rs`).
//!
//! Set the log level with `RUST_LOG` (default `info`; `debug` traces the hot
//! path and is very verbose) and the format with `POC_LOG_FORMAT=json`, which
//! ships each event as one JSON object for the log collector.

use tracing_subscriber::EnvFilter;

/// Install the global tracing subscriber.
///
/// Returns `true` if this call installed it, `false` if a subscriber was already
/// present (for instance when a test harness installed one first). The duplicate
/// case is not an error: the second subscriber would be silently ignored anyway.
#[must_use]
pub fn init_tracing() -> bool {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let json = std::env::var("POC_LOG_FORMAT")
        .map(|v| v.eq_ignore_ascii_case("json"))
        .unwrap_or(false);

    let installed = if json {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .json()
                .with_env_filter(filter)
                .finish(),
        )
        .is_ok()
    } else {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt().with_env_filter(filter).finish(),
        )
        .is_ok()
    };

    if installed {
        tracing::debug!("tracing initialised");
    }
    installed
}

/// Whether a subscriber is already installed, i.e. logs are being collected.
#[must_use]
pub fn is_tracing_enabled() -> bool {
    tracing::dispatcher::has_been_set()
}
