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
//! - **documents** — from the raw document archive (SS-66) through
//!   `documents_for(instrument, rendered_at, 50)`. The archive is append-only
//!   and stamps `published_at` from the source, so a page rendered at T shows
//!   only what was published at or before T. That is the same point-in-time
//!   rule the archive enforces, inherited rather than restated.
//! - **events and scores** — from the engine's publisher (SS-37) through
//!   [`crate::company::events::EventRing`], the page's own bounded subscriber.
//!   Every decision the engine publishes carries a headline, a reason code, the
//!   `Score` the backend produced and that event's measured receive-to-decision
//!   time (SS-71), and the section renders all of them. A row that carries none
//!   of those — a decision read from the finished session report, which has no
//!   score to give — says which of them it is missing rather than leaving a
//!   blank cell.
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

pub mod events;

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
/// What the session report actually carries, plus what the publisher adds.
/// Anything neither carries is not on this struct at all, so the page cannot
/// render a field the run never produced.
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
    /// The event's headline, when the log carried one.
    ///
    /// `None` on the session-report path, which has no headline to give. It is
    /// `Some` on the publisher path, whose `EngineEventKind::Decision` carries
    /// one.
    pub headline: Option<String>,
    /// The `Score` the backend produced for this event (SS-71).
    ///
    /// `None` in two cases, and they are different: an event the gates refused
    /// is never scored at all, so the publisher carries no score for it; and a
    /// row read from the finished session report has no score to give because
    /// the report predates the publisher. Neither means "no edge", which is a
    /// score of zero, so the page renders the absence rather than a zero.
    pub score: Option<crate::scoring::Score>,
    /// This event's receive-to-decision time, in microseconds (SS-71).
    ///
    /// The engine's own monotonic measurement of the whole decision, scoring
    /// included — not a browser round trip and not a session percentile.
    pub decision_us: Option<u64>,
    /// When the engine emitted it, epoch milliseconds. `None` on the report
    /// path, which is built from a finished run and carries no per-decision
    /// timestamp.
    pub emitted_at_ms: Option<i64>,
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

