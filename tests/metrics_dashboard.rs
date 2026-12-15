//! The Grafana dashboard must reference metrics that actually exist.
//!
//! A dashboard is the artefact a reviewer opens first. One that queries a metric
//! this build does not emit shows an empty panel, and the reviewer cannot tell
//! that from "the engine is idle". This test makes the two distinguishable.

use std::path::Path;

#[test]
fn every_dashboard_panel_queries_a_metric_that_exists() {
    let path = Path::new("grafana/metrics-dashboard.json");
    let text = std::fs::read_to_string(path).expect("the committed dashboard must exist");
    let dashboard: serde_json::Value =
        serde_json::from_str(&text).expect("the dashboard must be valid JSON");

    let panels = dashboard
        .get("panels")
        .and_then(|p| p.as_array())
        .expect("a dashboard has panels");

    let names: Vec<String> = rust_news_trading_poc::telemetry::METRIC_NAMES
        .iter()
        .map(|s| (*s).to_string())
        .collect();

    let mut checked = 0;
    for panel in panels {
        let targets = panel
            .get("targets")
            .and_then(|t| t.as_array())
            .expect("a panel has targets");
        for target in targets {
            let expr = target
                .get("expr")
                .and_then(|e| e.as_str())
                .expect("a target has a PromQL expression");
            // The metric name is everything before a label selector or a
            // function suffix like `_count`.
            let metric = expr
                .split(|c| c == '{' || c == '[')
                .next()
                .unwrap_or(expr)
                .trim()
                .to_string();
            let metric = metric
                .strip_suffix("_count")
                .unwrap_or(&metric)
                .to_string();

            assert!(
                names.contains(&metric),
                "panel '{}' queries '{expr}', which resolves to '{metric}' — \
                 no metric by that name is emitted",
                panel
                    .get("title")
                    .and_then(|t| t.as_str())
                    .unwrap_or("(untitled)")
            );
            checked += 1;
        }
    }

    assert!(
        checked >= 8,
        "the dashboard should cover the spec §9 latency set, \
         but only {checked} expressions were checked"
    );
}

/// The dashboard must not offer a write action.
///
/// The only write in the whole system is the sandbox injector (W4). A dashboard
/// panel that could POST would be a second, unguarded one.
#[test]
fn the_dashboard_has_no_write_action() {
    let text = std::fs::read_to_string(Path::new("grafana/metrics-dashboard.json"))
        .expect("the committed dashboard must exist");
    let lower = text.to_lowercase();
    for forbidden in ["\"method\": \"post\"", "\"method\": \"put\"", "fetch("] {
        assert!(
            !lower.contains(forbidden),
            "the dashboard must be read-only, but contains {forbidden}"
        );
    }
}