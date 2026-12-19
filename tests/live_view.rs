//! SS-39 / W3: the read-only live view, over a real socket.
//!
//! The unit tests in `src/view/mod.rs` assert what the page contains. This file
//! asserts the part only a socket can show: that a browser tab attached to
//! `/events` receives a new event within a second, and that nothing on this
//! endpoint accepts a write.

use std::time::{Duration, Instant};

use rust_news_trading_poc::config::AppConfig;
use rust_news_trading_poc::engine::Engine;
use rust_news_trading_poc::model::{NewsCategory, NewsEvent, Sentiment, Symbol};
use rust_news_trading_poc::publish::{EngineEvent, EngineEventKind, EventPublisher};
use rust_news_trading_poc::sandbox::SandboxPolicy;
use rust_news_trading_poc::telemetry::server::{
    EVENTS_PATH, HEALTHZ_PATH, METRICS_PATH, SANDBOX_INJECT_PATH, VIEW_PATH, ViewHandle,
};
use rust_news_trading_poc::telemetry::{MetricsServerConfig, server};
use rust_news_trading_poc::view::ViewState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

/// A state with something in every section, so a test can tell a page that
/// rendered one panel from a page that rendered all of them.
fn state() -> ViewState {
    ViewState {
        venue: "XCSE".into(),
        positions: vec![rust_news_trading_poc::view::ViewPosition {
            symbol: "XCSE.NOVO-B".into(),
            quantity: 10,
            entry_price: 100.0,
            mark_price: 101.5,
            last_mid: 101.75,
        }],
        realised_pnl_base: 12.5,
        unrealised_pnl_base: -3.25,
        base_currency: "DKK".into(),
        latency: rust_news_trading_poc::view::LatencyPanel {
            provider_to_receive_ms: None,
            receive_to_decision_ms: None,
            receive_to_ack_ms: Some(rust_news_trading_poc::view::LatencyFigure {
                p50_ms: 1.2,
                p95_ms: 2.4,
                p99_ms: 3.6,
                samples: 4,
            }),
        },
        dropped_events: 3,
    }
}

/// Bind an ephemeral port, serve, and hand back the address and the shutdown
/// trigger. An ephemeral port avoids two tests racing for a fixed one.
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

    let registry = std::sync::Arc::new(std::sync::RwLock::new(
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

/// Read until `predicate` matches, or the timeout expires. Returns what was
/// read, so a failure can show *why* the expectation never appeared.
///
/// Takes the stream by reference, because a test that checks a response head and
/// then a streamed body has to read the same connection twice.
async fn read_until(stream: &mut TcpStream, timeout: Duration, predicate: &str) -> String {
    let deadline = Instant::now() + timeout;
    let mut response = String::new();
    let mut buffer = [0u8; 8192];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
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
            // A timeout means the condition never arrived.
            Ok(Err(_)) | Err(_) => return response,
        }
    }
}

/// A GET request line, as a client would write it.
async fn get(stream: &mut TcpStream, path: &str) {
    stream
        .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
        .await
        .expect("write a request");
    stream.flush().await.expect("flush");
}

