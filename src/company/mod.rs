//! The company list and the company detail page (story SS-68 / C1).
//!
//! ## Why this exists
//!
//! Clicking a stock must show everything we know about it. SS-39 renders a
//! session-wide live view and SS-42 renders one briefing, but nothing shows
//! documents, events and positions *for one company*, and nothing shows the
//! company at all unless you already know its id.
//!
//! ## Where the numbers come from, and where they do not
//!
//! This module renders a section for every field the ticket asks for, and it
//! refuses to invent any of them. Sections with no data source yet render an
//! explicit named gap rather than a blank or a zero, which is the same rule
//! SS-39's latency panel follows:
//!
//! - **identity** — from `config/instruments.toml`, so it is real.
//! - **briefing** — from the briefing store via SS-42's renderer, so it is real.
//! - **documents** — SS-66 (the raw document archive) is unbuilt. The section
//!   renders `NOT-AVAILABLE: SS-66` and stays empty.
//! - **events and scores** — the session report carries decisions with reason
//!   codes. It does not carry a headline, a score, or a per-event decision
//!   time, and nothing in `Engine::run`'s audit trail is reachable from the
//!   page path, so those three render as named gaps rather than being
//!   fabricated from the decision's `detail` string.
//! - **position and realised P&L** — the session report's own numbers.
//! - **playground link** — SS-41 is unbuilt, so there is nothing to link to and
//!   the section says so instead of rendering a link that 404s.
//!
//! ## The rule the page cannot break
//!
//! Read-only, like every other page here. No control on it can place an order.
//! Unknown ids return 404; `POST` is refused by the server for every route.
//! Every string that reaches the document comes from config, a fixture, or the
//! session report, and all of them are escaped.
//!
//! ## Why the rows are built here and not in the caller
//!
//! A building-free copy is deliberate: the page is rendered long after the run
//! that produced its data, so holding a reference to a borrow of either would be
//! impossible. It also means the rendering tests construct their own input
//! rather than having to drive an engine to get a row.

use std::fmt::Write as _;

use chrono::{DateTime, Duration, Utc};

use crate::view::escape_html;

const DOT: &str = "\u{26}#183;";

/// How stale a briefing must be, in hours, before the page flags it.
///
/// This is a **display** threshold, not the gate SS-69 builds: SS-69 turns a
/// stale briefing into a NO-BUY with a reason code inside the engine, which is
/// the decision that matters. This number only decides when the page shows a
/// warning badge, and it is set by the caller so a test can assert the flag
/// without waiting hours.
pub const STALE_BRIEFING_HOURS: i64 = 24;

/// One row of the company list.
///
/// A borrowing-free copy: see the module doc. `identity` is what makes the row
/// linkable, and it is the only instrument identity on the page.
#[derive(Clone, Debug, PartialEq)]
pub struct CompanyRow {
    /// The `(venue MIC, ticker)` identity, which is the key.
    pub id: String,
    /// The ticker text.
    pub ticker: String,
    /// The venue as a MIC code, e.g. `XCSE`.
    pub venue: String,
    /// The display name.
    pub name: String,
    /// The currency the instrument trades in, when config carries one.
    pub currency: Option<String>,
    /// The ISIN, when it is verified. `None` means it is not, which is honest.
    pub isin: Option<String>,
    /// The instant the briefing is valid for, when there is one.
    pub briefing_as_of: Option<DateTime<Utc>>,
    /// Whether the briefing exists at all.
    pub has_briefing: bool,
    /// How many documents the archive holds, when the archive exists.
    pub document_count: Option<usize>,
    /// When the most recent event for this instrument was seen.
    pub last_event_at: Option<DateTime<Utc>>,
}

impl CompanyRow {
    /// The href this row links to.
    #[must_use]
    pub fn href(&self) -> String {
        format!("/company/{}", self.id)
    }

