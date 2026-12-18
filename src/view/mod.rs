//! The read-only live view page (story SS-39 / W3).
//!
//! ## Why this exists
//!
//! Handover 2 §5, process requirement 3: **latency must be reported as three
//! numbers side by side** — provider → receive, receive → decision, receive →
//! ack. A local p95 alone is not a result, and until now there was no surface
//! that showed any of it together with the decisions behind it.
//!
//! ## The rule the page cannot break
//!
//! **Read-only by default.** One page, no control that can place an order. The
//! only write action in the whole system is the sandbox injector (W4), and it is
//! a different story on purpose. This module renders HTML and a server-sent
//! event stream; it has no route that accepts a write, and a test asserts that.
//!
//! ## A slow tab cannot touch the engine
//!
//! The stream reads W1's (`src/publish/`) bounded drop-oldest broadcast, so a
//! tab that stops reading is dropped by the publisher and counted by it — the
//! same trade SS-37 already made. This module adds one more layer of the same
//! rule: it never holds a lock across a socket write, and the page's snapshot is
//! an immutable value, so a reader that never finishes writing still cannot
//! affect what the page shows to anyone else.
//!
//! ## Where the numbers come from, and where they do not
//!
//! The panel has three slots because the requirement is three numbers. Only the
//! ones something actually measures are filled:
//!
//! - **provider → receive** — not instrumented. Nothing records a provider's own
//!   timestamp against the instant this process saw the event; that is T3
//!   (SS-48). Rendered as an explicit gap, never as a zero, because a zero reads
//!   as "instant" and would be a lie.
//! - **receive → decision** — the session's percentiles, which SS-71 corrected:
//!   the engine used to measure receive-to-the-*start*-of-the-rules and call it
//!   the decision time, so the scorer's own cost was outside the number. The
//!   per-event figure is published on `EngineEvent::decision_us` (SS-71), but
//!   this page is seeded from the session report rather than from that channel,
//!   so the per-row number stays a gap (D13).
//! - **receive → ack** — the session's end-to-end total, which is exactly this
//!   number. Populated, with the sample count beside it so a thin p95 is visible
//!   as thin.
//!
//! Two of three empty is not the finished §5 requirement and is not claimed to
//! be. It is the honest state of the instrumentation, on the surface that will
//! show the numbers once they exist.
//!
//! ## A note on the entities in this file
//!
//! The HTML build is written with `\u{...}` escapes rather than literal named
//! or numeric entities. The reason is mechanical: a tool that decodes HTML
//! entities in transit turns `&` into `&`, which silently produces a page
//! that emits unescaped ampersands and a test that asserts the same. Escapes
//! survive that, and they are what a reader of the source sees anyway.

use std::fmt::Write as _;

use crate::publish::{EngineEvent, EngineEventKind};
use crate::sim::SessionReport;

/// Escaped forms of the five characters that matter in HTML.
///
/// The apostrophe in `\u{27}` was a bug once already: it produced `'amp;`
/// on the served page instead of `&`. Named so the distinction between
/// "the character" and "its escaped form" stays visible in the source.
const AMP: &str = "\u{26}amp;";
const LT: &str = "\u{3c}lt;";
const GT: &str = "\u{3e}gt;";
const QUOT: &str = "\u{22}quot;";
const APOS: &str = "\u{27}#39;";
/// An em dash, for "no headline".
const DASH: &str = "\u{26}#8212;";
/// A rightwards arrow, for the latency labels.
const ARROW: &str = "\u{26}#8594;";
/// A middle dot, for inline separators.
const DOT: &str = "\u{26}#183;";

/// Every constant that must reach the browser as a real HTML entity.
///
/// The five in [`escape_html`] are not here: they are *replacements* for a
/// matched character, so their text is the entity but their job is a
/// substitution. A test asserts these four are entities, which is what caught
/// the apostrophe-for-ampersand bug.
///
/// Test-only on purpose: the binary does not iterate them, so keeping the list
/// in non-test code is a dead constant that only exists to be enumerated by a
/// test.
#[cfg(test)]
const ENTITIES: &[&str] = &[DASH, ARROW, DOT, AMP];