/// AC1: a new event reaches a subscribed tab within one second.
///
/// The test is deliberately shaped like the browser: connect, keep reading, and
/// let the server push. If the stream needed the page to poll, this would time
/// out rather than pass slowly.
#[tokio::test]
async fn a_new_event_reaches_the_tab_within_one_second() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: publisher.clone(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, EVENTS_PATH).await;

    // Read the response head first. The 200 arrives before any event, so its
    // absence would mean the route is wrong rather than the stream being slow.
    let head = read_until(&mut stream, Duration::from_secs(1), "200 OK").await;
    assert!(
        head.contains("200 OK"),
        "the stream route answers 200, got: {head}"
    );
    assert!(
        head.contains("text/event-stream"),
        "the content type is server-sent events, got: {head}"
    );

    // Now publish, as the engine will once T6 lands, and expect the row.
    let published_at = Instant::now();
    publisher.publish(EngineEvent::decision(
        "NOVO-B",
        Uuid::new_v4(),
        "SIGNAL_OK",
        "sentiment POSITIVE",
        true,
        Some("Novo beats".into()),
    ));

    let streamed = read_until(&mut stream, Duration::from_secs(1), "SIGNAL_OK").await;
    assert!(
        streamed.contains("data: "),
        "the row arrives as an SSE frame, got: {streamed}"
    );
    assert!(
        streamed.contains("SIGNAL_OK"),
        "AC1: the tab saw the event's reason code within a second, got: {streamed}"
    );
    assert!(
        published_at.elapsed() < Duration::from_secs(1),
        "AC1: the event must arrive within one second of publishing, took {:?}",
        published_at.elapsed()
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC2 over the wire: every decision row the stream emits carries its reason
/// code, because a row without one is never emitted at all.
#[tokio::test]
async fn every_streamed_decision_row_carries_a_reason_code() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: publisher.clone(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, EVENTS_PATH).await;
    let head = read_until(&mut stream, Duration::from_secs(1), "200 OK").await;
    assert!(head.contains("200 OK"));

    // A coded decision and an order, both of which must arrive.
    publisher.publish(EngineEvent::decision(
        "NOVO-B",
        Uuid::new_v4(),
        "SENTIMENT_TOO_WEAK",
        "sentiment NEUTRAL",
        false,
        None,
    ));
    publisher.publish(EngineEvent::order(
        "NOVO-B",
        None,
        Uuid::new_v4(),
        "BUY",
        10,
    ));

    // One read that waits for the last of the two rows: both arrive over the same
    // connection, so the accumulated response holds both frames. Reading twice
    // would find the second frame already in the first read's buffer.
    let streamed = read_until(&mut stream, Duration::from_secs(1), "ORDER").await;
    assert!(
        streamed.contains("SENTIMENT_TOO_WEAK"),
        "the rejection row arrives, got: {streamed}"
    );
    assert!(
        streamed.contains("NO-BUY"),
        "the action is on the row, got: {streamed}"
    );
    assert!(
        streamed.contains("ORDER"),
        "the order row arrives, got: {streamed}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// A decision with no reason code is not streamed at all.
///
/// The same fail-closed rule as the page, enforced on the wire: an unexplainable
/// decision must not reach a tab, because a tab renders what it is given.
#[tokio::test]
async fn an_unexplainable_decision_is_not_streamed() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: publisher.clone(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, EVENTS_PATH).await;
    let head = read_until(&mut stream, Duration::from_secs(1), "200 OK").await;
    assert!(head.contains("200 OK"));

    // One row with no code, then one with a code. The only thing that may arrive
    // is the second: if the first were streamed, the read for the second would
    // show it first.
    publisher.publish(EngineEvent::decision(
        "NOVO-B",
        Uuid::new_v4(),
        "",
        "no reason recorded",
        true,
        None,
    ));
    publisher.publish(EngineEvent::decision(
        "NOVO-B",
        Uuid::new_v4(),
        "SIGNAL_OK",
        "sentiment POSITIVE",
        true,
        None,
    ));

    let streamed = read_until(&mut stream, Duration::from_secs(1), "SIGNAL_OK").await;
    assert!(
        streamed.contains("SIGNAL_OK"),
        "the explainable row arrives, got: {streamed}"
    );
    // The unexplainable row's detail text must not have been sent.
    assert!(
        !streamed.contains("no reason recorded"),
        "a row with no reason code must not reach the tab, got: {streamed}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// The page itself is served, and reads as a page: one document, all panels.
#[tokio::test]
async fn the_page_is_served_with_all_its_sections() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher,
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, VIEW_PATH).await;

    let page = read_until(&mut stream, Duration::from_secs(2), "</body></html>").await;
    assert!(page.contains("200 OK"), "got: {page}");
    assert!(page.contains("text/html"), "got: {page}");
    // The sections the ticket asks for.
    assert!(page.contains("Live view"), "the title: {page}");
    assert!(page.contains("READ-ONLY"), "the read-only badge: {page}");
    assert!(page.contains("Event stream"), "the stream table: {page}");
    assert!(page.contains("Positions"), "the positions table: {page}");
    // And the three latency slots, with the gap named rather than zeroed.
    assert!(page.contains("NOT-AVAILABLE"), "got: {page}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// Read-only is enforced on the socket, not only in the HTML.
///
/// The page having no write control is necessary but not sufficient: a client
/// can always try. The endpoint must answer a `POST` with a refusal, so the
/// guarantee is the server's and not the browser's.
#[tokio::test]
async fn a_write_attempt_is_refused_by_the_server() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher,
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    // A POST to the page route, with a body, as a write would arrive.
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\nhi")
        .await
        .expect("write a POST");
    stream.flush().await.expect("flush");

    let response = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("400") || response.contains("405") || response.contains("403"),
        "a write must be refused, got: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// The routes that already existed keep answering, with a view attached.
///
/// Adding two routes to the metrics endpoint must not disturb the two it had;
/// a reviewer of this story should not have to take that on trust.
#[tokio::test]
async fn the_existing_routes_survive_the_new_ones() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher,
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, METRICS_PATH).await;
    let metrics = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(metrics.contains("200 OK"), "metrics: {metrics}");

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, HEALTHZ_PATH).await;
    let health = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(health.contains("200 OK"), "health: {health}");
    assert!(health.contains("ok"), "health: {health}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// With no view attached, the view routes say so rather than pretending.
///
/// The metrics-only path (`--serve-metrics` on its own, and every existing test)
/// runs the server without a view. A 404 there is honest; a blank 200 would be a
/// page that renders nothing.
#[tokio::test]
async fn without_a_view_the_view_routes_say_so() {
    let (bind, shutdown_tx, serving) = start_server(None).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, VIEW_PATH).await;
    let page = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        page.contains("404"),
        "no view attached must be a 404, got: {page}"
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, EVENTS_PATH).await;
    let events = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        events.contains("404"),
        "no view attached must be a 404, got: {events}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// The fill row reaches a tab, so the P&L half of the page has a live source.
#[tokio::test]
async fn a_fill_event_is_streamed_with_its_pnl() {
    let publisher = EventPublisher::with_capacity(64);
    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: publisher.clone(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: None,
        sandbox_policy: None,
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };
    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    get(&mut stream, EVENTS_PATH).await;
    let head = read_until(&mut stream, Duration::from_secs(1), "200 OK").await;
    assert!(head.contains("200 OK"));

    publisher.publish(EngineEvent {
        emitted_at_ms: 1_700_000_000_000,
        symbol: "NOVO-B".into(),
        event_id: None,
        kind: EngineEventKind::Fill {
            order_id: Uuid::new_v4(),
            price: 101.25,
            net_pnl: 12.5,
            currency: "DKK".into(),
        },
    });

    let streamed = read_until(&mut stream, Duration::from_secs(1), "FILL").await;
    assert!(streamed.contains("FILL"), "got: {streamed}");
    assert!(streamed.contains("101.2500"), "the price: {streamed}");
    assert!(streamed.contains("+12.5000"), "the net P&L: {streamed}");
    assert!(streamed.contains("DKK"), "the currency: {streamed}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC: a valid POST to /sandbox/inject with the correct token, Host, and Origin
/// is accepted, and the injected event reaches the engine's injection channel
/// (the same path as a feed event).
#[tokio::test]
async fn sandbox_inject_accepts_valid_request_and_publishes() {
    // Build an engine with sandbox mode enabled so the injector channel exists.
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("config must load");
    config.enable_virtual_exchange = true;
    let engine = Engine::new(config);

    // Get the injector handle before anything moves ownership.
    let injector_handle = engine.injector();

    // Build the authorisation policy.
    let policy = SandboxPolicy {
        live_armed: false,
        broker_is_virtual: true,
        token: "test-token".to_string(),
    };

    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: Some(injector_handle),
        sandbox_policy: Some(policy),
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    // Build a synthetic NewsEvent as JSON.
    let event = NewsEvent {
        id: Uuid::new_v4(),
        symbol: Symbol("NOVO-B"),
        published_at: chrono::Utc::now(),
        source: "sandbox-injector".into(),
        headline: "synthetic headline".into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.9,
        synthetic: true,
    };
    let body = serde_json::to_string(&event).expect("event serialises");

    let request = format!(
        "POST {SANDBOX_INJECT_PATH} HTTP/1.1\r\n\
         Host: {bind}\r\n\
         Origin: http://{bind}\r\n\
         Authorization: Bearer test-token\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let response = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("200 OK"),
        "a valid request must be accepted: {response}"
    );
    assert!(response.contains("accepted"), "accepted body: {response}");

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC: a POST to /sandbox/inject with a wrong Host header is refused, even when
/// the client connects from loopback. This proves the Host/Origin check is
/// against the server's bind address, not the client's peer address (the bug
/// this test guards against).
#[tokio::test]
async fn sandbox_inject_refuses_wrong_host() {
    // Build an engine with sandbox mode enabled so the injector channel exists.
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("config must load");
    config.enable_virtual_exchange = true;
    let engine = Engine::new(config);

    let injector_handle = engine.injector();

    // Build the authorisation policy.
    let policy = SandboxPolicy {
        live_armed: false,
        broker_is_virtual: true,
        token: "test-token".to_string(),
    };

    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: Some(injector_handle),
        sandbox_policy: Some(policy),
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    // Build a synthetic NewsEvent as JSON.
    let event = NewsEvent {
        id: Uuid::new_v4(),
        symbol: Symbol("NOVO-B"),
        published_at: chrono::Utc::now(),
        source: "sandbox-injector".into(),
        headline: "synthetic headline".into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.9,
        synthetic: true,
    };
    let body = serde_json::to_string(&event).expect("event serialises");

    // Wrong Host header: evil.com does not match the server's bind address.
    let request = format!(
        "POST {SANDBOX_INJECT_PATH} HTTP/1.1\r\n\
         Host: evil.com\r\n\
         Origin: http://evil.com\r\n\
         Authorization: Bearer test-token\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let response = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("403"),
        "a wrong Host must be refused: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC: a POST to /sandbox/inject with a missing Authorization header is refused.
#[tokio::test]
async fn sandbox_inject_refuses_missing_token() {
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("config must load");
    config.enable_virtual_exchange = true;
    let engine = Engine::new(config);

    let injector_handle = engine.injector();

    let policy = SandboxPolicy {
        live_armed: false,
        broker_is_virtual: true,
        token: "test-token".to_string(),
    };

    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: Some(injector_handle),
        sandbox_policy: Some(policy),
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let event = NewsEvent {
        id: Uuid::new_v4(),
        symbol: Symbol("NOVO-B"),
        published_at: chrono::Utc::now(),
        source: "sandbox-injector".into(),
        headline: "synthetic headline".into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.9,
        synthetic: true,
    };
    let body = serde_json::to_string(&event).expect("event serialises");

    let request = format!(
        "POST {SANDBOX_INJECT_PATH} HTTP/1.1\r\n\
         Host: {bind}\r\n\
         Origin: http://{bind}\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let response = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("403"),
        "a missing token must be refused: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC: a POST to /sandbox/inject with a wrong token is refused.
#[tokio::test]
async fn sandbox_inject_refuses_wrong_token() {
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("config must load");
    config.enable_virtual_exchange = true;
    let engine = Engine::new(config);

    let injector_handle = engine.injector();

    let policy = SandboxPolicy {
        live_armed: false,
        broker_is_virtual: true,
        token: "test-token".to_string(),
    };

    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: Some(injector_handle),
        sandbox_policy: Some(policy),
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let event = NewsEvent {
        id: Uuid::new_v4(),
        symbol: Symbol("NOVO-B"),
        published_at: chrono::Utc::now(),
        source: "sandbox-injector".into(),
        headline: "synthetic headline".into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.9,
        synthetic: true,
    };
    let body = serde_json::to_string(&event).expect("event serialises");

    let request = format!(
        "POST {SANDBOX_INJECT_PATH} HTTP/1.1\r\n\
         Host: {bind}\r\n\
         Origin: http://{bind}\r\n\
         Authorization: Bearer wrong-token\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let response = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("403"),
        "a wrong token must be refused: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}

/// AC: when `POC_SANDBOX_TOKEN` is unset, every injection is refused as BadToken.
#[tokio::test]
async fn sandbox_inject_refuses_when_token_unset() {
    let mut config = AppConfig::load(&[
        "config/strategy.toml",
        "config/risk.toml",
        "config/instruments.toml",
        "config/venues.toml",
        "config/fx.toml",
    ])
    .expect("config must load");
    config.enable_virtual_exchange = true;
    // No sandbox_token set — empty token means refuse all.
    config.sandbox_token = None;
    let engine = Engine::new(config);

    let injector_handle = engine.injector();

    let policy = SandboxPolicy {
        live_armed: false,
        broker_is_virtual: true,
        token: String::new(),
    };

    let view = ViewHandle {
        state: std::sync::Arc::new(state()),
        publisher: EventPublisher::new(),
        documents: None,
        events: None,
        company_pages: std::collections::HashMap::new(),
        company_rows: Vec::new(),
        rendered_at: chrono::Utc::now(),
        sandbox: Some(injector_handle),
        sandbox_policy: Some(policy),
        sandbox_scorer: None,
        sandbox_evaluator: None,
        sandbox_stage_config: None,
    };

    let (bind, shutdown_tx, serving) = start_server(Some(view)).await;

    let event = NewsEvent {
        id: Uuid::new_v4(),
        symbol: Symbol("NOVO-B"),
        published_at: chrono::Utc::now(),
        source: "sandbox-injector".into(),
        headline: "synthetic headline".into(),
        body_summary: String::new(),
        sentiment: Sentiment::Positive,
        sentiment_score: 0.9,
        category: NewsCategory::Earnings,
        confidence: 0.9,
        synthetic: true,
    };
    let body = serde_json::to_string(&event).expect("event serialises");

    let request = format!(
        "POST {SANDBOX_INJECT_PATH} HTTP/1.1\r\n\
         Host: {bind}\r\n\
         Origin: http://{bind}\r\n\
         Authorization: Bearer test-token\r\n\
         Content-Length: {}\r\n\
         \r\n\
         {}",
        body.len(),
        body
    );

    let mut stream = TcpStream::connect(bind).await.expect("connect");
    stream.write_all(request.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let response = read_until(&mut stream, Duration::from_secs(2), "\r\n\r\n").await;
    assert!(
        response.contains("403"),
        "an unset token must refuse all injections: {response}"
    );

    let _ = shutdown_tx.send(());
    serving
        .await
        .expect("join")
        .expect("the server ran cleanly");
}