    /// Whether the briefing is stale, per [`STALE_BRIEFING_HOURS`].
    ///
    /// A briefing that does not exist is not stale, it is missing, and the two
    /// are rendered differently: a missing briefing is the absence of
    /// information, a stale one is information that has aged out.
    #[must_use]
    pub fn briefing_is_stale(&self, now: DateTime<Utc>) -> bool {
        self.briefing_as_of
            .is_some_and(|as_of| now - as_of > Duration::hours(STALE_BRIEFING_HOURS))
    }
}

/// One decision, as the page can show it.
///
/// What the session report actually carries. Anything it does not carry is not
/// on this struct at all, so the page cannot render a field the run never
/// produced.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionRow {
    /// The ticker the decision was about.
    pub symbol: String,
    /// The stable reason code, e.g. `SIGNAL_OK`.
    pub reason_code: String,
    /// The detail string the engine recorded.
    pub detail: String,
    /// Whether the evaluator decided to act.
    pub signal_buy: bool,
    /// Whether an order was actually submitted for this event.
    pub order_placed: bool,
}

/// One open position, as the page can show it.
#[derive(Clone, Debug, PartialEq)]
pub struct PositionRow {
    /// The ticker.
    pub symbol: String,
    /// Shares held.
    pub quantity: u32,
    /// The price the venue reported filling at.
    pub entry_price: f64,
    /// The bid the position is marked at.
    pub mark_price: f64,
    /// The mid, shown beside the mark so the spread cost stays visible.
    pub last_mid: f64,
}

/// One closed position, with the realised result.
#[derive(Clone, Debug, PartialEq)]
pub struct ClosedPositionRow {
    /// The ticker.
    pub symbol: String,
    /// Shares closed.
    pub quantity: u32,
    /// Net of the slippage the venue charged on both legs, in `currency`.
    pub net_pnl: f64,
    /// The currency the P&L is expressed in.
    pub currency: String,
    /// The rule that triggered the exit.
    pub reason_code: String,
}

/// The detail page for one company: every section the ticket asks for, each
/// either real or a named gap.
#[derive(Clone, Debug, PartialEq)]
pub struct CompanyPage {
    /// Identity, always present.
    pub row: CompanyRow,
    /// The rendered briefing section, or `None` when there is no briefing.
    pub briefing_html: Option<String>,
    /// How many documents the archive holds. `None` when it does not exist yet.
    pub document_count: Option<usize>,
    /// Decisions in order, with reason codes.
    pub decisions: Vec<DecisionRow>,
    /// Open position, if any.
    pub position: Option<PositionRow>,
    /// Closed positions, with realised P&L.
    pub closed: Vec<ClosedPositionRow>,
    /// The base currency both P&L figures are expressed in.
    pub base_currency: Option<String>,
    /// Realised P&L, normalised into the base currency.
    pub realised_pnl_base: Option<f64>,
    /// Unrealised P&L, normalised into the base currency.
    pub unrealised_pnl_base: Option<f64>,
    /// Whether the briefing is stale, for the badge.
    pub briefing_stale: bool,
    /// The instant the page was rendered at, for the ages shown on it.
    pub rendered_at: DateTime<Utc>,
}

/// Render the briefing section from an SS-42 briefing.
///
/// The only section with a real renderer behind it, which is why it is the only
/// one that takes pre-rendered HTML: SS-42's `BriefingView` already does this
/// work, and re-deriving facts or reaction statistics here would be a second
/// implementation of the same contract.
#[must_use]
pub fn render_briefing_section(briefing_html: &str) -> String {
    let mut page = String::with_capacity(briefing_html.len() + 256);
    page.push_str("<h2>Briefing</h2>\n");
    page.push_str(briefing_html);
    page.push('\n');
    page
}

/// Render one section that has no data source yet.
///
/// A named gap, never a blank: a blank reads as "nothing to show" and a gap
/// reads as "nothing can be shown, and here is what would fix it".
fn render_gap(heading: &str, label: &str, owner: &str) -> String {
    format!("<h2>{heading}</h2>\n<p class=\"samples\">NOT-AVAILABLE: {label} {DOT} {owner}</p>\n")
}

