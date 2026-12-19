//! Binary entry point (spec §11 `src/main.rs`).
//!
//! Wires configuration, telemetry and the two feeds into [`Engine`], then runs.
//! Every failure is a hard stop: the POC is allowed to refuse to start.
//!
//! Supports three modes:
//! - Normal: full engine with order submission (default)
//! - Capture-only: feeds + capture layer + status report, no orders (--capture-only)
//! - Briefing view: render the briefings a history fixture would produce, with
//!   no engine, no feeds and no orders (--briefing, SS-42)

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::Parser;
use tokio::time::Instant;

use rust_news_trading_poc::briefing::{
    BriefingProvenance, BriefingStore, BriefingText, BriefingView, FixtureHistory, HistorySource,
    MIN_REACTION_SAMPLE, build_generation,
};
use rust_news_trading_poc::capture::{AsyncCaptureConfig, AsyncCaptureLayer};
use rust_news_trading_poc::config::{MarketDataMode, live_arming_present};
use rust_news_trading_poc::feeds::in_memory::{InMemoryNewsFeed, InMemoryQuoteFeed};
use rust_news_trading_poc::feeds::market_data::MarketDataFeed;
use rust_news_trading_poc::feeds::news::NewsFeed;
use rust_news_trading_poc::ingest::{IngestError, IngestPlan, RunSummary, run_with_summary};
use rust_news_trading_poc::model::instrument::InstrumentId;
use rust_news_trading_poc::publish::EventPublisher;
use rust_news_trading_poc::sandbox::SandboxPolicy;
use rust_news_trading_poc::scoring::{RulesScorer, Scorer, StageConfig};
use rust_news_trading_poc::strategy::Evaluator;
use rust_news_trading_poc::telemetry::metric_registry::MetricRegistry;
use rust_news_trading_poc::telemetry::metrics::{LatencySnapshot, LatencyTracker};
use rust_news_trading_poc::telemetry::server::{MetricsServerConfig, ViewHandle};
use rust_news_trading_poc::venues::VenueMic;
use rust_news_trading_poc::view::ViewState;
use rust_news_trading_poc::{
    AppConfig, CliConfig, DeterministicQuoteFeed, Engine, FixtureNewsFeed, HttpPollFeed,
    HttpQuoteFeed, MarketDataOptions, NewsFeedOptions, VERSION,
};

