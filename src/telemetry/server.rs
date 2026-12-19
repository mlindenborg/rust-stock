//! A minimal HTTP/1.1 metrics endpoint (story SS-38 / W2).
//!
//! `MetricRegistry::render_prometheus` already emits scrape-compatible text and
//! `write_snapshot` already writes it to a file. What is missing is a
//! **transport**: nothing serves it, so a Prometheus scraper or a Grafana data
//! source has nothing to talk to. This module supplies exactly that and nothing
//! else.
//!
//! ## Why no web framework
//!
//! The repo rule is *no new web dependency before the code that uses it exists*.
//! The code that would use one now does, but it uses one route for one file. A
//! hand-rolled HTTP/1.1 server is ~150 lines with no dependency, no transitive
//! surface, and no version to audit; `axum` plus its dependencies would be
//! orders of magnitude more. Prometheus's own scraper speaks a small, stable
//! subset of HTTP/1.1, and that subset is what is implemented.
//!
//! ## What it deliberately does not do
//!
//! - No TLS. Bind to loopback or a private network; W7 owns the access-control
//!   enforcement, and this module only refuses to bind somewhere obviously
//!   wrong.
//! - No POST, no PUT, no parameters, no body parsing. The only write action in
//!   the whole system is the sandbox injector (W4), and it is not here.
//! - No keep-alive, no chunked encoding, no HEAD — except for `/events`, which
//!   is one long-lived server-sent-event stream and needs the connection held
//!   open. That is the one exception, and it is a read.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::RwLock;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::metric_registry::MetricRegistry;
use crate::engine::{InjectorHandle, InjectorOutcome};
use crate::model::NewsEvent;
use crate::model::instrument::InstrumentId;
use crate::playground::{PlaygroundRequest, run_once};
use crate::publish::EventPublisher;
use crate::sandbox::SandboxPolicy;
use crate::scoring::{Scorer, StageConfig};
use crate::strategy::Evaluator;
use crate::venues::VenueMic;
use crate::view::ViewState;

use serde_json;

/// Route served on `/metrics`.
pub const METRICS_PATH: &str = "/metrics";
/// Route served on `/healthz`.
pub const HEALTHZ_PATH: &str = "/healthz";
/// Route served for the read-only live view page (SS-39 / W3).
pub const VIEW_PATH: &str = "/";
/// Route streamed for the live view's event rows (SS-39 / W3).
pub const EVENTS_PATH: &str = "/events";
/// Route served for the company list (SS-68 / C1).
pub const COMPANIES_PATH: &str = "/companies";
/// Route prefix served for one company's detail page (SS-68 / C1).
///
/// A prefix, not a full path: the id is the `(venue, ticker)` pair, so the
/// route is `/company/XCSE.NOVO-B` and the match has to take the remainder of
/// the path rather than a fixed string.
pub const COMPANY_PATH_PREFIX: &str = "/company/";
/// Route prefix serving one archived document's stored text (SS-70 / C1).
///
/// The id is the content hash, which is the archive's identity for a document,
/// so a second route keyed on it is the archive's own key rather than a new one.
pub const DOCUMENT_PATH_PREFIX: &str = "/document/";
/// Route for sandbox event injection (SS-40 / W4). Only accepts POST, only
/// when sandbox mode is enabled and the request passes authorisation.
pub const SANDBOX_INJECT_PATH: &str = "/sandbox/inject";
/// Route for the scoring playground page (SS-41 / W5). Only accepts GET,
/// serves an HTML form.
pub const SANDBOX_PATH: &str = "/sandbox";
/// Route for scoring a playground request (SS-41 / W5). Only accepts POST,
/// takes a JSON body, runs the engine's scorer directly and returns JSON.
pub const SANDBOX_SCORE_PATH: &str = "/sandbox/score";

/// The Prometheus text exposition `Content-Type`.
///
/// The `version` parameter matters: a scraper that does not recognise the
/// content type will refuse the payload, so it is carried explicitly.
const EXPOSITION_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Where the endpoint listens, and whether it may leave loopback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MetricsServerConfig {
    /// Address to bind. Loopback by default is a *choice*, enforced in code by
    /// [`MetricsServerConfig::validate`].
    pub bind: SocketAddr,
    /// Allow a bind that is neither loopback nor a private (RFC1918) address.
    ///
    /// Defaults to false. Setting it true is the decision a VPN deployment
    /// makes explicitly, and it is logged loudly when used.
    pub allow_public_bind: bool,
}

impl Default for MetricsServerConfig {
    fn default() -> Self {
        Self {
            // 9090 is the Prometheus default scrape port, so a reviewer who
            // already runs Prometheus needs no config change.
            bind: SocketAddr::from(([127, 0, 0, 1], 9090)),
            allow_public_bind: false,
        }
    }
}

impl MetricsServerConfig {
    /// Whether the bind address is loopback or inside a private network.
    ///
    /// A private range is the "VPN" case from the handover: a 10/8, 172.16/12 or
    /// 192.168/16 deployment is reachable only inside that network.
    #[must_use]
    pub fn is_loopback_or_private(&self) -> bool {
        let ip = self.bind.ip();
        if ip.is_loopback() {
            return true;
        }
        match ip {
            std::net::IpAddr::V4(v4) => v4.is_private(),
            // IPv6 unique-local (fc00::/7) is the closest analogue to RFC1918.
            std::net::IpAddr::V6(v6) => {
                let first = v6.segments()[0];
                (0xfc00..=0xfdff).contains(&first)
            }
        }
    }

    /// Reject a bind that would expose metrics to the internet by accident.
    ///
    /// # Errors
    ///
    /// [`MetricsServerError::PublicBindRefused`] when the address is neither
    /// loopback nor private and the override was not set explicitly.
    pub fn validate(&self) -> Result<(), MetricsServerError> {
        if self.is_loopback_or_private() {
            return Ok(());
        }
        if self.allow_public_bind {
            return Ok(());
        }
        Err(MetricsServerError::PublicBindRefused {
            bind: self.bind.to_string(),
        })
    }
}

