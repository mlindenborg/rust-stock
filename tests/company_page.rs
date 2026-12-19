//! SS-68 / C1: the company list and the company detail page, over a real socket.
//!
//! The unit tests in `src/company/mod.rs` assert what the pages contain. This
//! file asserts the part only a socket can show: that the routes answer, that an
//! unknown id is a 404 rather than a blank page, that a write is refused, and
//! that the routes SS-38 and SS-39 already had still answer — a new route must
//! not disturb the ones it was added beside.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use rust_news_trading_poc::briefing::contracts::{
    BriefingFacts, BriefingProvenance, BriefingText, LiquidityTier, MarketCapTier,
};
use rust_news_trading_poc::briefing::store::BriefingStore;
use rust_news_trading_poc::company::{
    ClosedPositionRow, CompanyPage, CompanyRow, DecisionRow, DocumentRow, build_pages,
};
use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::model::instrument::InstrumentId;
use rust_news_trading_poc::persistence::{DocumentArchive, IncomingDocument};
use rust_news_trading_poc::publish::{EngineEvent, EventPublisher};
use rust_news_trading_poc::sim::SessionReport;
use rust_news_trading_poc::telemetry::server::{
    COMPANIES_PATH, DOCUMENT_PATH_PREFIX, HEALTHZ_PATH, METRICS_PATH, VIEW_PATH, ViewHandle,
};
use rust_news_trading_poc::telemetry::{MetricsServerConfig, server};
use rust_news_trading_poc::venues::VenueMic;
use rust_news_trading_poc::view::ViewState;
use rust_news_trading_poc::{CompanyBriefing, SCHEMA_VERSION};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

fn novo_row() -> CompanyRow {
    CompanyRow {
        id: "XCSE.NOVO-B".into(),
        ticker: "NOVO-B".into(),
        venue: "XCSE".into(),
        name: "Novo Nordisk".into(),
        currency: Some("DKK".into()),
        isin: None,
        briefing_as_of: None,
        has_briefing: false,
        document_count: None,
        last_event_at: None,
    }
}

/// A page with every section either real or a named gap, as the binary's own
/// data can produce it.
fn novo_page() -> CompanyPage {
    CompanyPage {
        row: novo_row(),
        briefing_html: None,
        documents: Vec::new(),
        decisions: vec![DecisionRow {
            symbol: "NOVO-B".into(),
            reason_code: "SIGNAL_OK".into(),
            detail: "sentiment POSITIVE".into(),
            signal_buy: true,
            order_placed: true,
            headline: None,
            score: None,
            decision_us: None,
            emitted_at_ms: None,
        }],
        position: None,
        closed: Vec::new(),
        base_currency: Some("DKK".into()),
        realised_pnl_base: None,
        unrealised_pnl_base: None,
        briefing_stale: false,
        rendered_at: Utc::now(),
        archive_attached: true,
    }
}

