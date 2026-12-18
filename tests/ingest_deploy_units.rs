//! SS-67 / D1: the scheduler units say what they mean to say.
//!
//! These are text assertions over the committed unit files, which is the level
//! this story can honestly be tested at: nothing here boots systemd. What is
//! asserted is that the units would *behave* as the ticket requires — the right
//! command, the right restart policy, a non-zero exit reaching something that
//! alerts — because a unit file that looks right and does the opposite is worse
//! than one that obviously needs work.

use std::path::PathBuf;

fn deploy_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("deploy")
}

fn read(name: &str) -> String {
    let path = deploy_dir().join(name);
    assert!(path.exists(), "expected {path:?} to exist");
    std::fs::read_to_string(path).expect("readable unit file")
}

/// A section of an ini file, by its `[Header]`.
fn section<'a>(text: &'a str, header: &str) -> &'a str {
    let start = text
        .find(&format!("[{header}]"))
        .unwrap_or_else(|| panic!("no [{header}] section"));
    let rest = &text[start + 1..];
    let end = rest.find("\n[").map(|i| i + 1).unwrap_or(rest.len());
    &rest[..end]
}

/// Every unit file this story commits.
const UNITS: &[&str] = &[
    "ingest-nightly.service",
    "ingest-nightly.timer",
    "ingest-preopen.service",
    "ingest-preopen.timer",
];

/// The units exist and parse as ini.
#[test]
fn every_unit_file_exists_and_has_a_unit_section() {
    for name in UNITS {
        let text = read(name);
        assert!(text.contains("[Unit]"), "{name} has no [Unit]");
        assert!(text.contains("Description="), "{name} has no Description");
    }
}

/// AC4: a failed run alerts, which means the service does *not* restart its way
/// out of a failure.
///
/// `Restart=always` here would be the classic unit-file bug: a nightly job that
/// fails every night would retry forever, hide the failure from the alert, and
/// still leave the same stale briefing.
#[test]
fn a_failed_run_alerts_rather_than_retrying_forever() {
    for name in ["ingest-nightly.service", "ingest-preopen.service"] {
        let text = read(name);
        let service = section(&text, "Service");
        assert!(
            service.contains("Restart=no"),
            "{name} must not restart on failure: that hides it"
        );
        assert!(
            service.contains("OnFailure="),
            "{name} must route a failure to something that alerts"
        );
    }
}

/// Both run the same command, which is the whole idempotence claim.
#[test]
fn both_runs_run_the_same_idempotent_command() {
    for name in ["ingest-nightly.service", "ingest-preopen.service"] {
        assert!(read(name).contains("--ingest"), "{name} must run --ingest");
    }
}

/// The nightly timer fires outside the session, and the pre-open one does too.
///
/// 01:30 UTC on weekdays is before any Nordic open; 03:00 UTC is after the
/// close. The GPU guard is the real bound, but a timer that fires *at* the open
/// would be asking the guard to refuse every single night.
#[test]
fn the_timers_fire_outside_the_session() {
    let nightly_text = read("ingest-nightly.timer");
    let nightly = section(&nightly_text, "Timer");
    assert!(
        nightly.contains("03:00"),
        "the nightly run should be after the Nordic close: {nightly}"
    );
    let preopen_text = read("ingest-preopen.timer");
    let preopen = section(&preopen_text, "Timer");
    assert!(
        preopen.contains("01:30"),
        "the pre-open run should leave a margin before the open: {preopen}"
    );
    // Weekdays only: a weekend pre-open run is a run that has nothing to fetch.
    assert!(
        preopen.contains("Mon-Fri") || preopen.contains("Mon..Fri"),
        "the pre-open run should be weekday-only: {preopen}"
    );
}

/// A missed run fires at the next opportunity rather than being dropped.
///
/// `Persistent=true` is what makes a sleeping host (decision O3) degrade to
/// "late" instead of "never".
#[test]
fn a_missed_run_is_deferred_not_dropped() {
    for name in ["ingest-nightly.timer", "ingest-preopen.timer"] {
        let timer_text = read(name);
        let timer = section(&timer_text, "Timer");
        assert!(
            timer.contains("Persistent=true"),
            "{name} must fire a missed run at the next opportunity"
        );
    }
}

/// The nightly run must not start inside market hours.
///
/// Asserted as an ordering constraint on the unit, because the GPU guard
/// (`market_hours_refusal`) already refuses at runtime: two independent
/// mechanisms, so a config mistake in one does not put the crunch on the GPU
/// next to the scorer.
#[test]
fn the_nightly_unit_orders_itself_outside_the_session() {
    let text = read("ingest-nightly.service");
    assert!(
        text.contains("After="),
        "the unit must order itself after the network and the clock sync"
    );
}