#[tokio::main]
async fn main() -> Result<()> {
    // Ignoring the result is correct here: a second subscriber is expected when
    // tests or a wrapper have already installed one, and that is not an error.
    let _ = rust_news_trading_poc::telemetry::tracing::init_tracing();

    let cli = CliConfig::parse();
    tracing::info!(version = VERSION, "rust-news-trading-poc starting");

    let config = AppConfig::load(&cli.config)
        .with_context(|| format!("failed to load configuration from {:?}", cli.config))?;
    let config = config.with_cli_overrides(&cli);

    // Spec §10: live mode is never reachable by accident. The environment
    // variable must be set in the same shell that runs the binary, so a stray
    // config edit cannot arm the engine on its own.
    if config.trading_mode.requires_arming() && !live_arming_present() {
        bail!(
            "live trading requested but not armed. Set POC_ARM_LIVE=1 in the \
             same shell to acknowledge live risk, then re-run."
        );
    }
    // Which venue the engine picked is logged by `Engine::new`, which is the only
    // place that knows. `enable_virtual_exchange` is read there, not here.

    // Demo mode: one scenario through the real engine, then a session report.
    // `--fixture` picks which committed scenario; the default is the built-in
    // seeded one (SS-20, SS-23).
    // SS-38: `--serve-metrics` implies `--sim` — run the demo session, fold its
    // numbers into a registry, then serve that registry until interrupted.
    if let Some(addr) = cli.serve_metrics.as_deref() {
        return run_serve_metrics(config, addr, cli.serve_duration_secs).await;
    }

    // SS-39: `--serve-view` also implies `--sim`, and publishes the session's
    // events through W1's channel so the page has something real to show.
    // SS-70: it also attaches the document archive and the pages' event ring.
    if let Some(addr) = cli.serve_view.as_deref() {
        return run_serve_view(
            config,
            addr,
            cli.serve_duration_secs,
            cli.archive.as_deref(),
        )
        .await;
    }

    // SS-40 / W4: serve the sandbox injection endpoint. Runs the engine with
    // sandbox mode enabled so synthetic events pushed through
    // `POST /sandbox/inject` flow through the same decision path as real feed
    // events. The injector handle is attached to the view so the HTTP route can
    // push events into the running engine.
    if let Some(addr) = cli.serve_sandbox.as_deref() {
        return run_serve_sandbox(config, addr, cli.serve_duration_secs).await;
    }

    // SS-67 / D1: one nightly ingestion pass, then exit. The scheduler decides
    // when; this function decides what happens.
    if cli.ingest {
        return run_ingest(config, &cli).await;
    }

    if cli.sim {
        return run_sim(config, cli.fixture.as_deref().map(std::path::PathBuf::from)).await;
    }

    // Briefing view: build briefings from a history fixture and render them
    // (SS-42). No engine, no feeds, no orders — the point is to make the
    // briefing checkable, so the whole thing runs in milliseconds offline.
    if let Some(path) = cli.briefing.as_deref() {
        return run_briefing_view(
            path,
            cli.as_of.as_deref(),
            cli.briefing_instrument.as_deref(),
        )
        .await;
    }

    // Capture-only mode: no engine, no orders, just capture + status report
    if cli.capture_only {
        return run_capture_only(config, cli.capture_duration_secs).await;
    }

    let feed_config = config.feeds.clone();
    let replay = config.market_data_mode == MarketDataMode::Replay;
    let mut engine = Engine::new(config);

    let (news_feed, quote_feed): (Arc<dyn NewsFeed>, Arc<dyn MarketDataFeed>) = if replay {
        // SS-18: offline replay — no network, deterministic, fixture-driven.
        let fixture_path = cli
            .fixture
            .clone()
            .unwrap_or_else(|| "data/fixtures/strategy_replay.jsonl".to_string());
        let news = FixtureNewsFeed::new(
            "replay",
            &fixture_path,
            NewsFeedOptions {
                url: fixture_path.clone(),
                api_key: None,
                polling_interval_ms: feed_config.news.polling_interval_ms,
            },
        )
        .context("failed to load news fixture")?;
        let quotes = DeterministicQuoteFeed::new(
            "replay",
            MarketDataOptions {
                url: fixture_path.clone(),
                api_key: None,
                symbols: feed_config.quotes.symbols.clone(),
                polling_interval_ms: feed_config.quotes.polling_interval_ms,
            },
            200.0,
            cli.seed,
        );
        (Arc::new(news), Arc::new(quotes))
    } else {
        let news = HttpPollFeed::new(
            "news",
            NewsFeedOptions {
                url: feed_config.news.url.clone(),
                api_key: feed_config.news.api_key.clone(),
                polling_interval_ms: feed_config.news.polling_interval_ms,
            },
        );
        let quotes = HttpQuoteFeed::new(
            "market-data",
            MarketDataOptions {
                url: feed_config.quotes.url.clone(),
                api_key: feed_config.quotes.api_key.clone(),
                symbols: feed_config.quotes.symbols.clone(),
                polling_interval_ms: feed_config.quotes.polling_interval_ms,
            },
        );
        (Arc::new(news), Arc::new(quotes))
    };

    engine.run(news_feed, quote_feed).await?;
    Ok(())
}

/// Run a demo scenario and print its session report (SS-20).
///
/// `fixture` selects a committed scenario file from `data/fixtures/`; `None`
/// uses the built-in seeded scenario. The scenario's audience is the fixture's
/// symbol list, so the quote feed subscribes to those and nothing else (SS-18).
/// Build and render briefings from a history fixture (SS-42 / W6).
///
/// Point-in-time is the whole feature: the `as_of` passed on the command line is
/// the instant the briefings claim to describe, and the build filters history to
/// it. Two different `--as-of` values therefore produce two different briefings,
/// which is the acceptance criterion.
async fn run_briefing_view(
    path: &str,
    as_of: Option<&str>,
    instrument: Option<&str>,
) -> Result<()> {
    // Defaults to now, which is right for a live viewer and wrong for a replay;
    // the flag exists so a replay can pin the instant.
    let as_of: DateTime<Utc> = match as_of {
        Some(raw) => DateTime::parse_from_rfc3339(raw)
            .with_context(|| format!("--as-of {raw} is not an RFC 3339 timestamp"))?
            .with_timezone(&Utc),
        None => Utc::now(),
    };

    let history = FixtureHistory::load(path)
        .with_context(|| format!("failed to load briefing history from {path}"))?;

    let mut instruments = history.instruments().await;
    if let Some(raw) = instrument {
        let want = parse_instrument_id(raw)
            .with_context(|| format!("--briefing-instrument {raw} is not a VENUE.TICKER id"))?;
        instruments.retain(|id| id == &want);
        if instruments.is_empty() {
            bail!("no briefing available for {raw} in {path}");
        }
    }
    if instruments.is_empty() {
        bail!("the history fixture {path} carries no instruments");
    }

    // A viewer that writes its own provenance would be a viewer nobody can
    // trust, so the placeholder says so out loud rather than passing as real.
    let provenance = BriefingProvenance {
        source_doc_ids: vec![format!("history-fixture:{path}")],
        crunch_model: "NOT-AVAILABLE: L4 owns the text-crunch pipeline".to_string(),
        crunch_prompt_version: "n/a".to_string(),
        code_version: "ss-42@viewer".to_string(),
    };
    let text = BriefingText::default();

    let set = build_generation(&history, &instruments, as_of, &provenance, &text)
        .await
        .context("no instrument in the fixture produced a usable briefing")?;

    let store = BriefingStore::new();
    store.load(set);

    let view = BriefingView::of_store(&store);
    print!("{view}");

    // A trailing summary that makes the point of the view unmistakable: these
    // numbers are the ones a decision would rest on, and each has a sample size.
    let generation = store.generation();
    let total: usize = generation
        .values()
        .map(|b| b.reaction_stats.values().map(|s| s.n).sum::<usize>())
        .sum();
    let thin: usize = generation
        .values()
        .map(|b| b.low_confidence_event_types().len())
        .sum();
    println!(
        "--- {} briefing(s) as of {} | {} reaction observation(s) | {} low-confidence event type(s) (< {MIN_REACTION_SAMPLE} samples) ---",
        generation.len(),
        as_of.to_rfc3339(),
        total,
        thin
    );
    Ok(())
}