/// Render the documents section.
fn render_documents_section(count: Option<usize>) -> String {
    match count {
        Some(0) => "<h2>Documents</h2>\n<p class=\"samples\">no documents archived for this instrument</p>\n".to_string(),
        Some(n) => format!(
            "<h2>Documents</h2>\n<p class=\"samples\">{n} document(s) archived</p>\n"
        ),
        // SS-66 does not exist yet, so there is no count to show and none to fake.
        None => render_gap("Documents", "no document archive is built", "SS-66"),
    }
}

/// Render the identity section.
fn render_identity_section(row: &CompanyRow) -> String {
    let mut page = String::with_capacity(512);
    let _ = write!(
        page,
        "<h2>Identity</h2>\n<table><tbody>\n\
         <tr><th>ticker</th><td>{ticker}</td></tr>\n\
         <tr><th>venue</th><td>{venue}</td></tr>\n\
         <tr><th>currency</th><td>{currency}</td></tr>\n\
         <tr><th>ISIN</th><td>{isin}</td></tr>\n\
         </tbody></table>\n",
        ticker = escape_html(&row.ticker),
        venue = escape_html(&row.venue),
        currency = match &row.currency {
            Some(currency) => escape_html(currency),
            // A currency the config does not carry is an em dash, not a guess: a blank
            // cell would read as "no currency", which is a different claim.
            None => "\u{2014}".to_string(),
        },
        isin = match &row.isin {
            Some(isin) => escape_html(isin),
            // `None` is genuinely "not verified", which the ISIN rework made
            // honest rather than a placeholder.
            None => "not verified".to_string(),
        },
    );
    page
}

/// Render the events section: decisions, with reason codes.
///
/// Only what the session report carries. Headline, score and per-event
/// decision time are named as gaps rather than derived from the detail string,
/// because a detail string is prose the evaluator wrote and not a measurement.
fn render_events_section(decisions: &[DecisionRow]) -> String {
    let mut page = String::new();
    page.push_str("<h2>Recent events and scores</h2>\n");
    if decisions.is_empty() {
        page.push_str(
            "<p class=\"samples\">no events recorded for this instrument in this session</p>\n",
        );
    } else {
        page.push_str(
            "<table><thead><tr><th>action</th><th>code</th><th>detail</th>\
             <th>ordered</th></tr></thead><tbody>\n",
        );
        for decision in decisions {
            let action = if decision.signal_buy { "BUY" } else { "NO-BUY" };
            let _ = writeln!(
                page,
                "<tr class=\"{}\"><td class=\"action\">{action}</td>\
                 <td class=\"code\">{code}</td><td class=\"detail\">{detail}</td>\
                 <td>{ordered}</td></tr>",
                if decision.signal_buy { "buy" } else { "no-buy" },
                code = escape_html(&decision.reason_code),
                detail = escape_html(&decision.detail),
                ordered = if decision.order_placed { "yes" } else { "no" },
            );
        }
        page.push_str("</tbody></table>\n");
    }
    page.push_str(
        "<p class=\"samples\">headline, score and per-event decision time are not recorded on \
         this path</p>\n",
    );
    page
}