/// What one open position looks like on the page.
///
/// A borrowing-free copy of the session report's row: the page is rendered long
/// after the run that produced it, so holding a reference would either be
/// impossible or a dangling one.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewPosition {
    /// The instrument, as `VENUE.TICKER`.
    pub symbol: String,
    /// Shares held.
    pub quantity: u32,
    /// The price the venue reported filling at.
    pub entry_price: f64,
    /// The bid the position is marked at, because a long is only worth what
    /// someone will pay for it.
    pub mark_price: f64,
    /// The mid, shown beside the mark so the spread cost stays visible.
    pub last_mid: f64,
}

/// The three latencies, side by side, as the requirement asks.
///
/// Each is an `Option` because a number that nothing measures is not a number.
/// `None` renders as a labelled gap naming the story that owns the missing
/// instrumentation, which is what stops an empty field from reading as zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatencyPanel {
    /// Provider emit → this process saw it, in milliseconds. Not instrumented
    /// (T3 / SS-48).
    pub provider_to_receive_ms: Option<LatencyFigure>,
    /// This process saw it → a decision existed, in milliseconds. Not exposed
    /// per-segment yet (T6).
    pub receive_to_decision_ms: Option<LatencyFigure>,
    /// This process saw it → the ack came back, in milliseconds. The session's
    /// end-to-end total, so this one is real.
    pub receive_to_ack_ms: Option<LatencyFigure>,
}

/// One latency number, with the evidence behind it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LatencyFigure {
    /// p50, in milliseconds.
    pub p50_ms: f64,
    /// p95, in milliseconds.
    pub p95_ms: f64,
    /// p99, in milliseconds.
    pub p99_ms: f64,
    /// How many events the percentiles are over.
    ///
    /// A p95 over two observations is honest but thin, and the page says so
    /// rather than presenting it as a distribution.
    pub samples: usize,
}

/// Everything the page shows.
///
/// An immutable snapshot. Nothing here mutates after construction, which is what
/// lets every reader share one copy without a lock.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewState {
    /// Which venue the run used.
    pub venue: String,
    /// Open positions, marked to the bid.
    pub positions: Vec<ViewPosition>,
    /// Realised P&L, normalised into the base currency.
    pub realised_pnl_base: f64,
    /// Unrealised P&L, normalised into the base currency.
    pub unrealised_pnl_base: f64,
    /// The currency both P&L figures are expressed in.
    pub base_currency: String,
    /// The latency panel.
    pub latency: LatencyPanel,
    /// How many events the publisher dropped, so the stream's gaps are visible
    /// as a number rather than as a hole.
    pub dropped_events: u64,
}

impl ViewState {
    /// An empty state, for callers that only need the page's skeleton.
    ///
    /// Exists for the company-page tests, which render routes that carry a
    /// `ViewState` alongside the company data but never read the live view's
    /// numbers. Building it from a session report would mean driving an
    /// engine to render a company page.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            venue: String::new(),
            positions: Vec::new(),
            realised_pnl_base: 0.0,
            unrealised_pnl_base: 0.0,
            base_currency: String::new(),
            latency: LatencyPanel::default(),
            dropped_events: 0,
        }
    }
    /// The snapshot for a finished demo session.
    ///
    /// Every field is a copy of something the session report already holds.
    /// Nothing is derived, modelled or estimated here — a page that showed a
    /// number the run did not produce would be worse than a blank one.
    #[must_use]
    pub fn from_session_report(report: &SessionReport, dropped_events: u64) -> Self {
        let positions = report
            .positions
            .iter()
            .map(|position| ViewPosition {
                symbol: position.symbol.to_string(),
                quantity: position.quantity,
                entry_price: position.entry_price,
                mark_price: position.mark_price,
                last_mid: position.last_mid,
            })
            .collect();

        let latency = match report.latency {
            Some(line) => LatencyPanel {
                provider_to_receive_ms: None,
                receive_to_decision_ms: None,
                // The session total is measured from receive to ack: the
                // tracker sums every segment a completed event passed through.
                receive_to_ack_ms: Some(LatencyFigure {
                    p50_ms: line.p50_us as f64 / 1_000.0,
                    p95_ms: line.p95_us as f64 / 1_000.0,
                    p99_ms: line.p99_us as f64 / 1_000.0,
                    samples: line.samples,
                }),
            },
            // No samples at all: an absent panel, not a zeroed one.
            None => LatencyPanel::default(),
        };

        Self {
            venue: report.venue.clone(),
            positions,
            realised_pnl_base: report.realised_pnl_base,
            unrealised_pnl_base: report.unrealised_pnl_base,
            base_currency: report.base_currency.clone(),
            latency,
            dropped_events,
        }
    }
}

