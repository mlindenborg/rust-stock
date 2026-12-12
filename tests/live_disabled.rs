//! Live trading is unreachable without explicit arming (SS-4 AC3, spec §10).
//!
//! The behavioural half of this acceptance criterion — that the binary actually
//! refuses to start — is asserted by the `live-disabled` job in
//! `.github/workflows/ci.yml`, which runs the real binary with `--mode live` and
//! no arming variable. These tests cover the parts a CLI job cannot reach cheaply:
//! the default, the override path, and exactly which values count as arming.

use rust_news_trading_poc::config::{CliConfig, parse_arming_flag};
use rust_news_trading_poc::{AppConfig, TradingMode};

#[test]
fn paper_is_the_default_configuration() {
    // No file, no environment variable, no CLI flag: paper.
    assert_eq!(AppConfig::default().trading_mode, TradingMode::Paper);
}

#[test]
fn nothing_but_an_explicit_affirmative_arms_live() {
    for armed in ["1", "true", "yes", " true ", "YES"] {
        assert!(
            parse_arming_flag(Some(armed)),
            "{armed:?} must count as arming"
        );
    }

    // Absent, empty, and every plausible near-miss must NOT arm.
    for unarmed in [
        None,
        Some(""),
        Some(" "),
        Some("0"),
        Some("no"),
        Some("on"),
        Some("armed"),
        Some("POC_ARM_LIVE"),
    ] {
        assert!(
            !parse_arming_flag(unarmed),
            "{unarmed:?} must not count as arming"
        );
    }
}

#[test]
fn only_live_mode_requires_arming_and_the_cli_cannot_confer_it() {
    // Paper never needs arming, which is why every default path stays safe.
    assert!(!TradingMode::Paper.requires_arming());
    // Live always needs it — the flag cannot bypass the gate.
    assert!(TradingMode::Live.requires_arming());

    // The CLI can ask for live mode, but the arming decision stays with the
    // environment variable, which `main` reads separately.
    let cli = CliConfig {
        mode: TradingMode::Live,
        config: vec![],
        symbols: None,
    };
    assert!(cli.mode.requires_arming());
    assert!(!parse_arming_flag(None), "no CLI flag may imply arming");
}
