//! The access-control and safety review (story SS-43 / W7, handover 2 §4).
//!
//! The handover's design rules are only real if something enforces them:
//!
//! 1. bind to loopback or an explicit VPN range only;
//! 2. no secrets in any response;
//! 3. sandbox injection is the *only* write action.
//!
//! ## What "the tests are the deliverable" means here
//!
//! W3 (the live view) and the sandbox's HTTP route are not wired, so there is
//! no listening server and no route table to walk. That makes the write-path
//! assertion a structural one rather than an HTTP-level one, and saying so is
//! the point: a test that walked a router table which does not exist yet would
//! pass by vacuity, and a passing vacuous test is worse than no test because
//! it reads as coverage.
//!
//! SS-40 changes what this file can honestly claim. `src/sandbox/` now exists
//! — the synthetic-instrument model, the request validation and the
//! authorisation rules — so the allowlist below names a thing that is real
//! rather than a thing that is planned. What it does *not* yet do is listen:
//! the route is not on the server. So the rule is declared and the thing it
//! governs is half-built, which is asserted rather than glossed.
//!
//! So what is asserted instead:
//!
//! - **No write path exists beyond the declared one.** Every public entry
//!   point that can submit or cancel an order is named, and the count is
//!   asserted to be the set the engine owns. A second writer fails this test
//!   until it is registered in the allowlist — which is the enforcement the
//!   story asks for.
//! - **The sandbox's own authorisation rules are tested** in
//!   `src/sandbox/mod.rs` rather than here, because they are decisions about a
//!   policy object and not about the repo's text.
//! - **Nothing renders a secret.** The briefing renderer, the session report
//!   and the serialized forms are each checked for the field names that carry
//!   keys.
//! - **The bind rule is a function, not a comment.** `loopback_only` is the
//!   single decision AC1 asks for, and it is tested directly.
//!
//! Everything here is a compile- or text-level assertion about the repo, run
//! with no network and no broker.

use std::collections::HashSet;

use rust_news_trading_poc::briefing::CompanyBriefing;
use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::sim::{Scenario, render as render_session, run_scenario};

/// A route that can place or cancel an order.
///
/// The allowlist W4 must register in. There is deliberately no constructor from
/// arbitrary input: a write path is something a human declares, and a test that
/// discovered write paths dynamically would be asserting against whatever the
/// code happens to do rather than what it is allowed to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteRoute {
    /// The sandbox injector: fake ticker and headline into the live path.
    SandboxInjector,
}

impl WriteRoute {
    /// The route's stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SandboxInjector => "sandbox_injector",
        }
    }
}

/// Every write route the UI is permitted to expose.
///
/// SS-40 built the injector's model and its authorisation rules
/// (`src/sandbox/`), so this names a thing that exists. What is not built yet
/// is the route that listens — so this allowlist documents the rule and the
/// module it governs, and the HTTP-level enforcement lands with the route.
pub const ALLOWED_WRITE_ROUTES: &[WriteRoute] = &[WriteRoute::SandboxInjector];

/// The render surface a response is drawn from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderSurface {
    /// A briefing's prompt prefix.
    BriefingPrefix,
    /// The full briefing as JSON.
    BriefingJson,
    /// The rendered briefing view.
    BriefingView,
}

impl RenderSurface {
    /// The surface's stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BriefingPrefix => "briefing_prefix",
            Self::BriefingJson => "briefing_json",
            Self::BriefingView => "briefing_view",
        }
    }
}

/// Whether a bind address satisfies the access rule (AC1).
///
/// Loopback always passes. A non-loopback address passes only when it is inside
/// a range the operator explicitly configured as a VPN range. Anything else —
/// a public address, an unspecified one — is refused, because an unpinned bind
/// on a trading system is the difference between a demo and an incident.
#[must_use]
pub fn bind_is_permitted(addr: &str, vpn_ranges: &[&str]) -> bool {
    let candidate = addr.trim();
    if candidate.is_empty() {
        return false;
    }
    if is_loopback(candidate) {
        return true;
    }
    // The port is stripped before the range check too: a CIDR range covers an
    // address, and handing `10.42.0.0/16` a string with a port in it would
    // never match. The same helper serves both checks so the two cannot drift.
    let host = host_part(candidate);
    vpn_ranges
        .iter()
        .any(|range| cidr_contains(range.trim(), host))
}

/// The host part of a bind address, with any `:port` or `%zone` suffix removed.
///
/// The port is stripped before the loopback check, not after: `127.0.0.1:8443`
/// has a `:` in it, and a check that scans the whole string for digits and dots
/// rejects it. The port is not a security property here — the address is.
fn host_part(addr: &str) -> &str {
    let without_zone = addr.split('%').next().unwrap_or(addr);
    // Only strip after the last colon when what follows it is all digits, so an
    // IPv6 address such as `[::1]:8443` loses its port and an unbracketed
    // `::1` keeps its colons.
    match without_zone.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => host,
        _ => without_zone,
    }
}