/// What can go wrong starting or running the endpoint.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum MetricsServerError {
    #[error("refusing to bind {bind} to a public address; pass allow_public_bind to override")]
    PublicBindRefused { bind: String },

    #[error("could not bind {bind}: {reason}")]
    BindFailed { bind: String, reason: String },

    #[error("metrics server task ended: {reason}")]
    ServingFailed { reason: String },
}

/// Serve `registry` on `config.bind` until `shutdown` fires.
///
/// The registry is shared behind an `RwLock`, and the lock is held only for the
/// duration of a render — never across a socket write. A client that reads
/// slowly therefore cannot stall the engine's metrics writers.
///
/// `view` is the live view (SS-39). `None` serves `/metrics` and `/healthz`
/// only, which is what the metrics-only path and its tests want; the view routes
/// are added when a caller supplies one.
///
/// # Errors
///
/// [`MetricsServerError`] for a refused bind, an I/O failure, or a shutdown
/// signal that arrives with no error of its own.
pub async fn serve(
    config: MetricsServerConfig,
    registry: Arc<RwLock<MetricRegistry>>,
    view: Option<ViewHandle>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), MetricsServerError> {
    config.validate()?;

    if config.allow_public_bind && !config.is_loopback_or_private() {
        tracing::warn!(
            bind = %config.bind,
            "metrics endpoint bound to a public address; this was explicitly allowed"
        );
    }

    let listener =
        TcpListener::bind(config.bind)
            .await
            .map_err(|e| MetricsServerError::BindFailed {
                bind: config.bind.to_string(),
                reason: e.to_string(),
            })?;

    tracing::info!(
        bind = %config.bind,
        path = METRICS_PATH,
        view = view.is_some(),
        "metrics endpoint serving"
    );

    loop {
        tokio::select! {
            // A shutdown signal is a clean exit, not a failure.
            _ = &mut shutdown => {
                tracing::info!("metrics endpoint stopping");
                return Ok(());
            }
            accepted = listener.accept() => {
                let (stream, peer) = accepted.map_err(|e| MetricsServerError::ServingFailed {
                    reason: e.to_string(),
                })?;
                let registry = Arc::clone(&registry);
                let view = view.clone();
                let bind = config.bind;
                // One task per connection: a slow reader must not delay the
                // next scrape, and a scraper that vanishes mid-read must not
                // take the accept loop with it. This is also what keeps a
                // stalled `/events` tab from consuming a connection slot
                // forever in the accept loop itself.
                tokio::spawn(async move {
                    if let Err(err) =
                        handle_connection(stream, &registry, view.as_ref(), peer, bind).await
                    {
                        tracing::debug!(%peer, %err, "connection failed");
                    }
                });
            }
        }
    }
}

/// The live view half of the server: the page's snapshot, and the publisher the
/// stream reads.
///
/// The publisher is cloned rather than shared behind a lock because
/// [`EventPublisher`] is already a handle to shared state — wrapping it would add
/// a lock to a path whose whole point is not taking one.
#[derive(Clone, Debug)]
pub struct ViewHandle {
    /// What the page shows on load: positions, P&L and the latency panel.
    pub state: Arc<ViewState>,
    /// The channel the event stream reads. A slow tab is dropped by this,
    /// silently to the tab and loudly in the counter on the page.
    pub publisher: EventPublisher,
    /// The raw document archive, when a database was attached (SS-70 / C1).
    ///
    /// `None` on the metrics path and in every test that is not about
    /// documents: the `/document/` route answers 404 rather than pretending an
    /// empty archive is an attached one.
    pub documents: Option<Arc<crate::persistence::DocumentArchive>>,
    /// The company pages' event subscriber, when one is attached (SS-70).
    ///
    /// `None` on the metrics path. A page rendered without one keeps whatever
    /// decisions its snapshot carries, which is the SS-68 behaviour; a page
    /// rendered with one shows the last 50 published decisions for its
    /// instrument, which is what this story adds.
    pub events: Option<Arc<crate::company::events::EventRing>>,
    /// One company's page, keyed by its `venue.ticker` id (SS-68).
    ///
    /// Immutable, like `state`: a page is built once from a finished run and
    /// then only read, so two clients asking for the same company see the same
    /// page with no lock between them.
    pub company_pages: std::collections::HashMap<String, crate::company::CompanyPage>,
    /// The company list rows, in the order they should be listed (SS-68).
    pub company_rows: Vec<crate::company::CompanyRow>,
    /// The instant the pages were rendered at, for the ages shown on them.
    pub rendered_at: chrono::DateTime<chrono::Utc>,
    /// The sandbox injection handle, when sandbox mode is enabled (SS-40 / W4).
    ///
    /// `None` when live is armed or the broker is not the virtual exchange. The
    /// handle is the only way the HTTP route can push synthetic events into the
    /// running engine.
    pub sandbox: Option<InjectorHandle>,
    /// The sandbox authorisation policy, when sandbox mode is enabled (SS-40 / W4).
    ///
    /// `None` when live is armed or the broker is not the virtual exchange.
    /// Checked on every injection request: token, Host, Origin, live arming,
    /// and virtual-exchange confinement.
    pub sandbox_policy: Option<SandboxPolicy>,
    /// The playground scorer, when sandbox mode is enabled (SS-41 / W5).
    ///
    /// `None` when sandbox mode is not enabled. The scorer is the same backend
    /// the engine uses, so the playground's numbers match what the engine
    /// would produce.
    pub sandbox_scorer: Option<Arc<dyn Scorer>>,
    /// The playground evaluator, when sandbox mode is enabled (SS-41 / W5).
    pub sandbox_evaluator: Option<Evaluator>,
    /// The scoring stage config, when sandbox mode is enabled (SS-41 / W5).
    pub sandbox_stage_config: Option<StageConfig>,
}