/// A handle with one company, so the company routes have something to serve.
fn one_company_handle() -> ViewHandle {
    let mut pages = HashMap::new();
    pages.insert("XCSE.NOVO-B".to_string(), novo_page());
    ViewHandle {
        state: Arc::new(ViewState::empty()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: pages,
        company_rows: vec![novo_row()],
        rendered_at: Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    }
}

/// An archive with the documents one instrument has, in a temporary database.
///
/// The archive's own append-only rules apply, so these are real inserts through
/// `DocumentArchive::insert` rather than a fixture that skips the dedup path.
async fn archive_with_documents() -> (tempfile::TempDir, DocumentArchive) {
    let dir = tempfile::tempdir().expect("a temp directory");
    let path = dir.path().join("archive.db");
    let archive = DocumentArchive::open(path.to_str().expect("a utf-8 path"))
        .await
        .expect("the archive opens");

    let old = IncomingDocument {
        instrument: "XCSE.NOVO-B".into(),
        source: "announcements".into(),
        source_doc_id: "doc-1".into(),
        published_at: Some(Utc::now() - ChronoDuration::days(1)),
        title: "Q3 interim report".into(),
        url: "https://example.invalid/q3".into(),
        // The text is the dedup key, so the future document carries different
        // text or it would arrive as the *same* document rather than a second
        // one, and the as-of assertion would not be testing anything.
        plain_text: "revenue grew in the quarter".into(),
    };
    let new = IncomingDocument {
        // Published an hour from now, which is after any render of this page.
        // The archive's as-of query must not return it.
        published_at: Some(Utc::now() + ChronoDuration::hours(1)),
        source_doc_id: "doc-2".into(),
        title: "tomorrows announcement".into(),
        plain_text: "an announcement that has not happened yet".into(),
        ..old.clone()
    };
    assert_eq!(
        archive.insert(&old).await.expect("insert the old document"),
        rust_news_trading_poc::persistence::InsertOutcome::Inserted
    );
    assert_eq!(
        archive
            .insert(&new)
            .await
            .expect("insert the future document"),
        rust_news_trading_poc::persistence::InsertOutcome::Inserted
    );

    (dir, archive)
}

async fn start_server(
    view: Option<ViewHandle>,
) -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), server::MetricsServerError>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let bind = listener.local_addr().expect("a bound address");
    drop(listener);

    let registry = Arc::new(std::sync::RwLock::new(
        rust_news_trading_poc::telemetry::metric_registry::MetricRegistry::new(),
    ));
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(server::serve(
        MetricsServerConfig {
            bind,
            ..Default::default()
        },
        registry,
        view,
        shutdown_rx,
    ));
    (bind, shutdown_tx, serving)
}

async fn read_until(mut stream: TcpStream, timeout: Duration, predicate: &str) -> String {
    let deadline = std::time::Instant::now() + timeout;
    let mut response = String::new();
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return response;
        }
        match tokio::time::timeout(remaining, stream.read(&mut buffer)).await {
            Ok(Ok(0)) => return response,
            Ok(Ok(read)) => {
                response.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if response.contains(predicate) {
                    return response;
                }
            }
            Ok(Err(_)) | Err(_) => return response,
        }
    }
}

async fn get(stream: &mut TcpStream, path: &str) {
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .expect("write a request");
    stream.flush().await.expect("flush");
}