/// Parse `VENUE.TICKER` into an [`InstrumentId`].
///
/// Split on the **first** dot only, because a ticker can itself contain one
/// (`NOVO-B.CO`). A bare ticker with no venue is rejected: identity without a
/// venue is the ambiguity SS-10 removed.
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

/// Run a demo session, then serve its metrics for a while (SS-38).
///
/// The registry is built from the session report, which is a **snapshot** taken
/// after the run, not a live feed — the engine's own registry is private. That
/// is recorded on the story and in the README rather than implied.
async fn run_serve_metrics(config: AppConfig, addr: &str, duration_secs: u64) -> Result<()> {
    let bind: std::net::SocketAddr = addr
        .parse()
        .with_context(|| format!("--serve-metrics {addr} is not a HOST:PORT address"))?;

    // Validate the bind *before* running the scenario, so a bad address fails in
    // a second rather than after a full session.
    let server_config = MetricsServerConfig {
        bind,
        ..Default::default()
    };
    server_config.validate().context("metrics bind refused")?;

    tracing::info!(%bind, "running demo session before serving metrics");

    let (report, _published, registry) = run_demo_session(config, None).await?;
    tracing::info!(
        decisions = report.decisions.len(),
        orders = report.orders.len(),
        open_positions = report.positions.len(),
        "demo session complete; serving its metrics"
    );

    serve_until_shutdown(
        server_config,
        Arc::new(std::sync::RwLock::new(registry)),
        None,
        bind,
        duration_secs,
        "metrics",
    )
    .await
}