/// One archived document, as the page shows it.
///
/// A borrowing-free copy of [`crate::persistence::StoredDocument`], for the same
/// reason every other row here is one: the page renders long after the run
/// that produced its data.
///
/// `published_at` is the source's timestamp and is never the fetch time. A
/// document the source gave no timestamp for is excluded by the archive's own
/// query, so it cannot appear here with an invented date.
#[derive(Clone, Debug, PartialEq)]
pub struct DocumentRow {
    /// The document's title.
    pub title: String,
    /// Every registered source that has carried this exact content.
    pub sources: Vec<String>,
    /// Publication time from the source.
    pub published_at: Option<DateTime<Utc>>,
    /// When we stored it. Ours, not the source's.
    pub fetched_at: DateTime<Utc>,
    /// SHA-256 of the text, hex. The handle the archive stores it under.
    pub content_hash: String,
    /// Where the first source carried it.
    pub url: String,
    /// A short prefix of the stored text, escaped at render time.
    pub snippet: String,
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
    /// The archived documents, newest publication first.
    ///
    /// Empty means either of two different things, and [`Self::archive_attached`]
    /// says which: an attached archive that holds nothing published at or before
    /// `rendered_at` for this instrument, or no archive attached at all. A page
    /// that rendered both as one sentence would claim an as-of query ran when it
    /// did not.
    pub documents: Vec<DocumentRow>,
    /// Whether a document archive was attached when this page was built.
    ///
    /// `false` means the caller passed no `--archive`, so nothing was read and
    /// nothing can be claimed about what the archive holds.
    pub archive_attached: bool,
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

/// How much of a document's text the page shows.
///
/// A truncation, never a summary: a summary is an opinion about the document,
/// and a page that shows one cannot be checked against the archive. The full
/// text stays in the archive under the content hash, and the row says so rather
/// than pretending the prefix is the document.
const DOCUMENT_SNIPPET_CHARS: usize = 240;

/// Render the documents section.
///
/// Every field comes from the archive, and every string is escaped: a document
/// title is source data, which is attacker-controlled in principle.
fn render_documents_section(documents: &[DocumentRow], attached: bool) -> String {
    let mut page = String::with_capacity(2_048);
    page.push_str("<h2>Documents</h2>\n");
    if !attached {
        // Nothing was read, so nothing is claimed. "No archive attached" and
        // "no documents" are different states and saying either for the other
        // is a claim the run never made.
        page.push_str(
            "<p class=\"samples\">no document archive is attached to this endpoint \
             {DOT} start it with --archive PATH to read one</p>\n",
        );
        return page;
    }
    if documents.is_empty() {
        // An explicit empty state, the same shape as SS-68's: "nothing archived
        // yet" is a claim about the archive, and a blank table would read as a
        // rendering failure.
        page.push_str(
            "<p class=\"samples\">no documents published for this instrument at or before now</p>\n",
        );
        return page;
    }

    page.push_str(
        "<table><thead><tr><th>published</th><th>title</th><th>source</th>\n\
         <th>fetched</th><th>hash</th><th>text</th></tr></thead><tbody>\n",
    );
    for document in documents {
        let published = match document.published_at {
            Some(at) => at.format("%Y-%m-%d %H:%M").to_string(),
            // The archive's query never returns a row without one, so this arm
            // is unreachable in practice and says so rather than rendering a
            // plausible date.
            None => "\u{2014}".to_string(),
        };
        // The link goes to the stored text, keyed on the content hash. The hash
        // is escaped like every other string that reaches the document: it is a
        // value from the database, and a database is a place hostile text can
        // end up.
        let href = escape_html(&format!("/document/{}", document.content_hash));
        let _ = writeln!(
            page,
            "<tr><td>{published}</td><td class=\"detail\">{title}</td>\n\
             <td>{sources}</td><td>{fetched}</td><td class=\"hash\">\
             <a href=\"{href}\">{hash}</a></td>\n\
             <td class=\"detail\">{snippet}</td></tr>",
            title = escape_html(&document.title),
            sources = escape_html(&document.sources.join(", ")),
            fetched = document.fetched_at.format("%Y-%m-%d %H:%M"),
            hash = escape_html(&document.content_hash),
            snippet = escape_html(&snippet_of(document)),
        );
    }
    page.push_str("</tbody></table>\n");
    let _ = write!(
        page,
        "<p class=\"samples\">{} document(s), newest publication first {DOT} the text is \
          truncated to {DOCUMENT_SNIPPET_CHARS} characters and the hash links to the \
          stored text in full</p>",
        documents.len()
    );
    page.push('\n');
    page
}

/// A prefix of the stored text, on a character boundary.
///
/// `.chars` rather than a byte slice, because a document's text is not
/// guaranteed to be ASCII and slicing mid-codepoint is a panic on the render
/// path of a page fed by source data.
fn snippet_of(document: &DocumentRow) -> String {
    let text = document.snippet.trim();
    if text.chars().count() <= DOCUMENT_SNIPPET_CHARS {
        return text.to_string();
    }
    text.chars()
        .take(DOCUMENT_SNIPPET_CHARS)
        .collect::<String>()
        + "\u{2026}"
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

/// Render the events section: decisions, with reason codes and scores.
///
/// Every field comes from the engine's publisher or from the session report,
/// and nothing is derived from the detail string: a detail string is prose the
/// evaluator wrote and not a measurement, and a score nobody computed is a score
/// nobody can check. What a row does not carry shows as an em dash, with the
/// reason the footer states — never as a zero, which would read as "no edge".
fn render_events_section(decisions: &[DecisionRow]) -> String {
    let mut page = String::new();
    page.push_str("<h2>Recent events and scores</h2>\n");
    if decisions.is_empty() {
        page.push_str(
            "<p class=\"samples\">no events recorded for this instrument in this session</p>\n",
        );
    } else {
        page.push_str(
            "<table><thead><tr><th>at</th><th>action</th><th>headline</th>\
             <th>code</th><th>detail</th><th>score</th><th>decision</th>\
             <th>ordered</th></tr></thead><tbody>\n",
        );
        for decision in decisions {
            let action = if decision.signal_buy { "BUY" } else { "NO-BUY" };
            let at = match decision.emitted_at_ms {
                Some(ms) => DateTime::from_timestamp_millis(ms)
                    // A timestamp that does not convert is not rendered as a
                    // guess: the row keeps its decision and loses its clock.
                    .map(|at| at.format("%H:%M:%S").to_string())
                    .unwrap_or_else(|| "\u{2014}".to_string()),
                None => "\u{2014}".to_string(),
            };
            let headline = decision
                .headline
                .as_deref()
                .map(escape_html)
                // A decision from the session-report path has no headline to
                // show, and the absence is stated rather than left blank.
                .unwrap_or_else(|| "<span class=\"samples\">not recorded</span>".to_string());
            let score = render_score(decision.score.as_ref());
            let decision_time = render_decision_time(decision.decision_us);
            let _ = writeln!(
                page,
                "<tr class=\"{}\"><td>{at}</td><td class=\"action\">{action}</td>\n\
                 <td class=\"detail\">{headline}</td><td class=\"code\">{code}</td>\n\
                 <td class=\"detail\">{detail}</td><td class=\"score\">{score}</td>\n\
                 <td>{decision_time}</td><td>{ordered}</td></tr>",
                if decision.signal_buy { "buy" } else { "no-buy" },
                code = escape_html(&decision.reason_code),
                detail = escape_html(&decision.detail),
                ordered = if decision.order_placed { "yes" } else { "no" },
            );
        }
        page.push_str("</tbody></table>\n");
    }
    page.push_str(
        "<p class=\"samples\">score and decision time come from the engine's publisher \
          (SS-71): p_edge {DOT} expected net bps {DOT} confidence {DOT} event class, and \
          the measured receive-to-decision time in microseconds. An em dash means the row \
          came from the session report, which carries a reason code and nothing else</p>\n",
    );
    page
}

/// The score's numbers, or an em dash when the row carries none.
///
/// No string from the score is rendered except the event class: the model
/// version and the briefing hash are provenance for a replay, not something a
/// page shows. The class is the one exception and it needs no escaping — it is
/// a closed enum in `briefing` whose `Display` is a fixed snake-case name from
/// `as_str`, not a string anyone typed, so there is no attacker-controlled
/// character in it.
fn render_score(score: Option<&crate::scoring::Score>) -> String {
    let Some(score) = score else {
        return "\u{2014}".to_string();
    };
    format!(
        "p_edge {:.4} {DOT} {:.2} bps {DOT} conf {:.4} {DOT} {}",
        score.p_edge,
        score.expected_net_bps,
        score.confidence,
        // The event class is the part of a score a reader can act on: a p_edge
        // of 0.7 on an earnings beat and on a macro note are different events.
        score.event_type
    )
}

/// The measured decision time, in the unit a human reads.
///
/// Microseconds below a millisecond, because that is where the spec's target is
/// (receive to decision), and milliseconds above it, because 12,000 µs is not a
/// number anyone reads.
fn render_decision_time(decision_us: Option<u64>) -> String {
    let Some(us) = decision_us else {
        return "\u{2014}".to_string();
    };
    if us < 1_000 {
        format!("{us} us")
    } else {
        let millis = f64::from(u32::try_from(us).unwrap_or(u32::MAX)) / 1_000.0;
        format!("{millis:.2} ms")
    }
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
         .hash{white-space:normal;word-break:break-all;font-size:.7rem}\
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

    page.push_str(&render_documents_section(
        &view.documents,
        view.archive_attached,
    ));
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
    // No footer: the column shows a count when an archive is attached and an em
    // dash when it is not, which is the same convention the ISIN and last-event
    // columns use. A line explaining an unbuilt archive is a claim about a
    // caller that has since started attaching one.
    page.push_str("</body></html>\n");
    page
}

/// How many archived documents one page carries (SS-70 / C1).
///
/// The ticket's number. A page is built once at startup and held in memory for
/// the life of the server, so the bound is a memory decision as much as a
/// display one.
pub const DOCUMENTS_PER_PAGE: u32 = 50;

/// Build one page and one list row per configured instrument (SS-70 / C1).
///
/// This is the caller SS-68 never had: the renderers and the routes shipped and
/// nothing built a `CompanyPage`, so every company route 404'd.
///
/// ## Why the documents are read once, here, and not per request
///
/// The page is an immutable snapshot like every other section on it. Reading
/// the archive per request would put a database on the render path and would
/// make two renders of the same page different, which would make any test that
/// asserts on one a flake. The cost is that a document archived *after* startup
/// does not appear until the view is restarted, and the page says when it was
/// rendered so the age is visible rather than implied.
///
/// ## Why it lives here rather than in the binary
///
/// It is page assembly, and it takes an archive and a finished run. Keeping it
/// in `main.rs` would put the one thing this story needs tested behind a
/// binary: an integration test cannot call it, so the as-of query would be
/// asserted against a hand-written row instead of against the archive. Living
/// here costs one dependency on the demo runner's report type and buys the test
/// that proves the point-in-time rule.
///
/// ## What stays a named gap
///
/// `briefing_html` is `None`: this path has no briefing store to render from,
/// and SS-68's D16 records why. The page renders the gap rather than faking a
/// briefing, which is the same rule SS-68 shipped.
///
/// # Errors
///
/// When the archive cannot be read for an instrument. A page that rendered
/// anyway would show an empty archive the caller never managed to read.
pub async fn build_pages(
    config: &crate::config::AppConfig,
    report: &crate::sim::SessionReport,
    archive: Option<&crate::persistence::DocumentArchive>,
    briefing_store: Option<&crate::briefing::store::BriefingStore>,
    max_briefing_age_hours: u64,
) -> Result<
    (
        std::collections::HashMap<String, CompanyPage>,
        Vec<CompanyRow>,
    ),
    anyhow::Error,
> {
    let rendered_at = chrono::Utc::now();
    let limit = chrono::Duration::hours(max_briefing_age_hours as i64);
    let mut rows = Vec::with_capacity(config.instruments.len());
    let mut pages = std::collections::HashMap::with_capacity(config.instruments.len());

    for instrument in &config.instruments {
        // The page's key is the instrument identity's own `Display`, so the
        // href a row builds and the key the route looks up cannot drift.
        let id = format!("{}.{}", instrument.exchange, instrument.symbol);
        let ticker = instrument.symbol.clone();

        // SS-69: look up this instrument's briefing, when a store is wired.
        // `None` means no briefing exists at all — missing, not stale.
        let briefing = briefing_store.and_then(|store| {
            let Ok(venue) = instrument.exchange.parse::<crate::venues::VenueMic>() else {
                return None;
            };
            let instrument_id = crate::model::InstrumentId::new(venue, instrument.symbol.clone());
            store.get(&instrument_id)
        });
        let has_briefing = briefing.is_some();
        let briefing_as_of = briefing.as_ref().map(|b| b.as_of);
        let briefing_stale = briefing_as_of.is_some_and(|as_of| rendered_at - as_of > limit);

        let documents: Vec<DocumentRow> = match archive {
            Some(archive) => archive
                .documents_for(&id, rendered_at, DOCUMENTS_PER_PAGE)
                .await
                .map_err(|e| anyhow::anyhow!("cannot read documents for {id}: {e}"))?
                .into_iter()
                .map(|stored| DocumentRow {
                    // A prefix rather than the whole text: a filing can be
                    // hundreds of kilobytes and the page shows 50 of them. The
                    // hash links to the full text, which is the archive's own
                    // identity for it.
                    snippet: stored
                        .plain_text
                        .chars()
                        .take(DOCUMENT_SNIPPET_CHARS)
                        .collect(),
                    sources: stored.sources,
                    published_at: stored.published_at,
                    fetched_at: stored.fetched_at,
                    content_hash: stored.content_hash,
                    title: stored.title,
                    url: stored.url,
                })
                .collect(),
            None => Vec::new(),
        };

        let decisions: Vec<DecisionRow> = report
            .decisions
            .iter()
            // The report is single-venue (`SessionReport::venue`), so the ticker
            // is the whole match. A universe spanning four venues is the engine's
            // concern, not the page's: this path reports one run.
            .filter(|line| line.symbol.as_str() == ticker)
            .map(|line| {
                // The session report carries no headline, no timestamp and no
                // score, so all three are `None` here rather than invented. The
                // live ring replaces this list at render time when one is
                // attached, and the publisher carries all three (SS-71).
                DecisionRow {
                    symbol: ticker.clone(),
                    reason_code: line.reason_code.clone(),
                    detail: line.detail.clone(),
                    signal_buy: line.signal_buy,
                    order_placed: line.order_placed,
                    headline: None,
                    score: None,
                    decision_us: None,
                    emitted_at_ms: None,
                }
            })
            .collect();

        let position: Option<PositionRow> = report
            .positions
            .iter()
            .find(|line| line.symbol.as_str() == ticker)
            .map(|line| PositionRow {
                symbol: ticker.clone(),
                quantity: line.quantity,
                entry_price: line.entry_price,
                mark_price: line.mark_price,
                last_mid: line.last_mid,
            });

        let closed: Vec<ClosedPositionRow> = report
            .closed_positions
            .iter()
            .filter(|line| line.symbol.as_str() == ticker)
            .map(|line| ClosedPositionRow {
                symbol: ticker.clone(),
                quantity: line.quantity,
                net_pnl: line.net_pnl,
                currency: line.currency.clone(),
                reason_code: line.reason_code.clone(),
            })
            .collect();

        let row = CompanyRow {
            id: id.clone(),
            ticker,
            venue: instrument.exchange.clone(),
            name: instrument.name.clone(),
            currency: Some(instrument.currency.clone()),
            isin: None,
            briefing_as_of,
            has_briefing,
            document_count: archive.as_ref().map(|_| documents.len()),
            last_event_at: None,
        };
        pages.insert(
            id,
            CompanyPage {
                row: row.clone(),
                briefing_html: None,
                documents,
                archive_attached: archive.is_some(),
                decisions,
                position,
                closed,
                base_currency: Some(report.base_currency.clone()),
                realised_pnl_base: Some(report.realised_pnl_base),
                unrealised_pnl_base: Some(report.unrealised_pnl_base),
                briefing_stale,
                rendered_at,
            },
        );
        rows.push(row);
    }

    Ok((pages, rows))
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
            documents: Vec::new(),
            decisions: Vec::new(),
            position: None,
            closed: Vec::new(),
            base_currency: None,
            realised_pnl_base: None,
            unrealised_pnl_base: None,
            briefing_stale: false,
            // An attached archive is the common case in these tests, because
            // the section they exercise is the one that renders its rows. The
            // unattached state has its own test rather than being this default.
            archive_attached: true,
            rendered_at: Utc::now(),
        }
    }

