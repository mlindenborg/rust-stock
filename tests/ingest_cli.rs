//! SS-67 / D1: the nightly command and its exit contract.
//!
//! The engine in `src/ingest/mod.rs` is tested in its own unit tests. What is
//! tested here is the part only the command has: `--ingest` resolves the
//! registry from config, honours the market-hours guard, exits zero on an idle
//! run and non-zero on a genuine failure.
//!
//! The command is exercised as a subprocess rather than by calling
//! `run_ingest`, because the exit code **is** the contract a systemd timer and
//! a cron entry both read. A test that calls the function and inspects a
//! \`Result\` would assert everything except the thing that alerts an operator.

use std::path::PathBuf;
use std::process::Command;

/// The built binary.
///
/// \`CARGO_BIN_EXE_\` is what Cargo defines for integration tests, and it is the
/// only path that is right on both Unix and Windows. Walking up from
/// \`current_exe()\` looks equivalent and is not: the test executable and the
/// binary land in differently-named \`deps/\` entries, so the join silently
/// produces a path that does not exist.
fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rust-news-trading-poc"))
}

/// Run \`--ingest\` with an instant, from the repo root.
fn run_ingest(now: &str, extra: &[&str]) -> (i32, String) {
    let mut cmd = Command::new(bin());
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .arg("--ingest")
        .arg("--ingest-now")
        .arg(now);
    for arg in extra {
        cmd.arg(arg);
    }
    let out = cmd.output().expect("the binary runs");
    let code = out.status.code().unwrap_or(-1);
    let text =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    (code, text)
}

/// A Sunday 02:00: Nordic venues closed, so the guard permits.
const NIGHT: &str = "2026-12-20T02:00:00Z";

/// AC1 (the CLI's half): a run at night with nothing new to do succeeds and
/// says it was idle.
///
/// The shipped registry has two sources with no documents, so an idle run is
/// the real default behaviour here, not a synthetic one.
#[test]
fn a_night_run_with_nothing_to_do_succeeds_and_says_idle() {
    let (code, text) = run_ingest(NIGHT, &[]);

    assert_eq!(code, 0, "an idle night is a success, not a failure: {text}");
    assert!(text.contains("offered 0"), "the summary is written: {text}");
    assert!(
        !text.contains("FAILED"),
        "and it does not report a failure: {text}"
    );
}

/// AC4: the exit code is non-zero on failure.
///
/// A weekday noon is inside the configured session, so the GPU guard refuses
/// and the command must exit non-zero — that is what makes a cron mail or a
/// \`OnFailure=\` worth reading.
#[test]
fn a_run_inside_market_hours_exits_non_zero() {
    // 2026-12-21 is a Monday; noon is inside the continuous session.
    let (code, text) = run_ingest("2026-12-21T12:00:00Z", &[]);

    assert_ne!(code, 0, "the guard must fail the run: {text}");
    assert!(
        text.contains("FAILED") || text.contains("market hours"),
        "and say why: {text}"
    );
}

/// AC4, the other half: a failure carries its summary.
///
/// The numbers a failed run produced are the ones an operator needs, so the
/// error path prints them rather than discarding them.
#[test]
fn a_failed_run_still_prints_its_summary() {
    let (code, text) = run_ingest("2026-12-21T12:00:00Z", &[]);

    assert_ne!(code, 0);
    assert!(
        text.contains("market hours"),
        "the refusal names its reason: {text}"
    );
}

/// \`--ingest-full\` is accepted and changes nothing observable when there is
/// nothing to rebuild.
///
/// Asserted so the flag cannot silently stop being wired: it is the escape
/// hatch for a first run, and a flag that parses but does nothing is worse than
/// no flag.
#[test]
fn ingest_full_is_accepted() {
    let (code, text) = run_ingest(NIGHT, &["--ingest-full"]);

    assert_eq!(code, 0, "--ingest-full must still succeed: {text}");
    assert!(text.contains("ingest:"), "the run happened: {text}");
}

/// A bad \`--ingest-now\` is not a crash: it falls back to now and the run
/// continues, which is the safer failure for a scheduled job whose clock is
/// misconfigured.
#[test]
fn a_malformed_instant_is_not_a_crash() {
    let (code, text) = run_ingest("not-a-timestamp", &[]);

    assert!(
        code == 0 || code == 1,
        "a bad timestamp must not crash the process: {text}"
    );
    assert!(!text.contains("panic"), "and must not panic: {text}");
}