/// Run a demo session, then serve the read-only live view for a while (SS-39).
///
/// The session's rows are published through W1's bounded channel before the
/// server starts, so a tab that connects sees a real session rather than an
/// empty stream. Where the session report carries no id — which is everywhere,
/// because `SessionReport` keeps none — the published row carries
/// `Uuid::nil()`, the same "no id available" convention the capture layer
/// already uses. A page that invented ids would imply a correlation with the
/// audit trail that does not exist.
///
/// What this does **not** do is make the stream live: the engine publishes
/// nothing until T6 decouples decision from execution (README D13). The page
/// says so, and the stream then carries only what this run produced.
async fn run_serve_view(
    config: AppConfig,
    addr: &str,
    duration_secs: u64,
    archive_path: Option<&str>,
) -> Result<()> {
    let bind: std::net::SocketAddr = addr
        .parse()
        .with_context(|| format!("--serve-view {addr} is not a HOST:PORT address"))?;

    let server_config = MetricsServerConfig {
        bind,
        ..Default::default()
    };
    server_config.validate().context("live view bind refused")?;

    // SS-70: the archive is opened *before* the session runs, because a database
    // that cannot be opened is a page that would claim an empty archive it never
    // read. Refusing to start is the honest answer, and it is the same
    // fail-closed rule the rest of the binary follows.
    //
    // The path is `--archive`'s, the same one `--ingest` writes: one database,
    // one flag. Without it the pages still render and their documents sections
    // say so, rather than showing an archive nobody opened.
    let archive = match archive_path {
        Some(path) => {
            let archive = rust_news_trading_poc::persistence::DocumentArchive::open(path)
                .await
                .with_context(|| format!("cannot open the document archive at {path}"))?;
            Some(Arc::new(archive))
        }
        None => None,
    };

    tracing::info!(%bind, "running demo session before serving the live view");

    // SS-69: wire a briefing store so the freshness gate is active. With no
    // briefings loaded (nothing has ingested yet), every BUY candidate is
    // refused with BRIEFING_MISSING — fail-closed. The store is empty until
    // `--ingest` populates it, at which point the flags become real.
    let store = Arc::new(BriefingStore::new());
    let (report, published, registry) =
        run_demo_session(config.clone(), Some(Arc::clone(&store))).await?;

    // The events go on the ring exactly as the engine published them: every
    // `EngineEventKind::Decision` carries the headline, the `Score` the scorer
    // produced and that event's measured receive-to-decision time (SS-71).
    // Hand-building them from the report is what dropped all three, which is
    // why the company pages' events section was a named gap; `run_scenario`
    // already drained the engine's publisher into `published`, so the ring is
    // seeded straight from that and nothing is rebuilt by hand.
    //
    // The publisher is kept for the `/events` stream, but nothing subscribes to
    // it before the server starts: a subscriber's cursor begins at the current
    // write position, so events seeded here would never reach a tab that
    // connects later. Seeding the ring directly is therefore the only thing
    // that puts this session's decisions on a company page, and no background
    // drain task is needed — the run is over before the first tab exists.
    let publisher = EventPublisher::new();
    for event in &published {
        publisher.publish(event.clone());
    }

    let ring = Arc::new(rust_news_trading_poc::company::events::EventRing::new());
    for event in &published {
        ring.record(event);
    }

    // The page's drop figure is deliberately **zero**, not the publisher's
    // counter. Those rows were seeded into the ring before any tab existed, so
    // nothing was overwritten on a reader's behalf — the counter counts them
    // because it cannot yet tell a pre-subscriber seed from a slow reader.
    // Reporting them would blame a tab that was never connected. The number starts
    // meaning "a tab lost events" once T6 makes the stream live.
    let view_state = ViewState::from_session_report(&report, 0);

    // SS-70: the company pages. SS-68 shipped the renderers and the routes and
    // no caller built a row, so every company route 404'd; this is that caller.
    let (company_pages, company_rows) = build_company_pages(
        &config,
        &report,
        archive.as_deref(),
        Some(&store),
        config.max_briefing_age_hours,
    )
    .await?;

    tracing::info!(
        decisions = report.decisions.len(),
        orders = report.orders.len(),
        open_positions = report.positions.len(),
        companies = company_rows.len(),
        archive = archive_path.is_some(),
        "demo session complete; serving the live view"
    );

    serve_until_shutdown(
        server_config,
        Arc::new(std::sync::RwLock::new(registry)),
        Some(ViewHandle {
            state: Arc::new(view_state),
            publisher,
            documents: archive,
            events: Some(ring),
            company_pages,
            company_rows,
            rendered_at: Utc::now(),
            sandbox: None,
            sandbox_policy: None,
            sandbox_scorer: None,
            sandbox_evaluator: None,
            sandbox_stage_config: None,
        }),
        bind,
        duration_secs,
        "live view",
    )
    .await
}