/// Render the position and P&L section.
fn render_position_section(page: &mut String, view: &CompanyPage) {
    let mut body = String::new();
    match &view.position {
        Some(position) => {
            let _ = write!(
                body,
                "<table><thead><tr><th>symbol</th><th>qty</th><th>entry</th>\
                 <th>mark (bid)</th><th>last mid</th></tr></thead><tbody>\n\
                 <tr><td>{symbol}</td><td>{quantity}</td><td>{entry:.4}</td>\
                 <td>{mark:.4}</td><td>{mid:.4}</td></tr>\n\
                 </tbody></table>\n",
                symbol = escape_html(&position.symbol),
                quantity = position.quantity,
                entry = position.entry_price,
                mark = position.mark_price,
                mid = position.last_mid,
            );
        }
        None => body.push_str("<p class=\"samples\">no open position</p>\n"),
    }

    if !view.closed.is_empty() {
        let _ = writeln!(
            body,
            "<table><thead><tr><th>symbol</th><th>qty</th><th>net P&L</th>\
             <th>currency</th><th>exit reason</th></tr></thead><tbody>",
        );
        for closed in &view.closed {
            let _ = writeln!(
                body,
                "<tr class=\"fill\"><td>{symbol}</td><td>{quantity}</td>\
                 <td>{net_pnl:+.4}</td><td>{currency}</td><td>{code}</td></tr>",
                symbol = escape_html(&closed.symbol),
                quantity = closed.quantity,
                net_pnl = closed.net_pnl,
                currency = escape_html(&closed.currency),
                code = escape_html(&closed.reason_code),
            );
        }
        body.push_str("</tbody></table>\n");
    }

    // Both figures, or an explicit gap: a session with no closes has no
    // realised P&L, and `0` would read as "broke even".
    let realised = match view.realised_pnl_base {
        Some(pnl) => format!("{pnl:+.4}"),
        None => "no closed positions".to_string(),
    };
    let unrealised = match view.unrealised_pnl_base {
        Some(pnl) => format!("{pnl:+.4}"),
        None => "no open position".to_string(),
    };
    let currency = view.base_currency.as_deref().unwrap_or("unknown");
    let _ = writeln!(
        body,
        "<p>realised <b>{realised}</b> {DOT} unrealised <b>{unrealised}</b> \
         <span class=\"samples\">{currency}</span></p>",
    );

    let _ = write!(page, "<h2>Position and P&L</h2>\n{body}");
}