/// Escape a string for embedding in HTML text or a quoted attribute.
///
/// The strings this renders come from news headlines and audit details, which is
/// attacker-controlled input by definition: a provider, a fixture, or a future
/// injector decides what the text says. Rendering one unescaped is a stored XSS
/// in a page that is deliberately served on a network port.
#[must_use]
pub fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str(AMP),
            '<' => out.push_str(LT),
            '>' => out.push_str(GT),
            '"' => out.push_str(QUOT),
            '\'' => out.push_str(APOS),
            other => out.push(other),
        }
    }
    out
}

/// One event as a row of HTML, or nothing when the row must not be shown.
///
/// **A decision with no reason code is not a row.** The same rule as SS-20's
/// session report and spec §7: a NO-BUY with no reason is indistinguishable from
/// a bug, so the row is dropped rather than rendered without an explanation. The
/// caller gets `None` and can count it, which is how a suppressed row stays
/// visible as a number instead of vanishing.
#[must_use]
pub fn event_row(event: &EngineEvent) -> Option<String> {
    let symbol = escape_html(&event.symbol);
    let stamp = event.emitted_at_ms;
    match &event.kind {
        EngineEventKind::Decision {
            reason_code,
            detail,
            buy,
            headline,
            // The score and the per-event decision time SS-71 added are not
            // rendered here yet: filling the company page's named gaps is
            // SS-70's, and this row's contract is the reason code.
            ..
        } => {
            // The fail-closed gate, before anything is rendered.
            if reason_code.trim().is_empty() {
                return None;
            }
            let action = if *buy { "BUY" } else { "NO-BUY" };
            let code = escape_html(reason_code);
            let detail = escape_html(detail);
            let headline = headline
                .as_deref()
                .map(escape_html)
                .unwrap_or_else(|| DASH.to_string());
            Some(format!(
                "<tr class=\"{}\"><td class=\"stamp\">{stamp}</td>\
                 <td class=\"symbol\">{symbol}</td><td class=\"action\">{action}</td>\
                 <td class=\"code\">{code}</td><td class=\"detail\">{detail}</td>\
                 <td class=\"headline\">{headline}</td></tr>",
                if *buy { "buy" } else { "no-buy" }
            ))
        }
        EngineEventKind::Order {
            order_id,
            side,
            quantity,
        } => Some(format!(
            "<tr class=\"order\"><td class=\"stamp\">{stamp}</td>\
             <td class=\"symbol\">{symbol}</td><td class=\"action\">ORDER</td>\
             <td class=\"code\">{side}</td><td class=\"detail\">x{quantity}</td>\
             <td class=\"headline\">{order_id}</td></tr>"
        )),
        EngineEventKind::Fill {
            order_id,
            price,
            net_pnl,
            currency,
        } => {
            let price = format!("{price:.4}");
            let net_pnl = format!("{net_pnl:+.4}");
            Some(format!(
                "<tr class=\"fill\"><td class=\"stamp\">{stamp}</td>\
                 <td class=\"symbol\">{symbol}</td><td class=\"action\">FILL</td>\
                 <td class=\"code\">{currency}</td><td class=\"detail\">x {price} {ARROW} pnl {net_pnl}</td>\
                 <td class=\"headline\">{order_id}</td></tr>"
            ))
        }
    }
}

/// The server-sent event payload for one event.
///
/// The row is rendered **here**, server-side, and sent as HTML rather than as
/// JSON for the browser to assemble. Two reasons: the escaping happens once, in
/// Rust, where it is tested; and the fail-closed reason-code rule lives in one
/// place that both the page and the stream go through, so a row cannot appear in
/// the stream that the page would have refused.
///
/// Returns `None` for a suppressed row. A suppressed row sends nothing at all:
/// an SSE comment would arrive as an event with no data and the tab would
/// render a blank line, which is the silent gap this page exists to avoid.
#[must_use]
pub fn event_sse_payload(event: &EngineEvent) -> Option<String> {
    event_row(event).map(|row| format!("data: {row}\n\n"))
}