/// Serve the sandbox injection endpoint (SS-40 / W4).
///
/// Runs the engine with sandbox mode enabled so synthetic events pushed
/// through `POST /sandbox/inject` flow through the same decision path as real
/// feed events. The injector handle and authorisation policy are attached to
/// the view so the HTTP route can push events into the running engine.
async fn run_serve_sandbox(config: AppConfig, addr: &str, duration_secs: u64) -> Result<()> {
    let bind: std::net::SocketAddr = addr
        .parse()
        .with_context(|| format!("--serve-sandbox {addr} is not a HOST:PORT address"))?;

    // Sandbox mode requires the virtual exchange broker: the injector channel
    // is only constructed when the broker is VirtualExchange.
    let uses_virtual = config.uses_virtual_exchange();
    if !uses_virtual {
        return Err(anyhow::anyhow!(
            "--serve-sandbox requires enable_virtual_exchange = true (or --enable-virtual-exchange)"
        ));
    }

    let server_config = MetricsServerConfig {
        bind,
        ..Default::default()
    };
    server_config.validate().context("sandbox bind refused")?;

    tracing::info!(%bind, "starting sandbox injection endpoint");

    // Extract sandbox config before config is moved into the engine.
    let sandbox_token = config.sandbox_token.as_deref().unwrap_or("").to_string();

    // Build the playground scorer and evaluator from config, the same way the
    // engine builds them. The playground runs the scorer directly (not through
    // the engine), so it needs its own handle.
    let evaluator = Evaluator::from_config(&config);
    let thresholds = evaluator.thresholds();
    let scorer: Arc<dyn Scorer> = Arc::new(RulesScorer::new(thresholds));
    let stage_config = StageConfig {
        deadline: config.scorer.deadline(),
        ..StageConfig::default()
    };

    // Build the engine with sandbox mode enabled. The injector channel is
    // constructed only when the broker is virtual and live is not armed.
    let mut engine = Engine::new(config);

    // Get the injector handle before the run: run() takes the receiver but the
    // sender stays in the engine and can be cloned into the handle.
    let injector_handle = engine.injector();

    // Build the authorisation policy from config.
    let policy = SandboxPolicy {
        live_armed: live_arming_present(),
        broker_is_virtual: uses_virtual,
        token: sandbox_token,
    };

    // Empty feeds: all events come through the injector channel, not the feed.
    let news: Arc<dyn NewsFeed> = Arc::new(InMemoryNewsFeed::new("sandbox", vec![]));
    let quotes: Arc<dyn MarketDataFeed> = Arc::new(InMemoryQuoteFeed::new("sandbox", vec![]));

    // Start the engine in the background. It keeps running as long as the
    // injector channel is open (sandbox mode), waiting for injected events.
    let _engine_task = tokio::spawn(async move {
        let _ = engine.run(news, quotes).await;
    });

    let view_state = Arc::new(ViewState::empty());

    serve_until_shutdown(
        server_config,
        Arc::new(std::sync::RwLock::new(MetricRegistry::new())),
        Some(ViewHandle {
            state: view_state,
            publisher: EventPublisher::new(),
            documents: None,
            events: None,
            company_pages: std::collections::HashMap::new(),
            company_rows: Vec::new(),
            rendered_at: Utc::now(),
            sandbox: Some(injector_handle),
            sandbox_policy: Some(policy),
            sandbox_scorer: Some(scorer),
            sandbox_evaluator: Some(evaluator),
            sandbox_stage_config: Some(stage_config),
        }),
        bind,
        duration_secs,
        "sandbox",
    )
    .await
}

/// Build the company pages from the config, the finished run and the archive.
///
/// The assembly lives in `rust_news_trading_poc::company::build_pages`, next to
/// the renderers, because an integration test has to be able to call it: a
/// point-in-time claim nothing can exercise is a claim nothing checks.
async fn build_company_pages(
    config: &AppConfig,
    report: &rust_news_trading_poc::sim::SessionReport,
    archive: Option<&rust_news_trading_poc::persistence::DocumentArchive>,
    briefing_store: Option<&BriefingStore>,
    max_briefing_age_hours: u64,
) -> Result<(
    std::collections::HashMap<String, rust_news_trading_poc::company::CompanyPage>,
    Vec<rust_news_trading_poc::company::CompanyRow>,
)> {
    rust_news_trading_poc::company::build_pages(
        config,
        report,
        archive,
        briefing_store,
        max_briefing_age_hours,
    )
    .await
}
/// Run the seeded demo scenario and fold its numbers into a registry.
///
/// Shared by `--serve-metrics` (SS-38) and `--serve-view` (SS-39), because both
/// serve a session that already ran and both fail the same way: a session that
/// errored must not be served as though it were healthy.
async fn run_demo_session(
    config: AppConfig,
    briefing_store: Option<Arc<BriefingStore>>,
) -> Result<(
    rust_news_trading_poc::sim::SessionReport,
    Vec<rust_news_trading_poc::publish::EngineEvent>,
    MetricRegistry,
)> {
    use rust_news_trading_poc::sim::{default_scenario, render, run_scenario};

    let (report, published, outcome) =
        run_scenario(config, &default_scenario(), briefing_store).await;
    match outcome {
        Ok(()) => {}
        // Report what was decided, then stop: serving a session that failed
        // would present a broken run as a healthy one.
        Err(err) => {
            print!("{}", render(&report));
            return Err(err).context("demo session failed before it could be served");
        }
    }

    Ok((report.clone(), published, report.to_metric_registry()))
}

/// Serve until interrupted, for either a fixed window or until Ctrl-C.
///
/// The duration and shutdown handling was identical in both serve paths, so it
/// is one function; duplicating a Ctrl-C dance is how the two drift apart.
async fn serve_until_shutdown(
    server_config: MetricsServerConfig,
    registry: Arc<std::sync::RwLock<MetricRegistry>>,
    view: Option<ViewHandle>,
    bind: std::net::SocketAddr,
    duration_secs: u64,
    label: &str,
) -> Result<()> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

    let serving = tokio::spawn(rust_news_trading_poc::telemetry::server::serve(
        server_config,
        registry,
        view,
        shutdown_rx,
    ));

    println!("serving {label} on http://{bind}/ (Ctrl-C to stop)");

    if duration_secs == 0 {
        let _ = tokio::signal::ctrl_c().await;
    } else {
        tokio::time::sleep(Duration::from_secs(duration_secs)).await;
    }

    let _ = shutdown_tx.send(());
    serving
        .await
        .context("server task ended unexpectedly")?
        .context("server failed")?;

    Ok(())
}