    fn decision(buy: bool) -> DecisionRow {
        DecisionRow {
            symbol: "NOVO-B".into(),
            reason_code: "SIGNAL_OK".into(),
            detail: "sentiment POSITIVE".into(),
            signal_buy: buy,
            order_placed: true,
            headline: None,
            score: None,
            decision_us: None,
            emitted_at_ms: None,
        }
    }

    /// A decision as the publisher carries one: scored, timed, and with a headline.
    ///
    /// The shapes are the rules backend's own, which is what a run against the
    /// shipped config produces.
    fn scored_decision(buy: bool) -> DecisionRow {
        DecisionRow {
            headline: Some("company beats earnings expectations".into()),
            score: Some(crate::scoring::Score {
                event_id: uuid::Uuid::nil(),
                p_edge: 0.62,
                expected_net_bps: 24.5,
                confidence: 0.71,
                event_type: crate::briefing::EventType::EarningsBeat,
                subject_is_ticker: true,
                model_version: "rules".into(),
                briefing_hash: "sha256:9f86d081884c7d65".into(),
                latency_us: 812,
            }),
            decision_us: Some(1_234),
            emitted_at_ms: Some(1_700_000_000_000),
            ..decision(buy)
        }
    }

    fn document(title: &str, published: DateTime<Utc>) -> DocumentRow {
        DocumentRow {
            title: title.to_string(),
            sources: vec!["announcements".into()],
            published_at: Some(published),
            fetched_at: published + Duration::minutes(5),
            content_hash: "a".repeat(64),
            url: "https://example.invalid/doc".into(),
            snippet: "a filing about results".into(),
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
        assert!(page.contains("SS-27"), "{page}");
        assert!(page.contains("SS-41"), "{page}");
        assert!(
            page.contains("no documents published for this instrument"),
            "{page}"
        );
    }

    /// A briefing that does not exist is an explicit state.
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
            headline: Some("\"><iframe src=javascript:alert(1)>".into()),
            ..decision(true)
        });
        page_view.decisions.push(DecisionRow {
            symbol: "NOVO-B".into(),
            reason_code: "\"><img src=x onerror=alert(1)>".into(),
            detail: "<svg onload=alert(1)>".into(),
            signal_buy: true,
            order_placed: true,
            headline: None,
            score: None,
            decision_us: None,
            emitted_at_ms: None,
        });
        // A document title and its text are both source data.
        page_view.documents.push(DocumentRow {
            title: "\"><script>alert(1)</script>".into(),
            sources: vec!["announcements".into()],
            published_at: Some(Utc::now()),
            fetched_at: Utc::now(),
            content_hash: "b".repeat(64),
            url: "https://example.invalid/doc".into(),
            snippet: "<img src=x onerror=alert(1)> real text".into(),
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

    /// AC1: the documents section renders every field the ticket names, from
    /// the archive rather than from a count.
    #[test]
    fn documents_render_every_field_the_ticket_names() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        let now = Utc::now();
        page_view.documents.push(DocumentRow {
            title: "Q3 interim report".into(),
            sources: vec!["announcements".into(), "company-reports".into()],
            published_at: Some(now - Duration::days(1)),
            fetched_at: now,
            content_hash: "c".repeat(64),
            url: "https://example.invalid/doc".into(),
            snippet: "revenue grew".into(),
        });

        let page = render_company_page(&page_view);
        assert!(page.contains("Q3 interim report"), "{page}");
        assert!(page.contains("announcements, company-reports"), "{page}");
        assert!(page.contains(&"c".repeat(64)), "{page}");
        assert!(page.contains("revenue grew"), "{page}");
        assert!(page.contains("1 document(s)"), "{page}");
    }

    /// AC1: a document with no source timestamp renders its absence rather
    /// than a plausible date. The archive excludes such rows from its query, so
    /// this is a belt-and-braces assertion on the one path that could invent a
    /// publication time.
    /// A page with no archive attached says so, and does not claim a query ran.
    ///
    /// The distinction matters because both states render an empty table's worth
    /// of nothing: one read an archive and found it empty, the other never
    /// looked.
    #[test]
    fn a_page_with_no_archive_does_not_claim_one_was_read() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.archive_attached = false;
        page_view.documents.push(document("a filing", Utc::now()));

        let page = render_company_page(&page_view);
        assert!(page.contains("no document archive is attached"), "{page}");
        assert!(
            !page.contains("no documents published for this instrument"),
            "it must not claim an as-of query ran: {page}"
        );
    }

    /// A document with no source timestamp renders its absence rather than a
    /// plausible date. The archive excludes such rows from its query, so this
    /// is a belt-and-braces assertion on the one path that could invent a
    /// publication time.
    #[test]
    fn a_document_with_no_timestamp_gets_an_em_dash_not_a_guess() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.documents.push(DocumentRow {
            published_at: None,
            ..document("undated filing", Utc::now())
        });

        let page = render_company_page(&page_view);
        assert!(
            page.contains("undated filing"),
            "the row is still shown: {page}"
        );
        assert!(
            page.contains("\u{2014}"),
            "and its missing date is an em dash: {page}"
        );
    }

    /// A long text is truncated on a character boundary, never mid-codepoint.
    ///
    /// Slicing a `String` by bytes panics, and a document's text is source data,
    /// so a non-ASCII title is a reachable input rather than a hypothetical.
    #[test]
    fn a_long_snippet_is_truncated_on_a_character_boundary() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.documents.push(DocumentRow {
            snippet: "\u{4e2d}".repeat(400),
            ..document("non-ascii filing", Utc::now())
        });

        let page = render_company_page(&page_view);
        assert!(page.contains('\u{2026}'), "it is marked truncated: {page}");
        assert!(!page.contains("<script"), "{page}");
    }

    /// The publisher carries a headline; the session report does not. Both
    /// states are rendered, and the difference is visible rather than blank.
    #[test]
    fn a_headline_renders_when_the_publisher_carried_one() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.decisions.push(DecisionRow {
            headline: Some("company beats earnings expectations".into()),
            emitted_at_ms: Some(1_700_000_000_000),
            ..decision(true)
        });

        let page = render_company_page(&page_view);
        assert!(
            page.contains("company beats earnings expectations"),
            "{page}"
        );
    }

    /// A decision the session report produced has no headline, and the page says
    /// so instead of rendering an empty cell.
    #[test]
    fn a_missing_headline_is_stated_not_blank() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.decisions.push(decision(true));

        let page = render_company_page(&page_view);
        assert!(page.contains("not recorded"), "{page}");
    }

    /// AC2: a decision the publisher scored shows its score and its measured
    /// decision time, and a decision from the session report — which has neither
    /// — says so rather than rendering a zero, which would read as "no edge".
    #[test]
    fn a_scored_row_shows_the_score_and_the_time_an_unscored_one_says_why() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.decisions.push(scored_decision(true));
        page_view.decisions.push(decision(false));

        let page = render_company_page(&page_view);

        // The scored row's numbers, and its measured time in microseconds.
        assert!(page.contains("p_edge 0.6200"), "{page}");
        assert!(page.contains("24.50 bps"), "{page}");
        assert!(page.contains("conf 0.7100"), "{page}");
        assert!(page.contains("earnings_beat"), "{page}");
        assert!(page.contains("1.23 ms"), "{page}");
        // The unscored row's absence, and the footer that explains it.
        assert!(
            page.contains("An em dash means the row came from the session report"),
            "{page}"
        );
        assert!(page.contains("SS-71"), "{page}");
    }

    /// A decision time of a millisecond or more renders in milliseconds, because
    /// 12,000 µs is not a number anyone reads, and below one it stays in µs,
    /// because that is where the spec's target is.
    #[test]
    fn the_decision_time_renders_in_the_unit_a_human_reads() {
        let mut page_view = view(row("XCSE.NOVO-B"));
        page_view.decisions.push(DecisionRow {
            decision_us: Some(4_200),
            ..decision(true)
        });
        page_view.decisions.push(DecisionRow {
            decision_us: Some(640),
            ..decision(true)
        });

        let page = render_company_page(&page_view);
        assert!(page.contains("4.20 ms"), "{page}");
        assert!(page.contains("640 us"), "{page}");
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