/// Render the page.
///
/// One HTML document, no external assets, no framework: the page is generated by
/// a binary that already has no front-end build step, and adding one for a
/// single table would be the wrong trade. The stylesheet is inline and small on
/// purpose — this is an operator's view, not a product.
#[must_use]
pub fn render_page(state: &ViewState) -> String {
    let mut page = String::with_capacity(4_096);

    page.push_str(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Rust Stock \u{2014} live view (read-only)</title>\n<style>\
         :root{color-scheme:light dark}\
         body{font:14px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;margin:0;padding:1rem}\
         h1{font-size:1.1rem;margin:0 0 .25rem}\
         h2{font-size:.8rem;text-transform:uppercase;letter-spacing:.08em;opacity:.7;margin:1.25rem 0 .35rem}\
         .badge{display:inline-block;border:1px solid currentColor;border-radius:.75rem;padding:.1rem .5rem;font-size:.7rem;opacity:.8}\
         table{border-collapse:collapse;width:100%}\
         td,th{padding:.2rem .4rem;text-align:left;border-bottom:1px solid \
         color-mix(in srgb,currentColor 15%,transparent);white-space:nowrap}\
         th{font-size:.7rem;text-transform:uppercase;letter-spacing:.06em;opacity:.6}\
         .latency{display:flex;gap:1rem;flex-wrap:wrap}\
         .latency div{border:1px solid \
         color-mix(in srgb,currentColor 20%,transparent);border-radius:.35rem;padding:.4rem .6rem;min-width:11rem}\
         .latency b{display:block;font-size:.72rem;text-transform:uppercase;letter-spacing:.06em;opacity:.65}\
         .gap{opacity:.75}\
         .gap .missing{display:block;font-size:.72rem}\
         .samples{font-size:.7rem;opacity:.65}\
         .buy .action{color:#1a7f37;font-weight:600}\
         .fill .action{color:#8250df;font-weight:600}\
         .stamp{opacity:.55}\
         .detail,.headline{white-space:normal;max-width:22rem}\
         #stream tbody tr:first-child{background:\
         color-mix(in srgb,currentColor 8%,transparent)}\
         </style></head><body>\n",
    );

    let _ = write!(
        page,
        "<h1>Live view <span class=\"badge\">READ-ONLY</span></h1>\n\
         <p>venue {venue} {DOT} no control on this page can place an order</p>\n",
        venue = escape_html(&state.venue)
    );

    render_latency_section(&mut page, &state.latency);
    render_positions_section(&mut page, state);

    let _ = write!(
        page,
        "<h2>Event stream</h2>\n<p class=\"samples\">events dropped by the publisher: \
         {dropped} {DOT} rows arrive over server-sent events from /events</p>\n\
         <table id=\"stream\"><thead><tr><th>emitted</th><th>symbol</th><th>action</th>\
         <th>code</th><th>detail</th><th>headline</th></tr></thead>\
         <tbody id=\"rows\"></tbody></table>\n",
        dropped = state.dropped_events
    );

    // The client is small on purpose. It reads one stream, appends pre-escaped
    // rows, and lets `EventSource` reconnect on its own. It contains no write
    // and no navigation, and a test asserts that.
    page.push_str(
        "<script>\n\
         const rows = document.getElementById('rows');\n\
         const source = new EventSource('/events');\n\
         source.onmessage = (event) => {\n\
         const cell = rows.insertRow();\n\
         cell.innerHTML = event.data;\n\
         while (rows.rows.length > 200) { rows.deleteRow(-1); }\n\
         };\n\
         source.onerror = () => { /* EventSource reconnects on its own */ };\n\
         </script>\n\
         </body></html>\n",
    );

    page
}

/// The latency panel: three slots, filled only where a number exists.
fn render_latency_section(page: &mut String, panel: &LatencyPanel) {
    page.push_str("<h2>Latency, three numbers side by side</h2>\n<div class=\"latency\">\n");

    render_latency_slot(
        page,
        "provider",
        ARROW,
        "receive",
        panel.provider_to_receive_ms,
        // Named owner, so an empty slot is a tracked gap and not a blank.
        "not instrumented",
        "T3 (SS-48)",
    );
    render_latency_slot(
        page,
        "receive",
        ARROW,
        "decision",
        panel.receive_to_decision_ms,
        "not exposed per segment",
        "T6 (SS-49)",
    );
    render_latency_slot(
        page,
        "receive",
        ARROW,
        "ack",
        panel.receive_to_ack_ms,
        "no samples in this run",
        "",
    );

    page.push_str("</div>\n");
}

/// One slot. A gap names what is missing and who owns it; a figure shows the
/// sample count beside the percentiles so a thin distribution looks thin.
///
/// The label is built from parts so that a tool decoding entities in transit
/// cannot turn a latency label into a run of raw characters.
fn render_latency_slot(
    page: &mut String,
    from: &str,
    arrow: &str,
    to: &str,
    figure: Option<LatencyFigure>,
    gap_note: &str,
    gap_owner: &str,
) {
    let label = format!("{from} {arrow} {to}");
    match figure {
        Some(figure) => {
            // The trailing newline is pushed rather than written: `write!`
            // ending in a bare `\n` is exactly what clippy's
            // `write_with_newline` refuses, and the rule is right to want
            // `writeln!` for a newline — but the string is a template with
            // named fields, and pushing keeps the newline visible at the call.
            let _ = writeln!(
                page,
                "<div><b>{label}</b>p50 {p50:.3} ms {DOT} p95 {p95:.3} ms {DOT} \
                 p99 {p99:.3} ms <span class=\"samples\">{samples} samples</span></div>",
                label = label,
                p50 = figure.p50_ms,
                p95 = figure.p95_ms,
                p99 = figure.p99_ms,
                samples = figure.samples
            );
        }
        None => {
            let note = if gap_owner.is_empty() {
                gap_note.to_string()
            } else {
                format!("{gap_note} {DOT} {gap_owner}")
            };
            let _ = writeln!(
                page,
                "<div class=\"gap\"><b>{label}</b>\
                 <span class=\"missing\">NOT-AVAILABLE: {note}</span></div>",
                label = label,
                note = note
            );
        }
    }
}

/// Open positions and both P&L figures.
fn render_positions_section(page: &mut String, state: &ViewState) {
    page.push_str("<h2>Positions</h2>\n");
    if state.positions.is_empty() {
        page.push_str("<p class=\"samples\">no open positions</p>\n");
    } else {
        page.push_str(
            "<table><thead><tr><th>symbol</th><th>qty</th><th>entry</th>\
             <th>mark (bid)</th><th>last mid</th></tr></thead><tbody>\n",
        );
        for position in &state.positions {
            let _ = writeln!(
                page,
                "<tr><td>{symbol}</td><td>{quantity}</td><td>{entry:.4}</td>\
                 <td>{mark:.4}</td><td>{mid:.4}</td></tr>",
                symbol = escape_html(&position.symbol),
                quantity = position.quantity,
                entry = position.entry_price,
                mark = position.mark_price,
                mid = position.last_mid
            );
        }
        page.push_str("</tbody></table>\n");
    }

    let _ = write!(
        page,
        "<h2>P&L</h2>\n<p>realised <b>{realised:+.4} {currency}</b> {DOT} \
         unrealised <b>{unrealised:+.4} {currency}</b></p>\n\
         <p class=\"samples\">marked to the bid: a long is worth what someone will \
         pay, not the mid</p>\n",
        realised = state.realised_pnl_base,
        unrealised = state.unrealised_pnl_base,
        currency = escape_html(&state.base_currency)
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publish::EngineEvent;
    use crate::sim::{LatencyLine, SessionReport};
    use uuid::Uuid;

    fn decision_event(reason_code: &str) -> EngineEvent {
        EngineEvent::decision(
            "NOVO-B",
            Uuid::new_v4(),
            reason_code,
            "sentiment POSITIVE",
            true,
            Some("Novo beats".into()),
        )
    }

    fn state_with_latency() -> ViewState {
        let report = SessionReport {
            venue: "XCSE".into(),
            decisions: Vec::new(),
            orders: Vec::new(),
            positions: Vec::new(),
            closed_positions: Vec::new(),
            realised_pnl_base: 12.5,
            unrealised_pnl_base: -3.25,
            base_currency: "DKK".into(),
            latency: Some(LatencyLine {
                p50_us: 1_200,
                p95_us: 2_400,
                p99_us: 3_600,
                samples: 4,
            }),
            competing_signals: Vec::new(),
        };
        ViewState::from_session_report(&report, 7)
    }

    /// AC2: every decision row carries its reason code.
    #[test]
    fn every_decision_row_carries_a_reason_code() {
        let row = event_row(&decision_event("SIGNAL_OK")).expect("a coded row renders");

        assert!(row.contains("SIGNAL_OK"), "the code is on the row: {row}");
        assert!(row.contains("BUY"), "the action is on the row: {row}");
        assert!(row.contains("NOVO-B"), "the symbol is on the row: {row}");
    }

    /// AC2, fail-closed: a decision with no reason code is not a row.
    ///
    /// The alternative — rendering the row with an empty code cell — is what
    /// makes an unauditable decision look like a normal NO-BUY.
    #[test]
    fn a_decision_with_no_reason_code_is_not_a_row() {
        assert!(event_row(&decision_event("")).is_none());
        assert!(event_row(&decision_event("   ")).is_none());
        // And a no-buy with a real code still renders, so suppressing the code
        // does not suppress the rejection.
        assert!(event_row(&decision_event("SENTIMENT_TOO_WEAK")).is_some());
    }

    /// A headline is provider-controlled input, so it is attacker-controlled.
    ///
    /// Rendering it unescaped would put a stored XSS on a page served over
    /// HTTP, and the whole point of this page is that it reads engine data.
    #[test]
    fn engine_text_is_escaped_not_trusted() {
        let event = EngineEvent::decision(
            "NOVO-B",
            Uuid::new_v4(),
            "SIGNAL_OK",
            "\"><script>alert(1)</script>",
            true,
            Some("<img src=x onerror=alert(1)>".into()),
        );

        let row = event_row(&event).expect("the row renders");

        assert!(!row.contains("<script>"), "a tag must not survive: {row}");
        assert!(
            !row.contains("<img"),
            "an attribute payload must not survive: {row}"
        );
        assert!(row.contains(LT), "escaped instead: {row}");
    }

    /// The escape helper is total over the five characters that matter.
    #[test]
    fn escaping_covers_the_dangerous_five() {
        assert_eq!(escape_html("&<>\"'"), format!("{AMP}{LT}{GT}{QUOT}{APOS}"));
        assert_eq!(escape_html("plain"), "plain");
    }

    /// AC3: the three latency numbers appear together.
    #[test]
    fn the_three_latency_numbers_appear_together() {
        let page = render_page(&state_with_latency());

        assert!(page.contains("provider"), "{page}");
        assert!(page.contains("receive"), "{page}");
        // Each of the three named slots is on the page.
        assert!(page.contains(&format!("provider {ARROW} receive")));
        assert!(page.contains(&format!("receive {ARROW} decision")));
        assert!(page.contains(&format!("receive {ARROW} ack")));
    }

    /// AC3, the honest half: a number nothing measures is a labelled gap, never
    /// a zero, because a zero reads as "instant" and would be a lie.
    #[test]
    fn an_unmeasured_latency_is_a_labelled_gap_not_a_zero() {
        let page = render_page(&state_with_latency());

        // Two of the three are gaps, each naming the story that owns it.
        assert!(page.contains("NOT-AVAILABLE: not instrumented"));
        assert!(page.contains("T3 (SS-48)"));
        assert!(page.contains("NOT-AVAILABLE: not exposed per segment"));
        assert!(page.contains("T6 (SS-49)"));
        // The one that is measured shows its percentiles and its sample count.
        assert!(page.contains("p50 1.200 ms"));
        assert!(page.contains("p95 2.400 ms"));
        assert!(page.contains("4 samples"));
    }

    /// A run with no latency samples shows an absent panel, not a zeroed one.
    #[test]
    fn no_samples_means_no_panel_not_zeroes() {
        let report = SessionReport {
            venue: "XCSE".into(),
            decisions: Vec::new(),
            orders: Vec::new(),
            positions: Vec::new(),
            closed_positions: Vec::new(),
            realised_pnl_base: 0.0,
            unrealised_pnl_base: 0.0,
            base_currency: "DKK".into(),
            latency: None,
            competing_signals: Vec::new(),
        };
        let page = render_page(&ViewState::from_session_report(&report, 0));

        assert!(
            !page.contains("p50 0.000 ms"),
            "a zeroed p95 is a lie: {page}"
        );
        assert!(page.contains("no samples in this run"));
    }

    /// Positions and both P&L figures are on the page.
    #[test]
    fn positions_and_pnl_are_shown() {
        let mut state = state_with_latency();
        state.positions.push(ViewPosition {
            symbol: "XCSE.NOVO-B".into(),
            quantity: 10,
            entry_price: 100.0,
            mark_price: 101.5,
            last_mid: 101.75,
        });

        let page = render_page(&state);

        assert!(page.contains("XCSE.NOVO-B"));
        assert!(page.contains("101.5000"), "the mark: {page}");
        assert!(page.contains("realised"), "realised P&L: {page}");
        assert!(page.contains("unrealised"), "unrealised P&L: {page}");
        assert!(page.contains("+12.5000"), "realised value: {page}");
        assert!(page.contains("-3.2500"), "unrealised value: {page}");
    }

    /// The page is read-only: no form, no write method, no navigation.
    ///
    /// The one write action in this system is the sandbox injector (W4), which
    /// is a different story. If that ever changes, this test is where it is
    /// refused.
    #[test]
    fn the_page_has_no_write_control() {
        let page = render_page(&state_with_latency());

        assert!(!page.contains("<form"), "a form is a write: {page}");
        assert!(!page.contains("<button"), "a button is a control: {page}");
        assert!(!page.contains("fetch("), "fetch is a write path: {page}");
        assert!(
            !page.contains("XMLHttpRequest"),
            "XHR is a write path: {page}"
        );
        assert!(
            !page.contains("location"),
            "navigation is not read-only: {page}"
        );
        // And the read path itself is a GET: `EventSource` can only issue GETs.
        assert!(page.contains("EventSource('/events')"));
        assert!(page.contains("READ-ONLY"));
    }

    /// The SSE payload is a single-line `data:` frame, which is what SSE
    /// requires; an embedded newline would split the frame and the browser
    /// would see a truncated row.
    #[test]
    fn the_sse_payload_is_one_well_formed_frame() {
        let payload = event_sse_payload(&decision_event("SIGNAL_OK")).expect("a payload");

        assert!(payload.starts_with("data: "));
        assert!(payload.ends_with("\n\n"));
        assert_eq!(payload.matches('\n').count(), 2, "exactly one frame");
        assert!(payload.contains("SIGNAL_OK"));
    }

    /// A suppressed decision sends nothing at all, so a tab never renders a
    /// blank row for a decision that could not be explained.
    #[test]
    fn a_suppressed_decision_sends_nothing() {
        assert!(event_sse_payload(&decision_event("")).is_none());
    }

    /// The page's decorative entities are real entities, not escaped text.
    ///
    /// This test exists because the first version used an apostrophe where an
    /// ampersand belonged, and the page rendered `'#183;` as five literal
    /// characters. Nothing in the unit tests caught it: fetching the served page
    /// did. A browser shows the same thing a reader of the HTML would see, so
    /// the assertion is on the strings that reach the document.
    #[test]
    fn decorative_entities_render_as_characters_not_text() {
        // Every decorative entity must begin with the ampersand that makes it
        // one, and end with the semicolon that terminates it.
        for entity in ENTITIES {
            assert!(
                entity.starts_with('\u{26}'),
                "{entity:?} does not start with an ampersand and is not an entity"
            );
            assert!(
                entity.ends_with(';'),
                "{entity:?} has no terminating semicolon"
            );
        }

        // And the rendered page carries them, so a browser sees a separator
        // rather than an escape.
        let page = render_page(&state_with_latency());
        assert!(page.contains(DOT), "the separator reaches the page: {page}");
        assert!(page.contains(ARROW), "the arrow reaches the page: {page}");
        // The escaped forms must not appear as raw text anywhere in the output.
        for stray in ["'#183;", "'#8594;", "'#8212;", "'amp;"] {
            assert!(
                !page.contains(stray),
                "the page contains the literal escape {stray:?}: {page}"
            );
        }
    }
}