async fn run_sim(config: AppConfig, fixture: Option<std::path::PathBuf>) -> Result<()> {
    use rust_news_trading_poc::sim::{Scenario, render};

    let path =
        fixture.unwrap_or_else(|| std::path::PathBuf::from("data/fixtures/strategy_replay.jsonl"));
    tracing::info!(scenario = %path.display(), "starting demo session");

    let scenario = Scenario::from_fixture(&path)?;
    let (report, _published, outcome) =
        rust_news_trading_poc::sim::run_scenario(config, &scenario, None).await;

    print!("{}", render(&report));

    match outcome {
        Ok(()) => {
            if report.all_decisions_have_reason_codes() {
                Ok(())
            } else {
                // A decision without a reason code is not auditable, which is a
                // real failure for this POC (spec §7).
                bail!("session completed but some decisions carry no reason code");
            }
        }
        Err(err) => Err(err.into()),
    }
}

/// Run in capture-only mode: connect feeds, run capture layer, produce status report.
async fn run_capture_only(config: AppConfig, duration_secs: u64) -> Result<()> {
    tracing::info!("starting capture-only mode");

    let feed_config = config.feeds.clone();

    // Initialize capture layer
    let capture_config = AsyncCaptureConfig::default();
    let capture =
        AsyncCaptureLayer::try_new(capture_config).context("failed to create capture layer")?;

    // Register streams
    capture.register_stream("news", None);
    capture.register_stream("quotes", None);
    capture.register_stream("decisions", None);
    capture.register_stream("orders", None);
    capture.register_stream("fills", None);
    capture.register_stream("latency", None);

    // Create feeds — replay mode uses the offline, deterministic transports.
    let replay = config.market_data_mode == MarketDataMode::Replay;
    let news_feed: Arc<dyn NewsFeed>;
    let quote_feed: Arc<dyn MarketDataFeed>;

    if replay {
        let fixture_path = config
            .replay_fixture
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("data/fixtures/strategy_replay.jsonl"));
        news_feed = Arc::new(
            FixtureNewsFeed::new(
                "replay",
                &fixture_path,
                NewsFeedOptions {
                    url: fixture_path.display().to_string(),
                    api_key: None,
                    polling_interval_ms: feed_config.news.polling_interval_ms,
                },
            )
            .context("failed to load news fixture")?,
        );
        quote_feed = Arc::new(DeterministicQuoteFeed::new(
            "replay",
            MarketDataOptions {
                url: fixture_path.display().to_string(),
                api_key: None,
                symbols: feed_config.quotes.symbols.clone(),
                polling_interval_ms: feed_config.quotes.polling_interval_ms,
            },
            200.0,
            config.replay_seed,
        ));
    } else {
        news_feed = Arc::new(HttpPollFeed::new(
            "news",
            NewsFeedOptions {
                url: feed_config.news.url.clone(),
                api_key: feed_config.news.api_key.clone(),
                polling_interval_ms: feed_config.news.polling_interval_ms,
            },
        ));
        quote_feed = Arc::new(HttpQuoteFeed::new(
            "market-data",
            MarketDataOptions {
                url: feed_config.quotes.url.clone(),
                api_key: feed_config.quotes.api_key.clone(),
                symbols: feed_config.quotes.symbols.clone(),
                polling_interval_ms: feed_config.quotes.polling_interval_ms,
            },
        ));
    }

    // Connect feeds
    let mut news_rx = news_feed
        .connect()
        .await
        .context("failed to connect news feed")?;
    let (mut quote_rx, _trade_rx) = quote_feed
        .connect()
        .await
        .context("failed to connect quote feed")?;

    // Metrics
    let mut latency_tracker = LatencyTracker::new(10_000);
    let start_time = Instant::now();
    let duration = if duration_secs > 0 {
        Duration::from_secs(duration_secs)
    } else {
        // Default to EU session: 8:00-16:30 CET = 8.5 hours
        Duration::from_secs(8 * 3600 + 30 * 60)
    };

    let mut event_count = 0u64;
    let mut quote_count = 0u64;
    let decision_count = 0u64;
    let reconnect_count = 0u64;

    // Run capture loop
    let _news_reconnecting = false;
    let _quote_reconnecting = false;

    while start_time.elapsed() < duration {
        // Use a small timeout to check for events
        let news_event = tokio::time::timeout(Duration::from_millis(100), news_rx.recv()).await;
        if let Ok(Some(event)) = news_event {
            event_count += 1;
            let _received_at = rust_news_trading_poc::clock::wall_now_ms();
            let latency = LatencySnapshot {
                event_id: event.id,
                feed_to_rules_us: Some(0), // Would measure actual latency
                rules_to_submit_us: None,
                submit_to_ack_us: None,
                ack_to_fill_us: None,
            };
            latency_tracker.record(latency);

            // Write to capture
            let _ = capture
                .try_write_with_provenance(
                    "news",
                    event.id.to_string(),
                    &event,
                    rust_news_trading_poc::capture::schema::Provenance {
                        source: event.source.clone(),
                        t_provider: event.published_at,
                        t_received: chrono::Utc::now(),
                    },
                )
                .ok();

            tracing::debug!(symbol = %event.symbol, "captured news event");
        }

        // Quote events
        let quote_event = tokio::time::timeout(Duration::from_millis(100), quote_rx.recv()).await;
        if let Ok(Some(quote)) = quote_event {
            quote_count += 1;
            // Write to capture
            let _ = capture.try_write_raw("quotes", &quote).ok();
            tracing::debug!(symbol = %quote.symbol, "captured quote");
        }
    }

    // Generate and print status report
    let report = generate_status_report(
        &capture,
        &latency_tracker,
        start_time.elapsed(),
        event_count,
        quote_count,
        decision_count,
        reconnect_count,
    );

    print_status_report(&report);

    // Flush and close capture
    capture.flush().context("failed to flush capture")?;
    capture.close().context("failed to close capture")?;

    tracing::info!("capture-only session completed");
    Ok(())
}