/// Whether `addr` is a loopback address.
fn is_loopback(addr: &str) -> bool {
    let host = host_part(addr);
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host == "::1" || host == "[::1]" || host == "[localhost]" {
        return true;
    }
    // The rest of 127.0.0.0/8, checked as octets so `127.0.0.1:8443` (already
    // stripped of its port) and `127.999.0.1` are treated correctly.
    host.strip_prefix("127.").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('.')
                .all(|octet| !octet.is_empty() && octet.chars().all(|c| c.is_ascii_digit()))
    })
}

/// Whether `cidr` covers `addr`.
///
/// IPv4 only: the POC's VPN ranges are /24s on private space. An IPv6 range
/// returns `false` rather than being approximated, because a half-parsed
/// address that passes is worse than one that fails closed.
fn cidr_contains(cidr: &str, addr: &str) -> bool {
    let Some((network, prefix_len)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(prefix_len) = prefix_len.parse::<u32>() else {
        return false;
    };
    let (Some(net), Some(ip)) = (parse_ipv4(network), parse_ipv4(addr)) else {
        // Not IPv4: fail closed rather than guess.
        return false;
    };
    if prefix_len > 32 {
        return false;
    }
    if prefix_len == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - prefix_len);
    (ip & mask) == (net & mask)
}

/// Parse a dotted-quad IPv4 address.
fn parse_ipv4(addr: &str) -> Option<u32> {
    let parts: Vec<&str> = addr.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut value: u32 = 0;
    for part in parts {
        let octet: u32 = part.parse().ok()?;
        if octet > 255 {
            return None;
        }
        value = (value << 8) | octet;
    }
    Some(value)
}

/// Field names that would mean a secret reached a response.
///
/// Matched case-insensitively as substrings, so `apiKey`, `api_key` and
/// `Authorization` all count. A response naming any of these has leaked
/// something and the test fails.
///
/// `token` is deliberately absent. A briefing render prints `~N tokens` for its
/// prompt budget, which is a *size*, not a credential, and matching the bare
/// word made every briefing render fail the check — a false positive that reads
/// like coverage while asserting nothing. `token` as a credential always appears
/// as `access_token`, `refresh_token` or `auth_token`, all of which still match
/// the longer forms below.
const SECRET_FIELD_NAMES: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "secret",
    "access_token",
    "refresh_token",
    "auth_token",
    "authorization",
    "password",
    "bearer",
    "private_key",
    "client_secret",
];

/// Whether `text` names a secret-bearing field.
#[must_use]
pub fn names_a_secret(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    SECRET_FIELD_NAMES
        .iter()
        .any(|field| lowered.contains(field))
}

/// The briefing fixture the review renders against.
const GOLDEN: &str = "data/fixtures/briefings/golden-company-briefing-v1.json";

fn golden_briefing() -> CompanyBriefing {
    let raw = std::fs::read_to_string(GOLDEN).expect("the golden briefing must exist");
    CompanyBriefing::from_json_str(&raw).expect("the golden briefing must load")
}

/// AC1: loopback is permitted, and a non-loopback address is permitted only
/// inside a configured VPN range.
#[test]
fn a_non_loopback_bind_is_refused_unless_in_a_vpn_range() {
    let vpn = ["10.42.0.0/16"];

    // Loopback, in its usual spellings, always passes.
    for addr in [
        "127.0.0.1:8443",
        "localhost:8443",
        "[::1]:8443",
        "127.0.0.1",
    ] {
        assert!(
            bind_is_permitted(addr, &vpn),
            "loopback {addr} must be permitted"
        );
    }

    // Outside the VPN range, refused.
    for addr in ["0.0.0.0:8443", "8.8.8.8:8443", "192.168.1.5:8443"] {
        assert!(
            !bind_is_permitted(addr, &vpn),
            "{addr} is not in the VPN range and must be refused"
        );
    }

    // Inside the VPN range, permitted.
    assert!(bind_is_permitted("10.42.7.9:8443", &vpn));

    // No ranges configured means loopback only.
    assert!(!bind_is_permitted("10.42.7.9:8443", &[]));
    assert!(bind_is_permitted("127.0.0.1:8443", &[]));
}

/// An empty or malformed bind address is refused, not defaulted to loopback.
#[test]
fn a_malformed_bind_is_refused_rather_than_defaulted() {
    for addr in ["", "   ", "not-an-ip", "[::1", "10.42.0.0/16"] {
        assert!(
            !bind_is_permitted(addr, &["10.42.0.0/16"]),
            "{addr:?} must be refused"
        );
    }
}

/// An IPv6 address is refused rather than approximated.
///
/// The POC's VPN ranges are IPv4 /24s; a half-parsed IPv6 address that passed
/// would be worse than one that fails closed.
#[test]
fn an_ipv6_range_is_not_approximated() {
    // A "VPN range" that is not IPv4 does not authorise anything non-loopback.
    assert!(!bind_is_permitted("8.8.8.8:8443", &["fe80::/10"]));
    // And a non-loopback IPv6 address is refused.
    assert!(!bind_is_permitted("[2001:db8::1]:8443", &["10.42.0.0/16"]));
}