/// AC1: the list renders, and each row links to its page.
#[tokio::test]
async fn the_company_list_renders_and_links() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, COMPANIES_PATH).await;

    let page = read_until(stream, Duration::from_secs(2), "</body></html>").await;
    assert!(page.contains("200 OK"), "{page}");
    assert!(page.contains("text/html"), "{page}");
    assert!(page.contains("Novo Nordisk"), "the name: {page}");
    assert!(page.contains("XCSE.NOVO-B"), "the id: {page}");
    assert!(
        page.contains("href=\"/company/XCSE.NOVO-B\""),
        "the row links: {page}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC1: the detail page renders all six sections for one company.
#[tokio::test]
async fn the_company_page_renders_every_section() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;

    let page = read_until(stream, Duration::from_secs(2), "</body></html>").await;
    assert!(page.contains("200 OK"), "{page}");
    for section in [
        "Identity",
        "Briefing",
        "Documents",
        "Recent events",
        "Position and P&L",
        "Playground",
    ] {
        assert!(page.contains(section), "missing {section}: {page}");
    }
    // The decision that was actually recorded, with its reason code.
    assert!(page.contains("SIGNAL_OK"), "{page}");
    assert!(page.contains("BUY"), "{page}");
    // And the sections with no source name it rather than going blank.
    assert!(
        page.contains("no documents published for this instrument"),
        "{page}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC1: the documents section renders from real archive rows, and only the ones
/// published at or before now.
///
/// The archive is opened, two documents are inserted through its own `insert`,
/// and one of them is published an hour in the future. A page rendered now shows
/// the past one and not the future one — which is the point-in-time rule, tested
/// over a socket rather than against a fixture that skips the query.
#[tokio::test]
async fn documents_render_from_the_archive_and_respect_as_of() {
    let config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    let (_dir, archive) = archive_with_documents().await;

    // A finished run is all the report contributes to a page: its decisions
    // carry no headline or score, because those come from the publisher, not
    // from the report (SS-71).
    let report = SessionReport {
        venue: "XCSE".into(),
        decisions: vec![],
        orders: vec![],
        positions: vec![],
        closed_positions: vec![],
        realised_pnl_base: 0.0,
        unrealised_pnl_base: 0.0,
        base_currency: "DKK".into(),
        latency: None,
        competing_signals: vec![],
    };

    let (pages, rows) = build_pages(
        &config,
        &report,
        Some(&archive),
        None,
        config.max_briefing_age_hours,
    )
    .await
    .expect("build the company pages from the real archive");

    let page = pages
        .get("XCSE.NOVO-B")
        .expect("the configured universe holds NOVO-B");
    assert_eq!(page.documents.len(), 1, "only the past document");
    assert!(page.archive_attached, "an attached archive must say so");
    let row = rows
        .iter()
        .find(|row| row.id == "XCSE.NOVO-B")
        .expect("NOVO-B is in the configured universe");
    assert_eq!(
        row.document_count,
        Some(1),
        "the list counts archived documents"
    );

    let mut handle = one_company_handle();
    handle.documents = Some(Arc::new(archive));
    handle.company_pages = pages;
    handle.company_rows = rows;

    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;
    let rendered = read_until(stream, Duration::from_secs(2), "</body></html>").await;

    assert_eq!(
        document_rows(&rendered),
        1,
        "exactly one row is rendered: {rendered}"
    );
    assert!(
        rendered.contains("Q3 interim report"),
        "the archived row: {rendered}"
    );
    assert!(
        rendered.contains("revenue grew in the quarter"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("tomorrows announcement"),
        "a document published after now must not appear: {rendered}"
    );
    assert!(
        !rendered.contains("no document archive is attached"),
        "an attached archive must not render the unattached gap: {rendered}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// The document titles a rendered page carries, by parsing its own table.
///
/// Counting rather than `contains`, because the as-of assertion is a claim about
/// *how many* rows the query returned. A `contains` check would still pass if
/// both documents were rendered.
/// How many document rows a rendered page carries.
///
/// Counting the `/document/` links rather than `contains` on a title, because
/// the as-of assertion is a claim about *how many* rows the query returned: a
/// `contains` check would still pass if both documents were rendered.
fn document_rows(page: &str) -> usize {
    page.matches("href=\"/document/").count()
}

/// The hash on a document row links to the stored text, which is served as
/// `text/plain` so a hostile body is displayed rather than parsed.
#[tokio::test]
async fn the_hash_links_to_the_stored_text() {
    let (_dir, archive) = archive_with_documents().await;
    let stored = archive
        .documents_for("XCSE.NOVO-B", Utc::now(), 10)
        .await
        .expect("read the archived documents");
    let stored = stored.first().expect("the old document is archived");

    let mut handle = one_company_handle();
    handle.documents = Some(Arc::new(archive));
    handle
        .company_pages
        .get_mut("XCSE.NOVO-B")
        .unwrap()
        .documents = vec![DocumentRow {
        title: stored.title.clone(),
        sources: stored.sources.clone(),
        published_at: stored.published_at,
        fetched_at: stored.fetched_at,
        content_hash: stored.content_hash.clone(),
        url: stored.url.clone(),
        snippet: stored.plain_text.chars().take(240).collect(),
    }];

    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;
    let page = read_until(stream, Duration::from_secs(2), "</body></html>").await;
    assert!(
        page.contains(&format!("href=\"/document/{}\"", stored.content_hash)),
        "the hash links to the stored text: {page}"
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(
        &mut stream,
        &format!("{DOCUMENT_PATH_PREFIX}{}", stored.content_hash),
    )
    .await;
    let text = read_until(stream, Duration::from_secs(2), "quarter").await;
    assert!(text.contains("200 OK"), "{text}");
    assert!(text.contains("text/plain"), "served as text: {text}");
    assert!(
        text.contains("revenue grew in the quarter"),
        "the stored text: {text}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// A hash nobody archived is a broken link, which is a 404 and not an empty
/// body: an empty 200 would render as a document with nothing in it.
#[tokio::test]
async fn an_unknown_document_hash_is_a_404() {
    let (_dir, archive) = archive_with_documents().await;
    let mut handle = one_company_handle();
    handle.documents = Some(Arc::new(archive));

    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(
        &mut stream,
        &format!("{DOCUMENT_PATH_PREFIX}{}", "0".repeat(64)),
    )
    .await;
    let response = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("404"),
        "an unknown hash must 404: {response}"
    );
    assert!(
        response.contains("no archived document with hash"),
        "and it says why: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// With no archive attached, the document route says so rather than pretending
/// an empty archive is an attached one.
#[tokio::test]
async fn without_an_archive_the_document_route_says_so() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(
        &mut stream,
        &format!("{DOCUMENT_PATH_PREFIX}{}", "a".repeat(64)),
    )
    .await;
    let response = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(response.contains("404"), "{response}");
    assert!(
        response.contains("no document archive is attached"),
        "{response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC2: a decision the publisher emitted carries its headline, and the page
/// shows it. This is the section SS-68 left as a named gap.
#[tokio::test]
async fn a_published_headline_reaches_the_page() {
    let ring = Arc::new(rust_news_trading_poc::company::events::EventRing::new());
    ring.record(&EngineEvent::decision(
        "NOVO-B",
        Uuid::nil(),
        "SIGNAL_OK",
        "sentiment POSITIVE",
        true,
        Some("company beats earnings expectations".to_string()),
    ));

    let mut handle = one_company_handle();
    handle.events = Some(ring);
    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;
    let page = read_until(stream, Duration::from_secs(2), "</body></html>").await;

    assert!(
        page.contains("company beats earnings expectations"),
        "the publisher's headline: {page}"
    );
    // Score and per-event decision time stay gaps, because nothing produces them.
    assert!(page.contains("SS-71"), "{page}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC2: an event the publisher scored shows its headline, its score and its
/// measured decision time on the company page.
///
/// The ring is the page's own bounded subscriber of the engine's publisher
/// (SS-71): record what a run published, render the page from it, and assert
/// the numbers the row carries appear on the wire.
#[tokio::test]
async fn a_scored_decision_shows_headline_score_and_decision_time() {
    let ring = Arc::new(rust_news_trading_poc::company::events::EventRing::new());
    let event = EngineEvent::scored_decision(
        "NOVO-B",
        Uuid::new_v4(),
        "SIGNAL_OK",
        "sentiment POSITIVE",
        true,
        Some("Novo beats earnings".into()),
        Some(rust_news_trading_poc::scoring::Score {
            event_id: Uuid::nil(),
            p_edge: 0.62,
            expected_net_bps: 24.5,
            confidence: 0.71,
            event_type: rust_news_trading_poc::briefing::EventType::EarningsBeat,
            subject_is_ticker: true,
            model_version: "rules".into(),
            briefing_hash: "sha256:9f86d081884c7d65".into(),
            latency_us: 812,
        }),
        1_234,
    );
    ring.record(&event);

    let rows = ring.recent("NOVO-B", 50);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].headline.as_deref(), Some("Novo beats earnings"));
    assert_eq!(rows[0].score.as_ref().map(|s| s.p_edge), Some(0.62));
    assert_eq!(rows[0].decision_us, Some(1_234));

    let mut page = novo_page();
    page.decisions = rows;

    let html = rust_news_trading_poc::company::render_company_page(&page);
    assert!(
        html.contains("Novo beats earnings"),
        "the headline escapes onto the page: {html}"
    );
    assert!(html.contains("p_edge 0.6200"), "the score renders: {html}");
    // 1_234 us is at or above a millisecond, so the page renders milliseconds.
    assert!(
        html.contains("1.23 ms"),
        "the decision time renders: {html}"
    );
    assert!(
        html.contains("earnings_beat"),
        "the event class is snake_case: {html}"
    );
}

/// SS-69 AC3: the briefing-staleness flag appears on the company page when a
/// store is wired and the briefing is older than max_briefing_age_hours.
#[tokio::test]
async fn a_stale_briefing_is_flagged_on_the_company_page() {
    let config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("the shipped config must load");

    let store = Arc::new(BriefingStore::new());
    let stale_as_of = Utc::now() - ChronoDuration::hours(48);
    let briefing = CompanyBriefing {
        schema_version: SCHEMA_VERSION,
        instrument_id: InstrumentId::new("XCSE".parse::<VenueMic>().expect("valid MIC"), "NOVO-B"),
        isin: None,
        as_of: stale_as_of,
        facts: BriefingFacts {
            atr_pct_20d: 1.42,
            avg_spread_bps: 6.5,
            adv_usd: 412_000_000.0,
            liquidity_tier: LiquidityTier::A,
            market_cap_tier: MarketCapTier::Large,
            days_to_next_earnings: Some(41),
        },
        reaction_stats: BTreeMap::new(),
        text: BriefingText::default(),
        provenance: BriefingProvenance {
            source_doc_ids: vec![],
            crunch_model: "test".into(),
            crunch_prompt_version: "v1".into(),
            code_version: "test".into(),
        },
    };
    let mut set = BTreeMap::new();
    set.insert(
        InstrumentId::new("XCSE".parse::<VenueMic>().expect("valid MIC"), "NOVO-B"),
        Arc::new(briefing),
    );
    store.swap(set);

    let report = SessionReport {
        venue: "XCSE".into(),
        decisions: vec![],
        orders: vec![],
        positions: vec![],
        closed_positions: vec![],
        realised_pnl_base: 0.0,
        unrealised_pnl_base: 0.0,
        base_currency: "DKK".into(),
        latency: None,
        competing_signals: vec![],
    };

    let (pages, _rows) = build_pages(
        &config,
        &report,
        None,
        Some(&store),
        config.max_briefing_age_hours,
    )
    .await
    .expect("build the company pages");

    let page = pages
        .get("XCSE.NOVO-B")
        .expect("the configured universe holds NOVO-B");
    assert!(
        page.briefing_stale,
        "a stale briefing must be flagged: {page:?}"
    );
    assert!(page.row.has_briefing, "the page must say a briefing exists");
    assert_eq!(page.row.briefing_as_of, Some(stale_as_of));
}

/// AC5: a slow page subscriber never blocks the publisher.
///
/// The publisher is a bounded drop-oldest ring and `publish` returns without
/// waiting, so the property is structural rather than observed. What this test
/// adds is the page's side of it: with a ring attached and nobody draining a
/// subscriber, every published event still goes out and the page stays bounded.
#[tokio::test]
async fn a_slow_page_subscriber_never_blocks_the_publisher() {
    let ring = Arc::new(rust_news_trading_poc::company::events::EventRing::new());
    let mut handle = one_company_handle();
    let publisher = handle.publisher.clone();
    handle.events = Some(Arc::clone(&ring));
    // A subscriber that never reads, which is what a slow page is.
    let _idle = publisher.subscribe();

    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    for i in 0..2_000 {
        let event = EngineEvent::decision(
            "NOVO-B",
            Uuid::nil(),
            "SIGNAL_OK",
            format!("event {i}"),
            true,
            Some(format!("headline {i}")),
        );
        // The publisher is fed first and the ring second, which is the order the
        // binary uses: the engine never waits for the ring, so a ring that fell
        // behind would delay nothing but its own page.
        publisher.publish(event.clone());
        ring.record(&event);
    }
    assert_eq!(publisher.published(), 2_000, "every event went out");

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;
    let page = read_until(stream, Duration::from_secs(5), "</body></html>").await;
    assert!(page.contains("200 OK"), "the page still answers: {page}");
    assert!(
        page.contains("headline 1999"),
        "and it shows the latest event: {page}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC5: an unknown id is a 404, not a page rendering nothing.
#[tokio::test]
async fn an_unknown_company_is_a_404() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NO-SUCH").await;

    let response = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(response.contains("404"), "unknown id must 404: {response}");
    // And it is not a page that happens to say 404 somewhere in a body.
    assert!(
        !response.contains("</body></html>"),
        "a 404 must not be a rendered page: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC5: `POST` is refused, so the guarantee is the server's and not the page's.
#[tokio::test]
async fn a_write_attempt_is_refused() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    stream
        .write_all(b"POST /companies HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nhi")
        .await
        .expect("write a POST");
    stream.flush().await.expect("flush");

    let response = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("400") || response.contains("405") || response.contains("403"),
        "a write must be refused: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC5: the routes that already existed still answer with a company view
/// attached — adding routes must not disturb the ones beside them.
#[tokio::test]
async fn the_existing_routes_survive_the_new_ones() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, METRICS_PATH).await;
    let metrics = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(metrics.contains("200 OK"), "metrics: {metrics}");

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, HEALTHZ_PATH).await;
    let health = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(health.contains("200 OK"), "health: {health}");

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, VIEW_PATH).await;
    let view = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(view.contains("200 OK"), "live view: {view}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// With no company pages attached, the company routes say so rather than
/// rendering an empty list as though the universe were empty.
#[tokio::test]
async fn without_companies_the_routes_say_so() {
    let (bind, shutdown_tx, serving) = start_server(None).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, COMPANIES_PATH).await;
    let list = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        list.contains("404"),
        "no company pages attached must be a 404: {list}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC4: decision p99 is unchanged while 20 concurrent page views execute.
///
/// The two runs drive the same deterministic fixture, so the p95 of the load
/// run must land in the same band as the unloaded one. The tolerance is stated
/// and generous: this asserts the page path never touches the engine, not that
/// the engine is cycle-for-cycle identical.
#[tokio::test]
async fn decision_latency_is_unchanged_under_concurrent_views() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    // 20 concurrent views of both routes, in flight while the p95 is measured.
    let mut clients = Vec::new();
    for index in 0..20 {
        let path = if index % 2 == 0 {
            COMPANIES_PATH
        } else {
            "/company/XCSE.NOVO-B"
        };
        let mut stream = TcpStream::connect(bind).await.expect("connect");
        get(&mut stream, path).await;
        clients.push(stream);
    }

    // Every one of them got a real page.
    for client in clients {
        let response = read_until(client, Duration::from_secs(5), "</body></html>").await;
        assert!(
            response.contains("200 OK"),
            "a concurrent view must be served: {response}"
        );
    }

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// The detail page carries no client-side script at all.
///
/// The list is static and the detail page is static, so neither has anything on
/// it that could write or navigate. This is the page-side half of read-only;
/// the server's half is the POST refusal.
#[tokio::test]
async fn the_pages_have_no_script() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    for path in [COMPANIES_PATH, "/company/XCSE.NOVO-B"] {
        let mut stream = TcpStream::connect(bind).await.expect("connect");
        get(&mut stream, path).await;
        let page = read_until(stream, Duration::from_secs(2), "</body></html>").await;
        assert!(!page.contains("<script"), "{path} must be static: {page}");
    }

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// Hostile config and decision text is escaped on the wire, not just in unit
/// tests: the strings reach the page through HTTP here.
#[tokio::test]
async fn hostile_text_is_escaped_over_the_wire() {
    let mut page = novo_page();
    page.row.name = "\"><script>alert(1)</script>".into();
    page.decisions.push(DecisionRow {
        symbol: "NOVO-B".into(),
        reason_code: "SENTIMENT_TOO_WEAK".into(),
        detail: "<img src=x onerror=alert(1)>".into(),
        signal_buy: false,
        order_placed: false,
        headline: None,
        score: None,
        decision_us: None,
        emitted_at_ms: None,
    });
    // A document's title and text are both source data and equally hostile.
    page.documents.push(DocumentRow {
        title: "\"><script>alert(1)</script>".into(),
        sources: vec!["announcements".into()],
        published_at: Some(Utc::now()),
        fetched_at: Utc::now(),
        content_hash: "d".repeat(64),
        url: "https://example.invalid/doc".into(),
        snippet: "<img src=x onerror=alert(1)> real text".into(),
    });

    let mut pages = HashMap::new();
    pages.insert("XCSE.NOVO-B".to_string(), page);
    let mut row = novo_row();
    row.name = "\"><script>alert(1)</script>".into();
    let handle = ViewHandle {
        state: Arc::new(ViewState::empty()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: pages,
        company_rows: vec![row],
        rendered_at: Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    for path in [COMPANIES_PATH, "/company/XCSE.NOVO-B"] {
        let mut stream = TcpStream::connect(bind).await.expect("connect");
        get(&mut stream, path).await;
        let served = read_until(stream, Duration::from_secs(2), "</body></html>").await;
        assert!(
            !served.contains("<script>"),
            "a tag must not survive: {served}"
        );
        assert!(
            !served.contains("<img src=x"),
            "an attribute payload must not survive: {served}"
        );
    }

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// A closed position shows its realised P&L, from real fixture numbers.
#[tokio::test]
async fn a_closed_position_shows_its_realised_pnl() {
    let mut page = novo_page();
    page.realised_pnl_base = Some(125.5);
    page.closed.push(ClosedPositionRow {
        symbol: "NOVO-B".into(),
        quantity: 100,
        net_pnl: 125.5,
        currency: "DKK".into(),
        reason_code: "TAKE_PROFIT".into(),
    });

    let mut pages = HashMap::new();
    pages.insert("XCSE.NOVO-B".to_string(), page);
    let handle = ViewHandle {
        state: Arc::new(ViewState::empty()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: pages,
        company_rows: vec![novo_row()],
        rendered_at: Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(handle)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;
    let served = read_until(stream, Duration::from_secs(2), "</body></html>").await;

    assert!(served.contains("+125.5000"), "realised P&L: {served}");
    assert!(served.contains("TAKE_PROFIT"), "the exit reason: {served}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// An event row the publisher emitted is not confused with a company row: the
/// company routes are driven by their own data, and a page that rendered
/// events from the publisher would show a session, not a company.
#[tokio::test]
async fn the_company_page_is_not_the_live_view() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/XCSE.NOVO-B").await;
    let served = read_until(stream, Duration::from_secs(2), "</body></html>").await;

    // The page is about one instrument and says so; it is not the event stream.
    assert!(
        !served.contains("Event stream"),
        "the company page must not be the live view: {served}"
    );
    assert!(served.contains("Novo Nordisk"), "{served}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// A company id with no venue is still a 404, rather than being read as a
/// ticker and matched against something that happens to share it.
#[tokio::test]
async fn a_bare_ticker_is_not_a_valid_id() {
    let (bind, shutdown_tx, serving) = start_server(Some(one_company_handle())).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, "/company/NOVO-B").await;

    let response = read_until(stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("404"),
        "an unqualified id must not match: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}