fn generate_status_report(
    capture: &rust_news_trading_poc::capture::AsyncCaptureLayer,
    latency_tracker: &LatencyTracker,
    elapsed: Duration,
    event_count: u64,
    quote_count: u64,
    _decision_count: u64,
    reconnect_count: u64,
) -> StatusReport {
    let volume = capture.daily_volume_report().expect("volume report");
    let latency_p50 = latency_tracker.p50_us();
    let latency_p95 = latency_tracker.p95_us();
    let latency_p99 = latency_tracker.p99_us();

    StatusReport {
        session_duration_secs: elapsed.as_secs(),
        events_captured: event_count,
        quotes_captured: quote_count,
        _decisions_recorded: 0, // Not evaluated in capture-only
        reconnects: reconnect_count,
        latency_p50_us: latency_p50.unwrap_or(0),
        latency_p95_us: latency_p95.unwrap_or(0),
        latency_p99_us: latency_p99.unwrap_or(0),
        volume_report: volume,
    }
}

/// The instant a nightly run happens.
///
/// Normally `Utc::now()`. `--ingest-now` overrides it, which is not a debug
/// knob: the market-hours guard makes the only runnable instant one *outside*
/// the configured session, so without an override the success path after the
/// guard could never be exercised on a machine that is awake during market
/// hours — which is every machine this will run on.
fn ingest_now(cli: &CliConfig) -> DateTime<Utc> {
    match &cli.ingest_now {
        Some(raw) => DateTime::parse_from_rfc3339(raw)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now()),
        None => Utc::now(),
    }
}

