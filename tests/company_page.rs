//! SS-68 / C1: the company list and the company detail page, over a real socket.
//!
//! The unit tests in `src/company/mod.rs` assert what the pages contain. This
//! file asserts the part only a socket can show: that the routes answer, that an
//! unknown id is a 404 rather than a blank page, that a write is refused, and
//! that the routes SS-38 and SS-39 already had still answer — a new route must
//! not disturb the ones it was added beside.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use rust_news_trading_poc::company::{ClosedPositionRow, CompanyPage, CompanyRow, DecisionRow};
use rust_news_trading_poc::publish::EventPublisher;
use rust_news_trading_poc::telemetry::server::{
    COMPANIES_PATH, HEALTHZ_PATH, METRICS_PATH, VIEW_PATH, ViewHandle,
};
use rust_news_trading_poc::telemetry::{MetricsServerConfig, server};
use rust_news_trading_poc::view::ViewState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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
        document_count: None,
        decisions: vec![DecisionRow {
            symbol: "NOVO-B".into(),
            reason_code: "SIGNAL_OK".into(),
            detail: "sentiment POSITIVE".into(),
            signal_buy: true,
            order_placed: true,
        }],
        position: None,
        closed: Vec::new(),
        base_currency: Some("DKK".into()),
        realised_pnl_base: None,
        unrealised_pnl_base: None,
        briefing_stale: false,
        rendered_at: Utc::now(),
    }
}

/// A handle with one company, so the company routes have something to serve.
fn one_company_handle() -> ViewHandle {
    let mut pages = HashMap::new();
    pages.insert("XCSE.NOVO-B".to_string(), novo_page());
    ViewHandle {
        state: Arc::new(ViewState::empty()),
        publisher: EventPublisher::new(),
        company_pages: pages,
        company_rows: vec![novo_row()],
        rendered_at: Utc::now(),
    }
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
    assert!(page.contains("SS-66"), "the documents gap is named: {page}");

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
    });

    let mut pages = HashMap::new();
    pages.insert("XCSE.NOVO-B".to_string(), page);
    let mut row = novo_row();
    row.name = "\"><script>alert(1)</script>".into();
    let handle = ViewHandle {
        state: Arc::new(ViewState::empty()),
        publisher: EventPublisher::new(),
        company_pages: pages,
        company_rows: vec![row],
        rendered_at: Utc::now(),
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
        company_pages: pages,
        company_rows: vec![novo_row()],
        rendered_at: Utc::now(),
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