/// Render the whole detail page for one company.
#[must_use]
pub fn render_company_page(view: &CompanyPage) -> String {
    let mut page = String::with_capacity(4_096);

    page.push_str(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Rust Stock \u{2014} company (read-only)</title>\n<style>\
         :root{color-scheme:light dark}\
         body{font:14px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;margin:0;padding:1rem}\
         h1{font-size:1.1rem;margin:0 0 .25rem}\
         h2{font-size:.8rem;text-transform:uppercase;letter-spacing:.08em;opacity:.7;margin:1.25rem 0 .35rem}\
         .badge{display:inline-block;border:1px solid currentColor;border-radius:.75rem;padding:.1rem .5rem;font-size:.7rem;opacity:.8}\
         .stale{border-color:#9a6700;color:#9a6700}\
         table{border-collapse:collapse;width:100%}\
         td,th{padding:.2rem .4rem;text-align:left;border-bottom:1px solid \
         color-mix(in srgb,currentColor 15%,transparent);white-space:nowrap}\
         th{font-size:.7rem;text-transform:uppercase;letter-spacing:.06em;opacity:.6}\
         .buy .action{color:#1a7f37;font-weight:600}\
         .fill .action{color:#8250df;font-weight:600}\
         .detail{white-space:normal;max-width:32rem}\
         .samples{font-size:.7rem;opacity:.65}\
         </style></head><body>\n",
    );

    // The heading carries the identity, because the page is useless without it
    // and an operator who arrives from a bad link must see which company they
    // asked for.
    let _ = write!(
        page,
        "<h1>{name} <span class=\"badge\">READ-ONLY</span> \
         {stale_badge}</h1>\n\
         <p><a href=\"/companies\">all companies</a> {DOT} {id} {DOT} \
         briefing {briefing_state}</p>\n",
        name = escape_html(&view.row.name),
        id = escape_html(&view.row.id),
        stale_badge = if view.briefing_stale {
            "<span class=\"badge stale\">STALE BRIEFING</span>"
        } else {
            ""
        },
        briefing_state = match view.row.briefing_as_of {
            Some(as_of) => {
                let age = view.rendered_at - as_of;
                let hours = age.num_hours();
                let minutes = age.num_minutes();
                if hours > 0 {
                    format!("as of {as_of} ({hours}h old)")
                } else {
                    format!("as of {as_of} ({minutes}m old)")
                }
            }
            None => "no briefing yet".to_string(),
        },
    );

    page.push_str(&render_identity_section(&view.row));

    match &view.briefing_html {
        Some(html) => page.push_str(&render_briefing_section(html)),
        None => page.push_str(&render_gap(
            "Briefing",
            "no briefing has been built for this instrument",
            "SS-27",
        )),
    }

    page.push_str(&render_documents_section(view.document_count));
    page.push_str(&render_events_section(&view.decisions));
    render_position_section(&mut page, view);

    // A playground that does not exist is a gap, not a link.
    page.push_str(&render_gap(
        "Playground",
        "the scoring playground is not built",
        "SS-41",
    ));

    page.push_str(
        "<p class=\"samples\">read-only {DOT} no control on this page can place an order</p>\n\
         </body></html>\n",
    );
    page
}

/// Render the company list.
#[must_use]
pub fn render_companies(rows: &[CompanyRow], rendered_at: DateTime<Utc>) -> String {
    let mut page = String::with_capacity(6_144);

    page.push_str(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Rust Stock \u{2014} companies (read-only)</title>\n<style>\
         :root{color-scheme:light dark}\
         body{font:14px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;margin:0;padding:1rem}\
         h1{font-size:1.1rem;margin:0 0 .25rem}\
         h2{font-size:.8rem;text-transform:uppercase;letter-spacing:.08em;opacity:.7;margin:1.25rem 0 .35rem}\
         .badge{display:inline-block;border:1px solid currentColor;border-radius:.75rem;padding:.1rem .5rem;font-size:.7rem;opacity:.8}\
         .stale{border-color:#9a6700;color:#9a6700}\
         table{border-collapse:collapse;width:100%}\
         td,th{padding:.2rem .4rem;text-align:left;border-bottom:1px solid \
         color-mix(in srgb,currentColor 15%,transparent);white-space:nowrap}\
         th{font-size:.7rem;text-transform:uppercase;letter-spacing:.06em;opacity:.6}\
         .samples{font-size:.7rem;opacity:.65}\
         a{color:inherit}\
         </style></head><body>\n",
    );

    let _ = write!(
        page,
        "<h1>Companies <span class=\"badge\">READ-ONLY</span></h1>\n\
         <p class=\"samples\">{count} instrument(s) {DOT} no control on this page \
         can place an order</p>\n",
        count = rows.len(),
    );

    page.push_str(
        "<h2>Universe</h2>\n<table><thead><tr><th>id</th><th>name</th>\
         <th>currency</th><th>briefing</th><th>documents</th><th>last event</th>\
         </tr></thead><tbody>\n",
    );

    for row in rows {
        let briefing = match row.briefing_as_of {
            Some(_) if row.briefing_is_stale(rendered_at) => {
                "<span class=\"badge stale\">STALE</span>".to_string()
            }
            Some(as_of) => {
                // Rendered fresh on each request rather than precomputed: the
                // age is the point, and a row ages out between snapshots.
                let age = rendered_at - as_of;
                if age.num_hours() > 0 {
                    format!("{}h", age.num_hours())
                } else {
                    format!("{}m", age.num_minutes())
                }
            }
            None => "none".to_string(),
        };
        let documents = match row.document_count {
            Some(count) => count.to_string(),
            None => "\u{2014}".to_string(),
        };
        let last_event = match row.last_event_at {
            Some(at) => at.format("%Y-%m-%d %H:%M").to_string(),
            None => "\u{2014}".to_string(),
        };

        let _ = writeln!(
            page,
            "<tr><td><a href=\"{href}\">{id}</a></td><td>{name}</td>\
             <td>{currency}</td><td>{briefing}</td><td>{documents}</td>\
             <td>{last_event}</td></tr>",
            href = escape_html(&row.href()),
            id = escape_html(&row.id),
            name = escape_html(&row.name),
            currency = escape_html(row.currency.as_deref().unwrap_or("\u{2014}")),
            last_event = escape_html(&last_event),
        );
    }

    page.push_str("</tbody></table>\n");
    page.push_str(
        "<p class=\"samples\">documents appear once the raw document archive (SS-66) is \
         built</p>\n",
    );
    page.push_str("</body></html>\n");
    page
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str) -> CompanyRow {
        CompanyRow {
            id: id.to_string(),
            ticker: id.split('.').next_back().unwrap_or(id).to_string(),
            venue: id.split('.').next().unwrap_or("XCSE").to_string(),
            name: "Novo Nordisk".into(),
            currency: Some("DKK".into()),
            isin: None,
            briefing_as_of: None,
            has_briefing: false,
            document_count: None,
            last_event_at: None,
        }
    }

    fn view(rows: CompanyRow) -> CompanyPage {
        CompanyPage {
            row: rows,
            briefing_html: None,
            document_count: None,
            decisions: Vec::new(),
            position: None,
            closed: Vec::new(),
            base_currency: None,
            realised_pnl_base: None,
            unrealised_pnl_base: None,
            briefing_stale: false,
            rendered_at: Utc::now(),
        }
    }

    /// AC5: the list links each row to its page.
    #[test]
    fn the_list_links_each_row_to_its_page() {
        let rows = vec![row("XCSE.NOVO-B"), row("XSTO.VOLV-B")];
        let page = render_companies(&rows, Utc::now());

        assert!(page.contains("href=\"/company/XCSE.NOVO-B\""), "{page}");
        assert!(page.contains("href=\"/company/XSTO.VOLV-B\""), "{page}");
    }

    /// AC1: every section renders, and the ones with no source name it.
    #[test]
    fn every_section_renders_and_gaps_are_named() {
        let page = render_company_page(&view(row("XCSE.NOVO-B")));

        assert!(page.contains("Identity"), "{page}");
        assert!(page.contains("Briefing"), "{page}");
        assert!(page.contains("Documents"), "{page}");
        assert!(page.contains("Recent events"), "{page}");
        assert!(page.contains("Position and P&L"), "{page}");
        assert!(page.contains("Playground"), "{page}");
        // Named gaps, not blanks.
        assert!(
            page.contains("NOT-AVAILABLE: no document archive"),
            "{page}"
        );
        assert!(page.contains("SS-66"), "{page}");
        assert!(page.contains("no briefing yet"), "{page}");
    }

    /// AC2: a briefing that does not exist is an explicit state.
    #[test]
    fn a_missing_briefing_is_an_explicit_state() {
        let page = render_company_page(&view(row("XCSE.NOVO-B")));

        assert!(
            page.contains("no briefing has been built for this instrument"),
            "{page}"
        );
        assert!(page.contains("SS-27"), "the owner is named: {page}");
    }

    /// AC2: a stale briefing is flagged visibly, on both surfaces.
    #[test]
    fn a_stale_briefing_is_flagged() {
        let mut stale = row("XCSE.NOVO-B");
        stale.briefing_as_of = Some(Utc::now() - Duration::hours(48));
        let mut page_view = view(stale.clone());
        page_view.briefing_stale = true;
        page_view.rendered_at = Utc::now();

        let detail = render_company_page(&page_view);
        assert!(
            detail.contains("STALE BRIEFING"),
            "the detail page flags it: {detail}"
        );
        assert!(detail.contains("48h old"), "and the age: {detail}");

        let list = render_companies(&[stale], Utc::now());
        assert!(list.contains("STALE"), "the list flags it: {list}");
    }

    /// A young briefing is not flagged.
    #[test]
    fn a_young_briefing_is_not_flagged() {
        let mut fresh = row("XCSE.NOVO-B");
        fresh.briefing_as_of = Some(Utc::now() - Duration::minutes(5));

        let list = render_companies(&[fresh.clone()], Utc::now());
        assert!(!list.contains("STALE"), "{list}");
        assert!(!list.contains("48h"), "{list}");
        assert!(!render_company_page(&view(fresh)).contains("STALE BRIEFING"));
    }

    /// AC3: hostile config and decision text is escaped.
    ///
    /// Instrument names and decision details are both attacker-controlled in
    /// principle: a config file, a fixture, or a future injector decides what
    /// they say.
    #[test]
    fn hostile_text_is_escaped() {
        let mut hostile = row("XCSE.NOVO-B");
        hostile.name = "\"><script>alert(1)</script>".into();
        let mut page_view = view(hostile);
        page_view.decisions.push(DecisionRow {
            symbol: "NOVO-B".into(),
            reason_code: "\"><img src=x onerror=alert(1)>".into(),
            detail: "<svg onload=alert(1)>".into(),
            signal_buy: true,
            order_placed: true,
        });

        let detail = render_company_page(&page_view);
        assert!(!detail.contains("<script>"), "{detail}");
        assert!(!detail.contains("<img"), "{detail}");
        assert!(!detail.contains("<svg onload"), "{detail}");

        let list = render_companies(&[page_view.row.clone()], Utc::now());
        assert!(!list.contains("<script>"), "{list}");
    }

    /// The page is read-only: no form, no write method, no navigation.
    #[test]
    fn the_pages_have_no_write_control() {
        let page = render_company_page(&view(row("XCSE.NOVO-B")));
        let list = render_companies(&[row("XCSE.NOVO-B")], Utc::now());

        for html in [&page, &list] {
            assert!(!html.contains("<form"), "a form is a write: {html}");
            assert!(!html.contains("<button"), "a button is a control: {html}");
            assert!(!html.contains("fetch("), "fetch is a write path: {html}");
            assert!(
                !html.contains("XMLHttpRequest"),
                "XHR is a write path: {html}"
            );
        }
    }

    /// The list carries no client-side script at all, so there is nothing on it
    /// that could navigate or write.
    #[test]
    fn the_list_has_no_script() {
        let list = render_companies(&[row("XCSE.NOVO-B")], Utc::now());
        assert!(!list.contains("<script"), "the list is static: {list}");
    }

    /// A session with no closes has no realised P&L, and `0` would be a lie.
    #[test]
    fn no_closes_means_no_realised_pnl_not_zero() {
        let page = render_company_page(&view(row("XCSE.NOVO-B")));

        assert!(page.contains("no closed positions"), "{page}");
        assert!(
            !page.contains("realised <b>+0.0000</b>"),
            "a zero would read as break-even: {page}"
        );
    }

    /// A closed position shows its net P&L and the currency.
    #[test]
    fn a_closed_position_shows_its_pnl() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.realised_pnl_base = Some(12.5);
        page_view.base_currency = Some("DKK".into());
        page_view.closed.push(ClosedPositionRow {
            symbol: "NOVO-B".into(),
            quantity: 100,
            net_pnl: 12.5,
            currency: "DKK".into(),
            reason_code: "TAKE_PROFIT".into(),
        });

        let page = render_company_page(&page_view);
        assert!(page.contains("+12.5000"), "{page}");
        assert!(page.contains("TAKE_PROFIT"), "{page}");
        assert!(page.contains("DKK"), "{page}");
    }

    /// The rows are borrowing-free copies, so two renders of the same input are
    /// byte-identical: a page that changed between renders would make any test
    /// asserting on it a flake.
    #[test]
    fn rendering_is_deterministic() {
        let rows = vec![row("XCSE.NOVO-B")];
        let now = Utc::now();
        assert_eq!(
            render_companies(&rows, now),
            render_companies(&rows, now),
            "the same input must render the same page"
        );
    }
}