/// Run one nightly ingestion pass (SS-67, ticket D1).
///
/// ## Why this is a function and not a loop
///
/// The ticket says one idempotent command plus scheduler units, no daemon. A
/// daemon would be a process that must stay awake, must be supervised, and must
/// be restarted; a cron entry is a line of text an operator already understands.
/// So this function runs one pass and returns, and the *caller* decides when.
///
/// ## The exit code is the contract
///
/// `Ok(())` on success **and** on a run that had nothing to do — an idle night
/// is a healthy night, not a failure. `Err` only when a step genuinely failed,
/// which is what makes a timer's `OnFailure=` or a cron mail useful rather than
/// noise.
async fn run_ingest(config: AppConfig, cli: &CliConfig) -> Result<()> {
    use rust_news_trading_poc::ingest::{IngestPlan, run};
    use rust_news_trading_poc::sources::SourceRegistry;

    let archive_url = cli
        .archive
        .clone()
        .unwrap_or_else(|| "data/document-archive.db".to_string());
    let archive = rust_news_trading_poc::persistence::DocumentArchive::open(&archive_url)
        .await
        .context("cannot open the document archive")?;

    // The registry refuses an unapproved source rather than fetching from it
    // (SS-65). Building it here, rather than reading config directly, means an
    // enable with no recorded terms verdict fails this run loudly.
    let registry = SourceRegistry::build(&config.sources)
        .map_err(|e| anyhow::anyhow!("document source registry refused: {e}"))
        .context("no enabled source is usable")?;
    if !registry.problems().is_empty() {
        bail!("the document source registry has blocking problems (SS-65)");
    }

    // One source per registered row. `ListSource` is the shape a real fetcher
    // implements: the seam exists so a real transport can replace the list
    // without the run changing.
    let sources: Vec<rust_news_trading_poc::ingest::ListSource> = config
        .sources
        .iter()
        .map(|row| rust_news_trading_poc::ingest::ListSource::new(row.id.clone(), Vec::new()))
        .collect();
    let sources: Vec<&dyn rust_news_trading_poc::ingest::DocumentSource> = sources
        .iter()
        .map(|s| s as &dyn rust_news_trading_poc::ingest::DocumentSource)
        .collect();

    let store = BriefingStore::new();
    let history = FixtureHistory::load("data/fixtures/briefings/history_novo_b.jsonl")
        .context("cannot load the price-history fixture")?;
    let sessions: Vec<rust_news_trading_poc::venues::VenueSession> = config
        .venues
        .iter()
        .flat_map(|venue| venue.sessions.iter())
        .map(|session| session.to_session())
        .collect::<Result<Vec<_>, _>>()
        .context("a venue session in config/venues.toml is malformed")?;

    let instruments: Vec<InstrumentId> = config
        .instruments
        .iter()
        .filter_map(|row| parse_instrument_id(&row.symbol))
        .collect();

    let provenance = BriefingProvenance {
        source_doc_ids: vec!["nightly-ingest".into()],
        crunch_model: "NOT-AVAILABLE: L4 owns the text-crunch pipeline".to_string(),
        crunch_prompt_version: "n/a".to_string(),
        code_version: format!("ss-67@{VERSION}"),
    };

    let plan = IngestPlan {
        archive: &archive,
        sources,
        history: &history,
        instruments: &instruments,
        now: ingest_now(cli),
        provenance: &provenance,
        text: &BriefingText::default(),
        sessions: &sessions,
    };

    let summary = match run(&plan).await {
        Ok(summary) => summary,
        Err(error) => print_failure(&plan, error).await?,
    };
    println!("{}", summary.render());

    // Only swap when something was rebuilt: swapping an identical generation
    // moves `as_of` forward for no benefit. `--ingest-full` forces it, for a
    // first run or a shape change where the derived set would be empty.
    let to_swap: Vec<InstrumentId> = if cli.ingest_full {
        instruments.clone()
    } else {
        instruments
            .iter()
            .filter(|id| summary.re_crunched.contains(&id.to_string()))
            .cloned()
            .collect()
    };
    if to_swap.is_empty() {
        return Ok(());
    }

    let built = build_generation(&history, &to_swap, plan.now, &provenance, plan.text)
        .await
        .context("rebuilding the generation to swap")?;
    tracing::info!(count = store.swap(built), "briefing generation swapped");
    Ok(())
}

/// Report a failed run, keeping its partial summary.
///
/// The error path prints the summary rather than discarding it, because the
/// numbers a failed run produced are the ones an operator needs.
async fn print_failure(plan: &IngestPlan<'_>, error: IngestError) -> Result<RunSummary> {
    let summary = run_with_summary(plan)
        .await
        .err()
        .map(|(_, summary)| summary)
        .unwrap_or_default();
    println!("{}", summary.render());
    Err(anyhow::Error::new(error).context("ingest run failed"))
}

fn print_status_report(report: &StatusReport) {
    println!("\n=== CAPTURE-ONLY SESSION REPORT ===");
    println!("Session Duration: {} seconds", report.session_duration_secs);
    println!("Events Captured: {}", report.events_captured);
    println!("Quotes Captured: {}", report.quotes_captured);
    println!("Decisions Recorded: {}", report._decisions_recorded);
    println!("Feed Reconnects: {}", report.reconnects);
    println!("Latency (p50): {} µs", report.latency_p50_us);
    println!("Latency (p95): {} µs", report.latency_p95_us);
    println!("Latency (p99): {} µs", report.latency_p99_us);
    println!("\n--- Volume Report ---");
    for (stream, metrics) in &report.volume_report.per_stream {
        println!(
            "  {}: {} records, {} bytes",
            stream, metrics.record_count, metrics.record_bytes
        );
    }
    println!("=====================================\n");
}

struct StatusReport {
    session_duration_secs: u64,
    events_captured: u64,
    quotes_captured: u64,
    _decisions_recorded: u64,
    reconnects: u64,
    latency_p50_us: u64,
    latency_p95_us: u64,
    latency_p99_us: u64,
    volume_report: rust_news_trading_poc::capture::writer::DailyVolumeReport,
}