impl ViewHandle {
    /// A handle with no company pages attached.
    ///
    /// The metrics-and-live-view-only path: `--serve-metrics` and its tests
    /// want `/` and `/events` and nothing else, and constructing a company
    /// page for them would be work with no caller.
    #[must_use]
    pub fn without_companies(state: Arc<ViewState>, publisher: EventPublisher) -> Self {
        Self {
            state,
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
        }
    }
}

/// Read one request, write one response, close.
///
/// `bind` is the server's listen address, used to validate Host/Origin headers
/// for sandbox injection (confinement: an attacker cannot satisfy the check
/// from a remote IP by echoing their own address back).
///
/// The full request (headers plus any `Content-Length` body) is read before
/// dispatching, so a `POST /sandbox/inject` body is never truncated by a
/// single small read.
async fn handle_connection(
    mut stream: TcpStream,
    registry: &RwLock<MetricRegistry>,
    view: Option<&ViewHandle>,
    peer: SocketAddr,
    bind: SocketAddr,
) -> Result<(), MetricsServerError> {
    // Phase 1: read headers until we see the blank line ending them.
    let mut buf = Vec::with_capacity(4096);
    let mut scratch = [0u8; 1024];
    loop {
        let n = stream
            .read(&mut scratch)
            .await
            .map_err(|e| MetricsServerError::ServingFailed {
                reason: e.to_string(),
            })?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&scratch[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 64 * 1024 {
            return respond(&mut stream, 400, "text/plain", "request too large\n", peer).await;
        }
    }

    // Phase 2: if the request carries a Content-Length, read the remaining
    // body bytes so a POST body is never truncated by the initial read.
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("headers end with blank line");
    let headers_str = String::from_utf8_lossy(&buf[..header_end]);
    let content_length: usize = headers_str
        .lines()
        .filter_map(|line| line.strip_prefix("Content-Length:"))
        .next()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);

    let headers_len = header_end + 4; // +4 for "\r\n\r\n"
    let body_remaining = content_length.saturating_sub(buf.len().saturating_sub(headers_len));
    if body_remaining > 0 {
        let mut body_buf = vec![0u8; body_remaining];
        let mut got = 0;
        while got < body_remaining {
            let n = stream.read(&mut body_buf[got..]).await.map_err(|e| {
                MetricsServerError::ServingFailed {
                    reason: e.to_string(),
                }
            })?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.extend_from_slice(&body_buf[..got]);
    }

    let request = String::from_utf8_lossy(&buf).to_string();
    let Some((path, _method)) = request_path(&request) else {
        return respond(&mut stream, 400, "text/plain", "malformed request\n", peer).await;
    };

    match path.as_str() {
        METRICS_PATH => {
            // The lock is taken and released inside the render; the string is
            // then written with no lock held.
            let body = registry
                .read()
                .map_err(|_| MetricsServerError::ServingFailed {
                    reason: "metric registry poisoned".to_string(),
                })?
                .render_prometheus();
            respond(&mut stream, 200, EXPOSITION_CONTENT_TYPE, &body, peer).await
        }
        HEALTHZ_PATH => respond(&mut stream, 200, "text/plain", "ok\n", peer).await,
        // The live view page. Rendered from an immutable snapshot under no lock
        // at all: `ViewState` is built once and never mutated, so the only lock
        // a reader could contend for is an `Arc` reference count.
        VIEW_PATH => match view {
            Some(view) => {
                respond(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    &crate::view::render_page(&view.state),
                    peer,
                )
                .await
            }
            None => {
                respond(
                    &mut stream,
                    404,
                    "text/plain",
                    "no live view is attached to this endpoint\n",
                    peer,
                )
                .await
            }
        },
        // The event stream. Kept open, one frame per event, and closed only by
        // the client or by a write failure.
        EVENTS_PATH => match view {
            Some(view) => stream_events(stream, &view.publisher, peer).await,
            None => {
                respond(
                    &mut stream,
                    404,
                    "text/plain",
                    "no live view is attached to this endpoint\n",
                    peer,
                )
                .await
            }
        },
        // The company list (SS-68). Rendered from an immutable snapshot under no
        // lock: the rows are built once and never mutated, so a reader contends
        // only for an `Arc` reference count.
        COMPANIES_PATH => match view {
            Some(view) => {
                respond(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    &crate::company::render_companies(&view.company_rows, view.rendered_at),
                    peer,
                )
                .await
            }
            None => {
                respond(
                    &mut stream,
                    404,
                    "text/plain",
                    "no company pages are attached to this endpoint\n",
                    peer,
                )
                .await
            }
        },
        // One company's page. An unknown id is a 404, not a blank page: a page
        // that renders for an instrument that does not exist would be a page
        // showing nothing as though it were something.
        _ if path.starts_with(COMPANY_PATH_PREFIX) => match view {
            Some(view) => {
                let id = &path[COMPANY_PATH_PREFIX.len()..];
                match view.company_pages.get(id) {
                    Some(page) => {
                        // The snapshot page carries the sections that do not
                        // change between requests. The ring carries the events,
                        // which do, so the decision rows are taken from it when
                        // one is attached and from the snapshot otherwise.
                        //
                        // The ring is keyed on the symbol the *publisher*
                        // emits, which is a bare ticker, while the page is keyed
                        // on `venue.ticker`. The page therefore asks for its own
                        // ticker rather than its id: one `--serve-view` run
                        // reports one venue, so within a ring the ticker is
                        // unambiguous.
                        let page = view
                            .events
                            .as_ref()
                            .map(|ring| {
                                let mut page = page.clone();
                                page.decisions =
                                    ring.recent(&page.row.ticker, PER_INSTRUMENT_EVENTS);
                                page
                            })
                            .unwrap_or_else(|| page.clone());
                        respond(
                            &mut stream,
                            200,
                            "text/html; charset=utf-8",
                            &crate::company::render_company_page(&page),
                            peer,
                        )
                        .await
                    }
                    None => {
                        respond(
                            &mut stream,
                            404,
                            "text/plain",
                            &format!("no such company: {id}\n"),
                            peer,
                        )
                        .await
                    }
                }
            }
            None => {
                respond(
                    &mut stream,
                    404,
                    "text/plain",
                    "no company pages are attached to this endpoint\n",
                    peer,
                )
                .await
            }
        },
        _ if path.starts_with(DOCUMENT_PATH_PREFIX) => {
            let hash = &path[DOCUMENT_PATH_PREFIX.len()..];
            let archive = view.and_then(|view| view.documents.as_ref());
            // The instant the page this link came from was rendered at. Serving
            // the text as of a *later* instant would let a follow-up link show
            // a document the page it came from could not have linked to, which
            // is a lookahead in the one place a reader trusts the round trip.
            let as_of = view
                .map(|view| view.rendered_at)
                .unwrap_or_else(chrono::Utc::now);
            match archive {
                Some(archive) => {
                    // The stored text is served as `text/plain`, so a hostile
                    // document body is displayed rather than parsed. That is the
                    // whole escaping strategy for this route, and it is why the
                    // body is not run through `escape_html`: a document's text is
                    // the payload, not a fragment of a page.
                    match archive.document_for(hash, as_of).await {
                        Ok(Some(document)) => {
                            respond(
                                &mut stream,
                                200,
                                "text/plain; charset=utf-8",
                                &document.plain_text,
                                peer,
                            )
                            .await
                        }
                        // An unknown hash is a broken link, which is a 404 and
                        // not a server error.
                        Ok(None) => {
                            respond(
                                &mut stream,
                                404,
                                "text/plain",
                                &format!("no archived document with hash {hash}\n"),
                                peer,
                            )
                            .await
                        }
                        Err(err) => {
                            respond(&mut stream, 500, "text/plain", &format!("{err}\n"), peer).await
                        }
                    }
                }
                // No archive attached: the document rows are on a page nobody
                // can reach, so the link would 404 anywhere. Saying so is
                // better than a bare 404.
                None => {
                    respond(
                        &mut stream,
                        404,
                        "text/plain",
                        "no document archive is attached to this endpoint\n",
                        peer,
                    )
                    .await
                }
            }
        }
        // Sandbox injection (SS-40 / W4): POST only, refuses anything else.
        _ if path == SANDBOX_INJECT_PATH => {
            handle_sandbox_inject(
                &mut stream,
                &request,
                peer,
                bind,
                view.and_then(|v| v.sandbox.as_ref()),
                view.and_then(|v| v.sandbox_policy.as_ref()),
            )
            .await
        }
        // Sandbox scoring page (SS-41 / W5): GET only, serves an HTML form.
        SANDBOX_PATH => match view {
            Some(_) => handle_sandbox_page(&mut stream, peer).await,
            None => {
                respond(
                    &mut stream,
                    404,
                    "text/plain",
                    "no sandbox page is attached to this endpoint\n",
                    peer,
                )
                .await
            }
        },
        // Sandbox scoring endpoint (SS-41 / W5): POST only, runs the engine's
        // scorer directly and returns JSON.
        SANDBOX_SCORE_PATH => {
            handle_sandbox_score(
                &mut stream,
                &request,
                peer,
                view.and_then(|v| v.sandbox_scorer.as_ref()),
                view.and_then(|v| v.sandbox_evaluator.as_ref()),
                view.and_then(|v| v.sandbox_stage_config.as_ref()),
            )
            .await
        }
        _ => {
            respond(
                &mut stream,
                404,
                "text/plain",
                &format!("not found; try {METRICS_PATH}\n"),
                peer,
            )
            .await
        }
    }
}

/// Handle a sandbox injection request: POST only, authorised via SandboxPolicy,
/// pushed into the engine's injector channel without blocking.
async fn handle_sandbox_inject(
    stream: &mut TcpStream,
    request: &str,
    peer: SocketAddr,
    bind: SocketAddr,
    handle: Option<&InjectorHandle>,
    policy: Option<&SandboxPolicy>,
) -> Result<(), MetricsServerError> {
    // Parse the request line to get method and path.
    let mut lines = request.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    if method != "POST" || path != SANDBOX_INJECT_PATH {
        return respond(stream, 405, "text/plain", "method not allowed\n", peer).await;
    }

    // Authorise before doing anything else: confinement first, authentication
    // second. Rejects are 403s decided before anything is submitted.
    let policy = match policy {
        Some(p) => p,
        None => {
            return respond(
                stream,
                403,
                "text/plain",
                "sandbox injection is not enabled on this endpoint\n",
                peer,
            )
            .await;
        }
    };

    // Extract token, Host and Origin from headers.
    let mut token = None;
    let mut host = None;
    let mut origin = None;
    for line in request.lines().skip(1) {
        if let Some((key, value)) = line.split_once(':') {
            match key.trim().to_ascii_lowercase().as_str() {
                "authorization" => {
                    if let Some(t) = value.trim().strip_prefix("Bearer ") {
                        token = Some(t.to_string());
                    }
                }
                "host" => host = Some(value.trim().to_string()),
                "origin" => origin = Some(value.trim().to_string()),
                _ => {}
            }
        }
    }

    let token = match token {
        Some(t) => t,
        None => {
            return respond(
                stream,
                403,
                "text/plain",
                "sandbox injection: missing or incorrect token\n",
                peer,
            )
            .await;
        }
    };
    let host = host.as_deref().unwrap_or("");
    let origin = origin.as_deref().unwrap_or("");
    let bind = bind.to_string();

    if let Err(refusal) = policy.authorise(&token, host, origin, &bind) {
        return respond(
            stream,
            refusal.status(),
            "text/plain",
            refusal.reason(),
            peer,
        )
        .await;
    }

    let handle = match handle {
        Some(h) => h,
        None => {
            return respond(
                stream,
                403,
                "text/plain",
                "sandbox injection is not enabled on this endpoint\n",
                peer,
            )
            .await;
        }
    };

    // Find the body: everything after the first blank line.
    let body = match request.find("\r\n\r\n") {
        Some(idx) => &request[idx + 4..],
        None => "",
    };

    let event: NewsEvent = match serde_json::from_str(body) {
        Ok(e) => e,
        Err(_) => return respond(stream, 400, "text/plain", "invalid event JSON\n", peer).await,
    };

    match handle.try_inject(event) {
        InjectorOutcome::Accepted => respond(stream, 200, "text/plain", "accepted\n", peer).await,
        InjectorOutcome::Full => respond(stream, 429, "text/plain", "channel full\n", peer).await,
        InjectorOutcome::Refused => respond(stream, 403, "text/plain", "refused\n", peer).await,
    }
}

/// Serve the scoring playground page (SS-41 / W5): an HTML form that lets an
/// operator type a headline and see the score, decision and timing breakdown
/// from the engine's own backend.
async fn handle_sandbox_page(
    stream: &mut TcpStream,
    peer: SocketAddr,
) -> Result<(), MetricsServerError> {
    let html = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<title>Scoring Playground</title>
<style>
body { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; margin: 0; padding: 1rem; background: #f5f5f5; }
.container { max-width: 900px; margin: 0 auto; background: white; padding: 1.5rem; border-radius: 8px; box-shadow: 0 2px 8px rgba(0,0,0,0.1); }
h1 { font-size: 1rem; margin-bottom: 1rem; color: #333; }
form { display: grid; grid-template-columns: 1fr 1fr auto; gap: 0.75rem; align-items: end; }
input, select { padding: 0.5rem; border: 1px solid #ccc; border-radius: 4px; font-family: inherit; font-size: 0.95rem; }
button { padding: 0.5rem 1rem; background: #1a7f37; color: white; border: none; border-radius: 4px; cursor: pointer; font-size: 0.95rem; font-weight: 600; }
button:hover { background: #156b2c; }
button.secondary { background: #6b7280; }
button.secondary:hover { background: #4b5563; }
.result { margin-top: 1.5rem; padding: 1rem; background: #f9fafb; border-radius: 8px; display: none; }
.result h2 { font-size: 0.9rem; margin-top: 0; color: #6b7280; text-transform: uppercase; letter-spacing: 0.05em; }
.result .score { font-size: 2rem; font-weight: 700; color: #1a7f37; }
.result .decision { font-size: 1.25rem; font-weight: 600; margin: 0.5rem 0; }
.result .decision.buy { color: #1a7f37; }
.result .decision.no-buy { color: #b91c1c; }
.result .stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(100px, 1fr)); gap: 0.5rem; margin-top: 1rem; }
.stat { padding: 0.5rem; background: white; border-radius: 4px; border: 1px solid #e5e7eb; }
.stat .label { font-size: 0.7rem; color: #6b7280; text-transform: uppercase; }
.stat .value { font-size: 0.9rem; font-weight: 600; font-family: ui-monospace, monospace; }
.error { color: #b91c1c; font-size: 0.9rem; margin-top: 0.5rem; }
.timing { display: flex; gap: 1rem; margin-top: 1rem; }
.timing-item { flex: 1; padding: 0.5rem; background: #f3f4f6; border-radius: 4px; }
.timing-item .label { font-size: 0.7rem; color: #6b7280; }
.timing-item .value { font-size: 0.9rem; font-weight: 600; font-family: ui-monospace, monospace; }
.text-display { margin-top: 1rem; padding: 0.75rem; background: #f3f4f6; border-radius: 4px; font-family: ui-monospace, monospace; font-size: 0.85rem; white-space: pre-wrap; word-break: break-all; }
</style>
</head>
<body>
<div class="container">
<h1>Scoring Playground</h1>
<form id="scoreForm">
<input type="text" name="headline" placeholder="Headline (e.g. Novo Nordisk beats earnings)" required>
<input type="text" name="leadText" placeholder="Lead text (optional)">
<select name="instrument">
<option value="XCSE.NOVO-B">NOVO-B (XCSE)</option>
<option value="XSTO.VOLV-B">VOLV-B (XSTO)</option>
<option value="XHEL.NESTE">NESTE (XHEL)</option>
<option value="XICE.ARION">ARION (XICE)</option>
</select>
<input type="number" name="runs" min="1" max="1000" value="1" style="width: 70px;">
<button type="submit">Score</button>
<button type="button" class="secondary" onclick="document.getElementById('runs').value='100'; document.getElementById('scoreForm').submit();">Run 100 times</button>
</form>
<div id="result" class="result"></div>
</div>
<script>
document.getElementById('scoreForm').addEventListener('submit', async (e) => {
    e.preventDefault();
    const formData = new FormData(e.target);
    const payload = {
        headline: formData.get('headline'),
        lead_text: formData.get('leadText') || '',
        instrument: formData.get('instrument'),
        runs: parseInt(formData.get('runs')) || 1,
    };
    try {
        const res = await fetch('/sandbox/score', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify(payload),
        });
        const json = await res.json();
        const result = document.getElementById('result');
        result.style.display = 'block';
        if (!res.ok) {
            result.innerHTML = '<h2>Error</h2><p class="error">' + (json.error || 'unknown error') + '</p>';
            return;
        }
        const d = json.decision;
        const s = json.score;
        const t = json.timing;
        const isBuy = d.buy;
        result.innerHTML = `
            <h2>Result</h2>
            <div class="decision ${isBuy ? 'buy' : 'no-buy'}">${isBuy ? 'BUY' : 'NO-BUY'} - ${d.reason_code}</div>
            <p>${d.detail}</p>
            ${s ? `<div class="score">p_edge ${s.p_edge.toFixed(4)} &nbsp;|&nbsp; expected ${s.expected_net_bps.toFixed(1)} bps &nbsp;|&nbsp; conf ${s.confidence.toFixed(4)} &nbsp;|&nbsp; ${s.event_type}</div>` : '<div class="error">No score produced</div>'}
            <div class="timing">
                <div class="timing-item"><div class="label">Queue + Inference</div><div class="value">${t.queue_and_inference_us} µs</div></div>
                <div class="timing-item"><div class="label">Decision Layer</div><div class="value">${t.decision_us} µs</div></div>
                <div class="timing-item"><div class="label">Total</div><div class="value">${t.total_us()} µs</div></div>
            </div>
            <div class="stats">
                <div class="stat"><div class="label">Token Count</div><div class="value">${json.token_count}</div></div>
                <div class="stat"><div class="label">Cold Run</div><div class="value">${json.cold ? 'yes' : 'no'}</div></div>
            </div>
            <div class="text-display">${json.scoring_text}</div>
        `;
    } catch (err) {
        const result = document.getElementById('result');
        result.style.display = 'block';
        result.innerHTML = '<h2>Error</h2><p class="error">Request failed: ' + err.message + '</p>';
    }
});
</script>
</body>
</html>"#;
    respond(stream, 200, "text/html; charset=utf-8", html, peer).await
}

/// Score a sandbox request: run the engine's scorer directly and return JSON.
async fn handle_sandbox_score(
    stream: &mut TcpStream,
    request: &str,
    peer: SocketAddr,
    scorer: Option<&Arc<dyn Scorer>>,
    evaluator: Option<&Evaluator>,
    stage_config: Option<&StageConfig>,
) -> Result<(), MetricsServerError> {
    // Parse the request body.
    let body = match request.find("\r\n\r\n") {
        Some(idx) => &request[idx + 4..],
        None => "",
    };

    let req: PlaygroundRequest = match serde_json::from_str(body) {
        Ok(e) => e,
        Err(_) => {
            return respond(
                stream,
                400,
                "application/json",
                "{\"error\":\"invalid request JSON\"}",
                peer,
            )
            .await;
        }
    };

    // Validate the request.
    if let Err(err) = req.validate() {
        return respond(
            stream,
            400,
            "application/json",
            &format!("{{\"error\":\"{}\"}}", err),
            peer,
        )
        .await;
    }

    let scorer = match scorer {
        Some(s) => s,
        None => {
            return respond(
                stream,
                403,
                "application/json",
                "{\"error\":\"sandbox scoring is not enabled on this endpoint\"}",
                peer,
            )
            .await;
        }
    };
    let evaluator = match evaluator {
        Some(e) => e,
        None => {
            return respond(
                stream,
                403,
                "application/json",
                "{\"error\":\"sandbox scoring is not enabled on this endpoint\"}",
                peer,
            )
            .await;
        }
    };
    let stage_config = match stage_config {
        Some(s) => s,
        None => {
            return respond(
                stream,
                403,
                "application/json",
                "{\"error\":\"sandbox scoring is not enabled on this endpoint\"}",
                peer,
            )
            .await;
        }
    };

    // Parse the instrument.
    let instrument = match parse_instrument_id(&req.instrument) {
        Some(i) => i,
        None => {
            return respond(
                stream,
                400,
                "application/json",
                "{\"error\":\"invalid instrument id\"}",
                peer,
            )
            .await;
        }
    };

    // Run the scenario.
    match run_once(
        scorer,
        evaluator,
        &req,
        instrument,
        "playground",
        *stage_config,
    )
    .await
    {
        Ok(result) => {
            let json = serde_json::to_string(&result).expect("serialise result");
            respond(stream, 200, "application/json", &json, peer).await
        }
        Err(err) => {
            respond(
                stream,
                400,
                "application/json",
                &format!("{{\"error\":\"{}\"}}", err),
                peer,
            )
            .await
        }
    }
}

/// Parse `VENUE.TICKER` into an [`InstrumentId`].
fn parse_instrument_id(raw: &str) -> Option<InstrumentId> {
    let (mic, ticker) = raw.split_once('.')?;
    if mic.is_empty() || ticker.is_empty() {
        return None;
    }
    Some(InstrumentId {
        venue_mic: mic.trim().parse::<VenueMic>().ok()?,
        ticker: ticker.trim().to_string(),
    })
}

/// Stream `publisher`'s events to one browser tab until it goes away.
///
/// ## Why a slow tab is harmless here
///
/// The publisher is a bounded drop-oldest ring, so a tab that stops reading is
/// simply dropped by it and counted in the drop counter the page displays. The
/// only thing this task does is `recv` and write: no lock is held across a
/// write, and the accept loop is not involved after the connection is accepted.
///
/// A `Lagged` error means events were overwritten for this tab. That loss is
/// already counted on the publisher, so it is not written to the stream — a
/// frame that says "you missed something" would render as an empty row, which is
/// the silent gap the page exists to avoid. The count on the page carries it.
async fn stream_events(
    mut stream: TcpStream,
    publisher: &EventPublisher,
    peer: SocketAddr,
) -> Result<(), MetricsServerError> {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                Cache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
    if let Err(e) = stream.write_all(head.as_bytes()).await {
        return Err(MetricsServerError::from_io(e, peer));
    }
    if let Err(e) = stream.flush().await {
        return Err(MetricsServerError::from_io(e, peer));
    }

    // One subscription per tab, so each tab has its own cursor and one stalled
    // tab cannot advance or starve another.
    let mut subscriber = publisher.subscribe();

    loop {
        match subscriber.recv().await {
            Ok(event) => {
                // `None` is a row the page refuses to show — a decision with no
                // reason code. It is not written, so the tab never renders an
                // unexplainable decision.
                if let Some(payload) = crate::view::event_sse_payload(&event) {
                    if let Err(e) = stream.write_all(payload.as_bytes()).await {
                        // A closed tab is a normal end, not a server failure.
                        tracing::debug!(%peer, %e, "event stream client went away");
                        return Ok(());
                    }
                    if let Err(e) = stream.flush().await {
                        return Err(MetricsServerError::from_io(e, peer));
                    }
                }
            }
            // The publisher is gone: the server is shutting down.
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
            // Already counted on the publisher; see the note above.
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
        }
    }
}

/// How many events one company page shows.
///
/// The same bound the ring keeps, so a page asks for everything the ring has
/// rather than a second, smaller number that would silently truncate a
/// different way than eviction does.
const PER_INSTRUMENT_EVENTS: usize = crate::company::events::PER_INSTRUMENT_LIMIT;

/// The path and method from a request line.
///
/// Only `GET` is honoured for read routes, and `POST` only for
/// `/sandbox/inject` (SS-40) and `/sandbox/score` (SS-41). Anything else is
/// rejected: a metrics endpoint has no writes beyond the sandbox injector,
/// and answering a `POST` as though it were a scrape is how a debug endpoint
/// becomes an actuator.
fn request_path(request: &str) -> Option<(String, String)> {
    let line = request.lines().next()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    // Strip a query string: a scraper may add `?x=1` for cache-busting.
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or(target).to_string();
    match method {
        "GET" if path == SANDBOX_PATH => Some((path, method.to_string())),
        "GET" => Some((path, method.to_string())),
        "POST" if path == SANDBOX_INJECT_PATH || path == SANDBOX_SCORE_PATH => {
            Some((path, method.to_string()))
        }
        _ => None,
    }
}

/// Write one HTTP/1.1 response with `Content-Length` and close.
async fn respond(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    peer: SocketAddr,
) -> Result<(), MetricsServerError> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    // Each step is awaited separately rather than chained: `and_then` over an
    // awaited `Result` produces a `Result` that is then `.await`ed again, which
    // does not type. Writing them out makes the error path identical for all
    // three writes without a combinator puzzle.
    if let Err(e) = stream.write_all(head.as_bytes()).await {
        return Err(MetricsServerError::from_io(e, peer));
    }
    if let Err(e) = stream.write_all(body.as_bytes()).await {
        return Err(MetricsServerError::from_io(e, peer));
    }
    if let Err(e) = stream.flush().await {
        return Err(MetricsServerError::from_io(e, peer));
    }
    Ok(())
}

/// Map a socket error to the server error, logging the peer it happened on.
impl MetricsServerError {
    fn from_io(e: std::io::Error, peer: SocketAddr) -> Self {
        tracing::debug!(%peer, %e, "metrics response write failed");
        MetricsServerError::ServingFailed {
            reason: e.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::metric_registry::{NEWS_RECEIVE_TO_DECISION_MS, QUEUE_DEPTH};

    fn config_with(port: u16) -> MetricsServerConfig {
        MetricsServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], port)),
            allow_public_bind: false,
        }
    }

    fn populated_registry() -> Arc<RwLock<MetricRegistry>> {
        let mut registry = MetricRegistry::new();
        registry.observe(NEWS_RECEIVE_TO_DECISION_MS, 1_200);
        registry.observe(NEWS_RECEIVE_TO_DECISION_MS, 2_400);
        registry.gauge(QUEUE_DEPTH, 7);
        Arc::new(RwLock::new(registry))
    }

    /// A scrape, over a real socket, as `curl` would perform it.
    async fn scrape(port: u16, path: &str) -> String {
        let mut stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect("connect");
        stream
            .write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .await
            .expect("write");
        stream.flush().await.expect("flush");

        let mut response = String::new();
        let mut buffer = [0u8; 8192];
        loop {
            let read = stream.read(&mut buffer).await.expect("read");
            if read == 0 {
                break;
            }
            response.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        response
    }

    /// AC1: `curl` against the endpoint returns valid exposition text.
    #[tokio::test]
    async fn a_scrape_returns_prometheus_exposition_text() {
        let registry = populated_registry();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let port = 19_091;
        let config = config_with(port);
        let server = tokio::spawn(serve(config, registry, None, shutdown_rx));

        // Bind before scraping, so a slow CI does not race the connection.
        let mut attempts = 0;
        let response = loop {
            attempts += 1;
            if attempts > 50 {
                panic!("metrics endpoint never became reachable");
            }
            match TcpStream::connect(config.bind).await {
                Ok(_) => break scrape(port, METRICS_PATH).await,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        let _ = shutdown_tx.send(());
        server.await.expect("server task").expect("serving");

        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(
            response.contains("Content-Type: text/plain; version=0.0.4"),
            "a scraper refuses an unrecognised content type: {response}"
        );
        // The registry's own numbers, not an empty document.
        assert!(response.contains("news_receive_to_decision_ms"));
        assert!(response.contains("news_receive_to_decision_ms_count 2"));
        assert!(response.contains("queue_depth 7"));
    }

    /// AC1, second half: the body is parseable, not merely non-empty.
    #[tokio::test]
    async fn the_exposition_body_parses_as_metric_lines() {
        let registry = populated_registry();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let port = 19_092;
        let config = config_with(port);
        let server = tokio::spawn(serve(config, registry, None, shutdown_rx));

        let mut attempts = 0;
        let response = loop {
            attempts += 1;
            if attempts > 50 {
                panic!("metrics endpoint never became reachable");
            }
            match TcpStream::connect(config.bind).await {
                Ok(_) => break scrape(port, METRICS_PATH).await,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        let _ = shutdown_tx.send(());
        server.await.expect("server task").expect("serving");

        let (head, body) = response
            .split_once("\r\n\r\n")
            .expect("a response has a body");
        // Content-Length must match the body, or a scraper reads short.
        let declared = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .expect("Content-Length is present");
        assert_eq!(
            declared.trim(),
            body.len().to_string(),
            "Content-Length must match the body exactly"
        );

        // Every non-comment line is `name[{labels}] value`.
        let parsed: Vec<(&str, f64)> = body
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|line| {
                let (name, value) = line.rsplit_once(' ').expect("name and value");
                (name, value.parse::<f64>().expect("value is a number"))
            })
            .collect();
        assert!(!parsed.is_empty(), "the body carries metrics");
        for (name, value) in parsed {
            assert!(!name.is_empty(), "a metric has a name");
            assert!(value.is_finite(), "a metric value is finite");
        }
    }

    /// A health route, because a scraper that gets a connection-refused has to
    /// distinguish "down" from "not yet up".
    #[tokio::test]
    async fn healthz_reports_ok() {
        let registry = populated_registry();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let port = 19_093;
        let config = config_with(port);
        let server = tokio::spawn(serve(config, registry, None, shutdown_rx));

        let mut attempts = 0;
        let response = loop {
            attempts += 1;
            if attempts > 50 {
                panic!("metrics endpoint never became reachable");
            }
            match TcpStream::connect(config.bind).await {
                Ok(_) => break scrape(port, HEALTHZ_PATH).await,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        let _ = shutdown_tx.send(());
        server.await.expect("server task").expect("serving");

        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.ends_with("ok\n"), "got: {response}");
    }

    /// AC3: a public bind is refused unless explicitly allowed.
    #[tokio::test]
    async fn a_public_bind_is_refused_unless_explicitly_allowed() {
        let public = MetricsServerConfig {
            bind: SocketAddr::from(([93, 184, 216, 34], 9090)),
            allow_public_bind: false,
        };
        assert!(!public.is_loopback_or_private());
        assert_eq!(
            public.validate(),
            Err(MetricsServerError::PublicBindRefused {
                bind: public.bind.to_string()
            })
        );

        // A private address is the VPN case: allowed.
        let vpn = MetricsServerConfig {
            bind: SocketAddr::from(([10, 0, 0, 5], 9090)),
            allow_public_bind: false,
        };
        assert!(vpn.is_loopback_or_private());
        assert_eq!(vpn.validate(), Ok(()));

        // IPv6 unique-local too.
        let vpn6 = MetricsServerConfig {
            bind: SocketAddr::from((std::net::Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 1), 9090)),
            allow_public_bind: false,
        };
        assert!(vpn6.is_loopback_or_private(), "fc00::/7 is unique-local");
        assert_eq!(vpn6.validate(), Ok(()));

        // And the override works when it is set deliberately.
        let explicit = MetricsServerConfig {
            allow_public_bind: true,
            ..public
        };
        assert_eq!(explicit.validate(), Ok(()));
    }

    /// A refused bind must not start a server.
    #[tokio::test]
    async fn validate_runs_before_any_socket_is_opened() {
        let registry = populated_registry();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let config = MetricsServerConfig {
            bind: SocketAddr::from(([93, 184, 216, 34], 9090)),
            allow_public_bind: false,
        };

        let result = serve(config, registry, None, shutdown_rx).await;
        assert_eq!(
            result,
            Err(MetricsServerError::PublicBindRefused {
                bind: config.bind.to_string()
            }),
            "a refused bind must not open a socket"
        );
        let _ = shutdown_tx;
    }

    /// Only GET is honoured, so the endpoint cannot be used to write.
    #[tokio::test]
    async fn a_non_get_request_is_not_answered_as_a_scrape() {
        let registry = populated_registry();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let port = 19_094;
        let config = config_with(port);
        let server = tokio::spawn(serve(config, registry, None, shutdown_rx));

        let mut attempts = 0;
        let response = loop {
            attempts += 1;
            if attempts > 50 {
                panic!("metrics endpoint never became reachable");
            }
            match TcpStream::connect(config.bind).await {
                Ok(_) => {
                    let mut stream = TcpStream::connect(config.bind).await.expect("connect");
                    stream
                        .write_all(b"POST /metrics HTTP/1.1\r\nHost: x\r\n\r\n")
                        .await
                        .expect("write");
                    stream.flush().await.expect("flush");
                    let mut out = String::new();
                    let mut buffer = [0u8; 4096];
                    loop {
                        let read = stream.read(&mut buffer).await.expect("read");
                        if read == 0 {
                            break;
                        }
                        out.push_str(&String::from_utf8_lossy(&buffer[..read]));
                    }
                    break out;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        let _ = shutdown_tx.send(());
        server.await.expect("server task").expect("serving");

        assert!(
            response.starts_with("HTTP/1.1 400"),
            "a POST must not be answered as a scrape: {response}"
        );
    }

    /// An unknown path is a 404, not a redirect to the real one.
    #[tokio::test]
    async fn an_unknown_path_is_not_found() {
        let registry = populated_registry();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let port = 19_095;
        let config = config_with(port);
        let server = tokio::spawn(serve(config, registry, None, shutdown_rx));

        let mut attempts = 0;
        let response = loop {
            attempts += 1;
            if attempts > 50 {
                panic!("metrics endpoint never became reachable");
            }
            match TcpStream::connect(config.bind).await {
                Ok(_) => break scrape(port, "/secrets").await,
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        };
        let _ = shutdown_tx.send(());
        server.await.expect("server task").expect("serving");

        assert!(response.starts_with("HTTP/1.1 404"));
        assert!(
            response.contains("/metrics"),
            "the 404 names the real route"
        );
    }

    /// A poisoned registry must error, not deadlock the accept loop.
    ///
    /// This is the property that matters for a slow reader: the lock is taken
    /// and released inside `handle_connection`, so a client that stalls can
    /// never leave a guard alive across a socket write.
    #[tokio::test]
    async fn a_poisoned_registry_reports_an_error_rather_than_hanging() {
        let registry = Arc::new(RwLock::new(MetricRegistry::new()));
        let for_poison = Arc::clone(&registry);
        let handle = std::thread::spawn(move || {
            let _guard = for_poison.write().expect("lock");
            panic!("deliberate, to poison the lock");
        });
        let _ = handle.join();

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let mut client = TcpStream::connect(addr).await.expect("client connects");
        let (server, peer) = listener.accept().await.expect("server accepts");

        // A request must arrive first: `handle_connection` reads before it looks
        // at the registry, and without this write the reader blocks forever.
        client
            .write_all(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .expect("client writes a request");
        client.flush().await.expect("flush");

        let result = handle_connection(server, &registry, None, peer, addr).await;
        assert!(
            matches!(
                result,
                Err(MetricsServerError::ServingFailed { ref reason }) if reason.contains("poisoned")
            ),
            "a poisoned lock must surface as an error, got {result:?}"
        );
    }
}
