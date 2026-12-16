//! The toolchain and lint gates, asserted where a test can actually run (SS-47).
//!
//! The ticket's acceptance criteria are about a *clean clone* on two toolchains,
//! which is CI's job — and CI is currently red for an unrelated billing reason,
//! so neither leg can be observed there. That is exactly the gap this file
//! closes: the two properties that would otherwise go unverified while CI is
//! down are asserted against the repo's own committed text, where a test runs.
//!
//! What is proven:
//!
//! 1. `rust-toolchain.toml` pins an **exact version**, not a channel (AC3).
//! 2. `Cargo.toml` keeps `unused_crate_dependencies` at **deny**, so a
//!    dependency nobody uses fails the build rather than accumulating (AC2's
//!    substance — the check whose absence let uncompiled modules pile up).
//!
//! These are deliberately brittle. If someone reverts the pin to `stable` or
//! downgrades the lint to `allow`, these tests fail, which is the point: the
//! failure modes this story exists to prevent are silent.

/// The toolchain pin file, read at compile time from the repo root.
const TOOLCHAIN: &str = include_str!("../rust-toolchain.toml");

/// The Cargo manifest, read the same way.
const MANIFEST: &str = include_str!("../Cargo.toml");

/// AC3: the pin is an exact version, not a channel or a range.
///
/// The original defect was `channel = "stable"`: it accepted any stable, so a
/// fresh clone could fail on a compiler that had moved on, and the pin told a
/// reader nothing about which one produced the green run. A version that cannot
/// move without someone editing this file is the whole of AC3.
#[test]
fn the_toolchain_pin_is_an_exact_version_not_a_channel() {
    let channel = TOOLCHAIN
        .lines()
        .find_map(|line| line.trim().strip_prefix("channel ="))
        .map(|value| value.trim().trim_matches('"'))
        .unwrap_or_else(|| panic!("rust-toolchain.toml has no channel line"));

    for channel_name in ["stable", "beta", "nightly"] {
        assert_ne!(
            channel, channel_name,
            "the pin is a channel, so it accepts any {channel_name}"
        );
    }
    for range_char in ['>', '<', '~', '^', '*'] {
        assert!(
            !channel.contains(range_char),
            "the pin is a range (`{channel}`), so it still moves under the reader"
        );
    }

    // And it is a real `major.minor.patch`, not just "not stable".
    let parts: Vec<&str> = channel.split('.').collect();
    assert_eq!(
        parts.len(),
        3,
        "an exact pin is major.minor.patch, got `{channel}`"
    );
    for part in parts {
        assert!(
            part.parse::<u32>().is_ok(),
            "`{part}` is not a number, so `{channel}` is not a version"
        );
    }
}

/// AC2: `unused_crate_dependencies` stays denied.
///
/// The lint is allow-by-default in rustc, so an `allow` entry here changes
/// nothing while reading like a rule. It has to be `deny` for the build to fail
/// on a dependency nobody uses — which is the check whose absence let a not-
/// compiled `src/replay/` and an uncompiled `sqlite_writer.rs` accumulate
/// unnoticed (audit 2026-12-13).
#[test]
fn unused_crate_dependencies_is_denied() {
    let denied = MANIFEST
        .lines()
        .any(|line| line.trim() == "unused_crate_dependencies = \"deny\"");

    assert!(
        denied,
        "`[lints.rust]` must deny `unused_crate_dependencies`; an `allow` entry \
         is allow-by-default in rustc and therefore changes nothing"
    );
}

/// The pin must be a version the gates were actually run on.
///
/// Not "the latest": asserting currency would make this test fail on every rust
/// release and teach people to ignore it. What it asserts instead is that the
/// version is complete — all three of major, minor and patch present and
/// numeric — and that a bare `1` or `1.100` is not accepted as a pin, since
/// rustup treats a partial version as a channel that can still move.
#[test]
fn the_pinned_version_is_complete() {
    let version = TOOLCHAIN
        .lines()
        .find_map(|line| line.trim().strip_prefix("channel ="))
        .map(|value| value.trim().trim_matches('"'))
        .expect("a channel line exists");

    let parts: Vec<&str> = version.split('.').collect();
    assert_eq!(
        parts.len(),
        3,
        "all three of major.minor.patch must be pinned, got `{version}`"
    );
    for (position, part) in parts.iter().enumerate() {
        assert!(
            part.parse::<u32>().is_ok(),
            "part {position} (`{part}`) is not a number, so `{version}` is not a \
             complete version"
        );
    }

    let major: u32 = parts[0].parse().expect("checked above");
    assert_eq!(major, 1, "this repo targets rustc 1.x, got {major}");
}

/// The toolchain file must declare the components the gates need.
///
/// `rustfmt` and `clippy` are what `cargo fmt --check` and `cargo clippy`
/// run on. If either drops out of the manifest's `components`, a fresh clone
/// gets "component not installed" and the mismatch is invisible until then.
#[test]
fn the_pin_declares_the_components_the_gates_need() {
    for component in ["rustfmt", "clippy"] {
        assert!(
            TOOLCHAIN.contains(&format!("\"{component}\"")),
            "`{component}` is missing from rust-toolchain.toml's components; the \
             gates that need it will fail on a clean clone"
        );
    }
}