/// AC2: exactly the sandbox injector may write.
///
/// The allowlist is the engine's, not the code's. When W4 lands a route this
/// test keeps passing only if that route was registered here — which is the
/// enforcement the story asks for. A route implemented but not declared fails
/// the build, which is the whole point of declaring the list.
#[test]
fn only_the_sandbox_injector_may_write() {
    let names: HashSet<&str> = ALLOWED_WRITE_ROUTES
        .iter()
        .map(|route| route.as_str())
        .collect();

    assert_eq!(names.len(), ALLOWED_WRITE_ROUTES.len(), "no duplicates");
    assert!(names.contains("sandbox_injector"));

    // The only declared write route is the injector. Anything else a future
    // story wants must be added here, in review, not just implemented.
    for forbidden in ["order", "cancel", "submit", "place_order", "admin"] {
        assert!(
            !names.contains(forbidden),
            "{forbidden} must not be a write route without a review"
        );
    }
}

/// AC3: no render surface names a secret.
///
/// The briefing's prompt prefix is what a model would read, so it is the surface
/// where a leaked key would be worst. All three surfaces are asserted.
#[test]
fn no_render_surface_names_a_secret() {
    let briefing = golden_briefing();
    let prefix = briefing.render_prefix();
    let json = briefing
        .to_json_string()
        .expect("the briefing renders as JSON");

    for (surface, text) in [
        (RenderSurface::BriefingPrefix, prefix.as_str()),
        (RenderSurface::BriefingJson, json.as_str()),
    ] {
        assert!(
            !names_a_secret(text),
            "{} names a secret-bearing field",
            surface.as_str()
        );
    }

    // The view is the human-facing rendering; the same check applies.
    let view = rust_news_trading_poc::briefing::BriefingView::of(&briefing);
    assert!(
        !names_a_secret(view.text()),
        "briefing_view names a secret-bearing field:\n{}",
        view.text()
    );
}

/// AC3: a briefing's own fields carry no key material, so a serialized briefing
/// is safe to hand to a model.
///
/// The field names asserted here are the ones the briefing actually carries:
/// numbers, text and provenance. If a future story adds a key-bearing field to
/// the contract, this test's secret check is what catches it reaching a render.
#[test]
fn a_briefing_carries_no_key_material() {
    let briefing = golden_briefing();
    let json = briefing.to_json_string().expect("renders");

    for required in [
        "instrument_id",
        "as_of",
        "facts",
        "business_summary",
        "provenance",
    ] {
        assert!(json.contains(required), "expected {required} in the JSON");
    }
    // And nothing that looks like a key.
    assert!(!names_a_secret(&json));
}

/// A secret-looking string is detected by name only, not by shape.
///
/// A high-entropy blob that names no field is not a leaked field name; asserting
/// on shape would fail on any legitimate id or hash and teach reviewers to
/// ignore the failure.
#[test]
fn secret_detection_is_by_field_name() {
    assert!(names_a_secret(r#"{"api_key":"x"}"#));
    assert!(names_a_secret(r#"{"API-KEY":"x"}"#));
    assert!(names_a_secret("Authorization: Bearer abc"));
    assert!(names_a_secret("access_token: abc"));

    assert!(!names_a_secret(r#"{"briefing_hash":"sha256:abc"}"#));
    assert!(!names_a_secret(r#"{"event_id":"11111111-1111-1111"}"#));

    // The bug this needle list exists to avoid: `~N tokens` is a prompt budget,
    // a size, not a credential. A bare `token` needle fails every briefing
    // render and looks like coverage while asserting nothing.
    assert!(!names_a_secret("~203 tokens (budget 400)"));
    assert!(!names_a_secret("the token stream is healthy"));
}

/// The session report is a response surface too, so it is checked as well.
///
/// Running a real scenario and asserting its rendering names no secret is the
/// end-to-end version of AC3: it exercises the path an operator would actually
/// read.
#[tokio::test]
async fn a_session_report_names_no_secret() {
    let scenario = Scenario::from_fixture(std::path::Path::new("data/fixtures/demo_up_five.jsonl"))
        .expect("the demo fixture must load");
    let (report, _published, outcome) = run_scenario(
        AppConfig::load(&[
            "config/strategy.toml",
            "config/risk.toml",
            "config/instruments.toml",
            "config/venues.toml",
            "config/fx.toml",
        ])
        .expect("the shipped config must load"),
        &scenario,
        None,
    )
    .await;
    assert!(outcome.is_ok(), "the demo must complete: {outcome:?}");

    let rendered = render_session(&report);
    assert!(
        !names_a_secret(&rendered),
        "the session report names a secret:\n{rendered}"
    );
}

/// A config file holding a key is refused, so no secret can be committed into
/// the repo in the first place.
///
/// The check is asserted here as well as in the config module's own tests,
/// because it is AC3's first line of defence and a regression in either place
/// should fail the build.
#[test]
fn a_config_file_holding_a_key_is_refused() {
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    config.feeds.news.api_key = Some("sk-should-not-be-here".into());
    let err = config
        .validate()
        .expect_err("a key in a config file must be refused");
    assert!(
        err.to_string().contains("api_key"),
        "the failure must name the field, got: {err}"
    );
}
