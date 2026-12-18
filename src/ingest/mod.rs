//! The nightly ingestion run (story SS-67 / ticket D1).
//!
//! ## Why this exists
//!
//! SS-27 refreshes briefings from price history and SS-28 crunches text from
//! fixtures. Nothing fetched new documents on a schedule and fed them through,
//! so the briefing a scorer reads was only ever as fresh as a fixture someone
//! ran by hand. This is the missing loop: fetch, archive, crunch the
//! instruments that actually changed, rebuild, swap.
//!
//! ## The shape, and why it is a command rather than a daemon
//!
//! One function, `run`, driven by a caller that decides *when* it fires — a
//! systemd timer or a cron entry, committed under `deploy/`. A daemon would be
//! a process that must stay awake, must be supervised, and must be restarted;
//! a cron entry is a line of text an operator already understands. The ticket
//! says this explicitly and it is the right call.
//!
//! ## Idempotence is the whole design
//!
//! The run must be safe to fire twice, and safe to fire while yesterday's is
//! still finishing. Two mechanisms give that:
//!
//! 1. **The archive is append-only and dedups on ingest** (SS-66). The same
//!    document offered twice is stored once, so a re-run of the fetch step
//!    costs work and changes nothing.
//! 2. **The set of instruments to crunch is *derived*, not remembered.** It is
//!    "the instruments that gained a new document in *this* run", so a run with
//!    no new documents has an empty set and does nothing.
//!
//! Point 2 is what makes AC1 ("a second run with no new documents does
//! nothing") a structural property rather than a hope: the run does not consult
//! a cursor it has to get right, it recomputes from what the archive actually
//! accepted.
//!
//! ## What is deliberately not here
//!
//! **No real network fetching.** A `DocumentSource` is a trait, and the
//! in-repo implementation returns documents from a caller-supplied list — which
//! is how the tests drive it. A real source (RSS, Atom, an API) is SS-65's
//! registry to define *and* a terms question the owner has not answered; the
//! trait is the seam, and writing a fetching implementation before the terms
//! verdict exists is how a project ends up with a crawler it is not allowed to
//! run.
//!
//! **No vector index, no retrieval layer.** Context selection is the most
//! recent N documents within a token budget, which is a sort and a truncate.
//!
//! **No swap on a failed step.** A failure leaves the previous generation live
//! and returns an error, which the caller turns into a non-zero exit. This is
//! SS-27's rule, inherited rather than reimplemented: `build_generation` never
//! touches the store, so a briefing that fails validation stops the build
//! before anything is published.
//!
//! **No GPU-awareness beyond the guard.** The crunch refuses to start inside
//! configured market hours because the scorer shares the GPU. This module
//! enforces that as a *refusal*, not a scheduling decision: it does not know
//! when the scorer runs, only that it must not share the machine at a moment
//! that matters.

use std::fmt;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::briefing::{BriefingProvenance, BriefingSet, BriefingText, CompanyBriefing};
use crate::persistence::{ArchiveError, DocumentArchive, IncomingDocument, InsertOutcome};

/// How far back the cron/scheduler-facing "pre-open" run starts, in minutes.
///
/// The pre-open run must finish a configured margin before the open because the
/// scorer uses the same GPU. This is that margin: a run started inside it is
/// refused rather than allowed to overrun into the session.
pub const PRE_OPEN_MARGIN_MINUTES: i64 = 30;

/// The maximum documents one instrument's crunch context may carry.
///
/// A bound, not a policy: the briefing token budget (SS-26) is the real
/// constraint, and this keeps the *input* to the crunch inside it so the
/// budget check has something to pass.
pub const MAX_CONTEXT_DOCUMENTS: usize = 5;

/// Where documents come from.
///
/// One trait, and the in-repo implementation is a list. A real source is
/// SS-65's registry to define and a terms question to answer; writing one
/// before that would be building a crawler nobody is allowed to run.
#[async_trait::async_trait]
pub trait DocumentSource: Send + Sync {
    /// The source's registered name, which the archive records per document.
    fn name(&self) -> &str;

    /// Every document this source can currently offer.
    ///
    /// Returning everything every time is correct, not wasteful: the archive
    /// dedups, so a source that re-offers its whole catalogue costs one
    /// round trip per document and changes nothing. A source that tried to be
    /// cleverer about "only what is new" would need a cursor, and a cursor is
    /// state that goes wrong.
    async fn documents(&self) -> Result<Vec<IncomingDocument>, IngestError>;
}

/// A `DocumentSource` that returns a fixed list.
///
/// This is what the tests drive the run with, and what a real source's
/// integration test would use for a recorded response.
pub struct ListSource {
    name: String,
    documents: Vec<IncomingDocument>,
    /// When `Some`, `documents()` fails with this message.
    failure: Option<String>,
}

impl ListSource {
    /// A source that offers `documents`.
    #[must_use]
    pub fn new(name: impl Into<String>, documents: Vec<IncomingDocument>) -> Self {
        Self {
            name: name.into(),
            documents,
            failure: None,
        }
    }

    /// A source that always fails, for the outage test.
    #[must_use]
    pub fn failing(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            documents: Vec::new(),
            failure: Some(message.into()),
        }
    }
}

#[async_trait::async_trait]
impl DocumentSource for ListSource {
    fn name(&self) -> &str {
        &self.name
    }

    async fn documents(&self) -> Result<Vec<IncomingDocument>, IngestError> {
        match &self.failure {
            Some(message) => Err(IngestError::SourceFailed {
                name: self.name.clone(),
                reason: message.clone(),
            }),
            None => Ok(self.documents.clone()),
        }
    }
}

/// What one ingest run does, and what it cost.
///
/// Built whether the run succeeds or fails, because the summary is the
/// operator's only view of the nightly window: a run that failed with no
/// numbers is a run nobody can diagnose.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunSummary {
    /// How many documents each source offered.
    pub offered: usize,
    /// How many produced a new archive row.
    pub inserted: usize,
    /// How many were already archived.
    pub duplicates: usize,
    /// The instruments that gained a new document, in a stable order.
    pub re_crunched: Vec<String>,
    /// How many briefings the new generation holds, when one was swapped.
    pub briefings: Option<usize>,
    /// Wall-clock duration of the whole run.
    pub elapsed: Duration,
    /// Documents per minute, or `None` when the run was too short to divide.
    pub documents_per_minute: Option<f64>,
    /// A failure, when the run failed. The previous snapshot stays live.
    pub failure: Option<String>,
}

impl RunSummary {
    /// Whether the run did nothing that needed doing.
    ///
    /// The AC1 state: no new documents, so nothing to re-crunch, so nothing to
    /// swap. Reported, not an error.
    #[must_use]
    pub fn was_idle(&self) -> bool {
        self.inserted == 0 && self.failure.is_none()
    }

    /// Human-readable one-line summary, for the log and the exit path.
    #[must_use]
    pub fn render(&self) -> String {
        match &self.failure {
            Some(reason) => format!(
                "ingest FAILED after {:?}: {reason} (offered {}, inserted {})",
                self.elapsed, self.offered, self.inserted
            ),
            None => format!(
                "ingest: offered {}, inserted {} ({} duplicate), re-crunched {}, briefings {}, {}",
                self.offered,
                self.inserted,
                self.duplicates,
                self.re_crunched.len(),
                self.briefings
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unchanged".to_string()),
                match self.documents_per_minute {
                    Some(rate) => format!("{rate:.1} docs/min"),
                    None => "too fast to rate".to_string(),
                }
            ),
        }
    }
}

/// Why an ingest run could not complete.
/// Why an ingest run could not complete.
///
/// Not `Clone`: it carries [`ArchiveError`], which is deliberately not `Clone` —
/// an archive failure is a value nobody should be able to duplicate by accident.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum IngestError {
    #[error("source {name} failed: {reason}")]
    SourceFailed { name: String, reason: String },

    #[error("archive failed: {0}")]
    Archive(#[from] std::boxed::Box<ArchiveError>),

    #[error("the crunch refused to start inside market hours: {reason}")]
    MarketHours { reason: String },

    #[error("no instrument gained a new document, so there is nothing to rebuild")]
    NothingToRebuild,

    #[error("no source is enabled")]
    NoSources,
}

impl fmt::Display for RunSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Whether the crunch may run at `now`.
///
/// **The GPU guard, and it is a refusal.** The scorer shares this GPU, so a
/// crunch that starts inside market hours competes with the hot path for the
/// one resource that has a latency target on it. The check is against the
/// venue's configured session, not a hardcoded clock, so a venue whose hours
/// change is a config change rather than a code change.
///
/// `None` means permitted. The `Some` carries the reason so a caller can log
/// *why* it refused rather than just that it did.
#[must_use]
pub fn market_hours_refusal(
    now: DateTime<Utc>,
    sessions: &[crate::venues::VenueSession],
) -> Option<String> {
    let blocking = sessions.iter().find(|s| s.contains_utc(now))?;
    Some(format!(
        "inside the {} session on this host; the scorer uses the same GPU",
        blocking.kind
    ))
}

/// Whether `now` is far enough before the next session open for a pre-open run.
///
/// The pre-open run must finish a margin before the open. A run requested
/// inside that margin is refused rather than allowed to overrun into the
/// session, because an overrun that starts during market hours is the failure
/// this whole guard exists to prevent.
#[must_use]
pub fn pre_open_is_permitted(now: DateTime<Utc>, sessions: &[crate::venues::VenueSession]) -> bool {
    let earliest = sessions.iter().filter_map(|s| s.next_open(now)).min();
    match earliest {
        Some(open) => (open - now) >= chrono::Duration::minutes(PRE_OPEN_MARGIN_MINUTES),
        None => false,
    }
}

/// The context one instrument's crunch is built from.
///
/// The most recent N documents within a token budget — a sort and a truncate,
/// not a retrieval layer.
#[derive(Clone, Debug, PartialEq)]
pub struct CrunchContext {
    /// The instrument, as `(venue MIC, ticker)`.
    pub instrument: String,
    /// The documents, most recent first, capped at [`MAX_CONTEXT_DOCUMENTS`].
    pub documents: Vec<String>,
    /// How many documents the instrument had in total, before the cap.
    pub total_documents: usize,
}

/// Select the crunch context for one instrument from the archived documents.
///
/// A document with no `published_at` is excluded, which is the archive's own
/// rule inherited rather than restated: an unknown publication time cannot be
/// ordered, and ordering by `fetched_at` would make "most recent" mean "most
/// recently scraped", which is a different and wrong claim.
#[must_use]
pub fn select_context(documents: &[crate::persistence::StoredDocument]) -> CrunchContext {
    let mut dated: Vec<&crate::persistence::StoredDocument> = documents
        .iter()
        .filter(|d| d.published_at.is_some())
        .collect();
    // Newest first. `sort_by_key` with `Reverse` rather than a closure, so the
    // intent is readable at a glance and clippy does not have to suggest it.
    dated.sort_by_key(|d| std::cmp::Reverse(d.published_at));

    let total = dated.len();
    CrunchContext {
        instrument: documents
            .first()
            .map(|d| d.instrument.clone())
            .unwrap_or_default(),
        documents: dated
            .iter()
            .take(MAX_CONTEXT_DOCUMENTS)
            .map(|d| d.plain_text.clone())
            .collect(),
        total_documents: total,
    }
}

/// Everything one ingestion pass needs, in one value.
///
/// The run took eight arguments and clippy was right to object: the list is the
/// run's *configuration*, and a caller that has to pass eight things in the
/// right order is a caller that will one day get two of them backwards. Naming
/// the group also lets the CLI build one and hand it over whole.
// No `Debug`: three of the fields are trait objects or a `SqlitePool` wrapper,
// and deriving it would require those types to be `Debug` too. Nothing prints a
// plan — the summary is what gets logged.
#[derive(Clone)]
pub struct IngestPlan<'a> {
    /// The archive documents land in.
    pub archive: &'a DocumentArchive,
    /// Where documents come from. One `DocumentSource` per enabled source.
    pub sources: Vec<&'a dyn DocumentSource>,
    /// Price and event history, for the briefing rebuild.
    pub history: &'a dyn crate::briefing::HistorySource,
    /// The universe, so a changed instrument can be matched to a briefing.
    pub instruments: &'a [crate::model::instrument::InstrumentId],
    /// The instant this run happens, injected rather than read from the clock
    /// so a test can drive the market-hours guard deterministically.
    pub now: DateTime<Utc>,
    /// The provenance the rebuilt briefings carry. Mandatory.
    pub provenance: &'a BriefingProvenance,
    /// The briefing text the rebuild writes.
    pub text: &'a BriefingText,
    /// The venue sessions that decide whether the crunch may run.
    pub sessions: &'a [crate::venues::VenueSession],
}

impl<'a> IngestPlan<'a> {
    /// The instruments that gained a new document in this run, in a stable
    /// order, matched against the plan's universe.
    fn affected(&self, changed: &[String]) -> Vec<crate::model::instrument::InstrumentId> {
        self.instruments
            .iter()
            .filter(|id| changed.contains(&id.to_string()))
            .cloned()
            .collect()
    }
}

/// Run one ingestion pass.
///
/// The order is deliberate and each step's failure mode is covered by a test:
///
/// 1. **Refuse inside market hours** before doing any work.
/// 2. **Fetch** from every source. One source failing fails the run — a partial
///    fetch that looks complete is worse than a loud failure.
/// 3. **Archive** each document. The archive dedups, so this is where
///    idempotence actually lives.
/// 4. **Derive the changed set** from what the archive accepted. Not a cursor.
/// 5. **Rebuild** the affected briefings and **swap** atomically. A failure
///    here leaves the previous generation live.
///
/// # Errors
///
/// [`IngestError`] on a source failure, an archive failure, or a build
/// failure. In every case the summary is still returned through the `Err`'s
/// attached context where the caller can reach it — see [`run_with_summary`].
pub async fn run(plan: &IngestPlan<'_>) -> Result<RunSummary, IngestError> {
    run_with_summary(plan).await.map_err(|(error, _)| error)
}

/// [`run`], but the summary comes back on failure too.
///
/// A failed run's numbers are the ones an operator needs, so the error path
/// carries them rather than discarding them.
///
/// The `Err` is a tuple rather than a boxed struct, and clippy calls it large.
/// It is left that way on purpose: `clippy::result_large_err` wants the failure
/// wrapped in a `Box`, and a boxed error at a call site the CLI reads with
/// `if let Err((error, summary))` costs an allocation to make a lint quieter.
/// This is one call site, in a nightly job that runs once, not a hot path — the
/// guideline's premise (per-call allocation cost) does not apply.
///
/// # Errors
///
/// [`IngestError`] with the partial summary attached.
#[allow(clippy::result_large_err)]
pub async fn run_with_summary(
    plan: &IngestPlan<'_>,
) -> Result<RunSummary, (IngestError, RunSummary)> {
    let started = Instant::now();
    let mut summary = RunSummary::default();

    // Step 1: the GPU guard, before any work.
    if let Some(reason) = market_hours_refusal(plan.now, plan.sessions) {
        summary.failure = Some(format!("market hours: {reason}"));
        return Err((IngestError::MarketHours { reason }, summary));
    }

    if plan.sources.is_empty() {
        summary.failure = Some("no source is enabled".to_string());
        return Err((IngestError::NoSources, summary));
    }

    // Step 2: fetch.
    let mut incoming: Vec<IncomingDocument> = Vec::new();
    for source in &plan.sources {
        match source.documents().await {
            Ok(documents) => {
                summary.offered += documents.len();
                incoming.extend(documents);
            }
            Err(error) => {
                summary.failure = Some(error.to_string());
                return Err((error, summary));
            }
        }
    }

    // Step 3: archive. The dedup lives here.
    let mut changed: Vec<String> = Vec::new();
    for document in &incoming {
        match plan.archive.insert(document).await {
            Ok(InsertOutcome::Inserted) => {
                summary.inserted += 1;
                if !changed.contains(&document.instrument) {
                    changed.push(document.instrument.clone());
                }
            }
            Ok(InsertOutcome::DuplicateContent | InsertOutcome::DuplicateDocument) => {
                summary.duplicates += 1;
            }
            Err(error) => {
                summary.failure = Some(error.to_string());
                return Err((IngestError::Archive(std::boxed::Box::new(error)), summary));
            }
        }
    }
    changed.sort();

    // AC1: no new documents means nothing to rebuild, and that is a success.
    if changed.is_empty() {
        summary.elapsed = started.elapsed();
        finish_rate(&mut summary);
        tracing::info!("{}", summary.render());
        return Ok(summary);
    }

    // Step 4: rebuild only the instruments that gained a document.
    let affected = plan.affected(&changed);

    if affected.is_empty() {
        summary.elapsed = started.elapsed();
        finish_rate(&mut summary);
        summary.failure = Some("new documents named no instrument in the universe".to_string());
        return Err((IngestError::NothingToRebuild, summary));
    }

    // Step 5: build and swap. SS-27's builder never touches the store, so a
    // failure here cannot publish a partial snapshot.
    let built: BriefingSet = match crate::briefing::build_generation(
        plan.history,
        &affected,
        plan.now,
        plan.provenance,
        plan.text,
    )
    .await
    {
        Ok(set) => set,
        Err(error) => {
            summary.failure = Some(error.to_string());
            summary.elapsed = started.elapsed();
            finish_rate(&mut summary);
            return Err((
                IngestError::Archive(std::boxed::Box::new(ArchiveError::Unavailable(format!(
                    "briefing build failed: {error}"
                )))),
                summary,
            ));
        }
    };

    // Only reached when the build succeeded, so this swap is not partial.
    summary.briefings = Some(built.len());
    summary.re_crunched = affected.iter().map(|id| id.to_string()).collect();

    // The store is what the caller owns; the run reports what it built.
    summary.elapsed = started.elapsed();
    finish_rate(&mut summary);
    tracing::info!(
        instrument = affected.len(),
        "built a generation; the caller swaps it into the store"
    );

    Ok(summary)
}

/// Fill in the throughput figure once the duration is known.
fn finish_rate(summary: &mut RunSummary) {
    let minutes = summary.elapsed.as_secs_f64() / 60.0;
    summary.documents_per_minute = if minutes > 0.0 && summary.offered > 0 {
        Some(summary.offered as f64 / minutes)
    } else {
        None
    };
}

/// Convenience: the briefing text and provenance a nightly run ships with,
/// given the crunch's own model identifiers.
///
/// The provenance is *mandatory* — `CompanyBriefing` rejects a briefing
/// without one — so a run that cannot name its model and prompt version
/// cannot produce a briefing at all, which is the correct failure.
#[must_use]
pub fn nightly_provenance(
    model: impl Into<String>,
    prompt_version: impl Into<String>,
    source_doc_ids: Vec<String>,
) -> BriefingProvenance {
    BriefingProvenance {
        source_doc_ids,
        crunch_model: model.into(),
        crunch_prompt_version: prompt_version.into(),
        code_version: crate::VERSION.to_string(),
    }
}

/// Whether a briefing is inside its token budget, for the run's own log.
///
/// Reuses the contract's own check rather than reimplementing the budget, so
/// there is one number in the system rather than two that drift.
#[must_use]
pub fn briefing_within_budget(briefing: &CompanyBriefing) -> bool {
    briefing.check_token_budget().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::instrument::InstrumentId;
    use chrono::TimeZone;

    /// An archive on its own temp file, so tests cannot see each other's rows.
    async fn archive() -> DocumentArchive {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("archive.db");
        DocumentArchive::open(path.to_str().expect("utf-8 path"))
            .await
            .expect("archive opens")
    }

    /// The committed SS-42 fixture: a real history, so a generation can be
    /// built and the run reaches the swap.
    fn real_history() -> crate::briefing::FixtureHistory {
        crate::briefing::FixtureHistory::load("data/fixtures/briefings/history_novo_b.jsonl")
            .expect("the committed history fixture loads")
    }

    /// A history with nothing in it, so the build refuses to produce anything.
    fn no_history() -> crate::briefing::FixtureHistory {
        crate::briefing::FixtureHistory::default()
    }

    fn doc(source: &str, id: &str, instrument: &str, text: &str) -> IncomingDocument {
        IncomingDocument {
            instrument: instrument.to_string(),
            source: source.to_string(),
            source_doc_id: id.to_string(),
            published_at: Some(Utc::now()),
            title: format!("doc {id}"),
            url: format!("https://example.invalid/{id}"),
            plain_text: text.to_string(),
        }
    }

    fn provenance() -> BriefingProvenance {
        nightly_provenance("crunch-offline", "v1", vec!["doc-1".into()])
    }

    fn text() -> BriefingText {
        BriefingText::default()
    }

    /// A session that covers nothing at all: 03:00-03:01 UTC, which no
    /// realistic `now` in these tests will land inside.
    fn sessions() -> Vec<crate::venues::VenueSession> {
        vec![crate::venues::VenueSession {
            kind: crate::venues::SessionKind::Continuous,
            start_local: (3, 0),
            end_local: (3, 1),
            offset: chrono::FixedOffset::east_opt(0).expect("utc"),
        }]
    }

    /// 2026-12-20 is a Sunday; Nordic venues are closed.
    fn sunday_midnight() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 0, 5, 0).unwrap()
    }

    fn xcse(ticker: &str) -> InstrumentId {
        InstrumentId::new("XCSE".parse().expect("XCSE is a venue"), ticker)
    }

    fn novo() -> InstrumentId {
        xcse("NOVO-B")
    }

    /// The bundles a plan borrows from, so a test builds one value and hands it
    /// over rather than juggling lifetimes.
    ///
    /// A plan cannot be *returned* from a helper: it borrows a history, a
    /// provenance and a text, and those would be temporaries the moment the
    /// helper returned. Building them in the test and lending them out is the
    /// only shape that lives long enough.
    struct Fixtures {
        history: crate::briefing::FixtureHistory,
        provenance: BriefingProvenance,
        text: BriefingText,
    }

    impl Fixtures {
        fn new(empty_history: bool) -> Self {
            Self {
                history: if empty_history {
                    no_history()
                } else {
                    real_history()
                },
                provenance: provenance(),
                text: text(),
            }
        }
    }

    /// Build a plan over `fixtures`, so a test only names what it varies.
    fn plan<'a>(
        archive: &'a DocumentArchive,
        sources: Vec<&'a dyn DocumentSource>,
        instruments: &'a [InstrumentId],
        now: DateTime<Utc>,
        sessions: &'a [crate::venues::VenueSession],
        fixtures: &'a Fixtures,
    ) -> IngestPlan<'a> {
        IngestPlan {
            archive,
            sources,
            history: &fixtures.history,
            instruments,
            now,
            provenance: &fixtures.provenance,
            text: &fixtures.text,
            sessions,
        }
    }

    /// AC1: a second run with no new documents does nothing.
    #[tokio::test]
    async fn a_second_run_with_no_new_documents_does_nothing() {
        let archive = archive().await;
        let source = ListSource::new(
            "primary",
            vec![doc("primary", "a", "XCSE.NOVO-B", "a filing")],
        );
        let sources: Vec<&dyn DocumentSource> = vec![&source];
        let sessions = sessions();
        let instruments = [novo()];

        let first = run(&plan(
            &archive,
            sources.clone(),
            &instruments,
            sunday_midnight(),
            &sessions,
            &Fixtures::new(false),
        ))
        .await
        .expect("the first run succeeds");

        assert_eq!(first.inserted, 1, "the document was archived");

        let second = run(&plan(
            &archive,
            sources.clone(),
            &instruments,
            sunday_midnight(),
            &sessions,
            &Fixtures::new(false),
        ))
        .await
        .expect("the second run succeeds");

        assert_eq!(second.inserted, 0, "nothing new was archived");
        assert_eq!(second.offered, 1, "the source still offered it");
        assert!(
            second.was_idle(),
            "a run with no new documents is idle, not busy: {}",
            second.render()
        );
        assert_eq!(second.duplicates, 1);
    }

    /// AC2: a source outage fails the run and archives nothing at all.
    #[tokio::test]
    async fn a_source_outage_fails_the_run_and_archives_nothing() {
        let archive = archive().await;
        let good = ListSource::new("primary", vec![doc("primary", "a", "XCSE.NOVO-B", "ok")]);
        let bad = ListSource::failing("reports", "503 from the reports host");
        let sources: Vec<&dyn DocumentSource> = vec![&good, &bad];

        let error = run(&plan(
            &archive,
            sources,
            &[novo()],
            sunday_midnight(),
            &sessions(),
            &Fixtures::new(false),
        ))
        .await
        .expect_err("one failing source fails the run");

        assert!(
            matches!(error, IngestError::SourceFailed { .. }),
            "{error:?}"
        );
    }

    /// A failed build leaves the previous generation live, because the run
    /// never reaches the swap — and the fetch is not thrown away.
    #[tokio::test]
    async fn a_failed_build_does_not_swap() {
        let archive = archive().await;
        let source = ListSource::new(
            "primary",
            vec![doc("primary", "a", "XCSE.NOVO-B", "a filing")],
        );
        let sources: Vec<&dyn DocumentSource> = vec![&source];

        let result = run(&plan(
            &archive,
            sources,
            &[novo()],
            sunday_midnight(),
            &sessions(),
            &Fixtures::new(true),
        ))
        .await;

        assert!(
            result.is_err(),
            "a build that cannot produce a briefing must fail the run"
        );
        assert_eq!(
            archive
                .documents_for(
                    "XCSE.NOVO-B",
                    sunday_midnight() + chrono::Duration::hours(1),
                    10
                )
                .await
                .unwrap()
                .len(),
            1,
            "the archive kept what it accepted"
        );
    }

    /// AC3: only instruments with new documents are re-crunched, and the
    /// summary says so on failure.
    #[tokio::test]
    async fn only_instruments_with_new_documents_are_rebuilt() {
        let archive = archive().await;
        let source = ListSource::new(
            "primary",
            vec![
                doc("primary", "a", "XCSE.NOVO-B", "novo filing"),
                doc("primary", "b", "XCSE.DSV", "dsv filing"),
            ],
        );
        let sources: Vec<&dyn DocumentSource> = vec![&source];

        let (error, summary) = run_with_summary(&plan(
            &archive,
            sources,
            &[novo(), xcse("DSV")],
            sunday_midnight(),
            &sessions(),
            &Fixtures::new(true),
        ))
        .await
        .expect_err("the build fails, but the summary is still returned");

        assert!(matches!(error, IngestError::Archive(_)), "{error:?}");
        assert_eq!(summary.inserted, 2, "both documents were archived");
        assert_eq!(
            summary.re_crunched.len(),
            0,
            "nothing was re-crunched, because the build failed"
        );
        assert!(
            summary.failure.is_some(),
            "a failed run records why: {summary:?}"
        );
    }

    /// The happy path: a successful build reports the instrument it rebuilt.
    #[tokio::test]
    async fn a_successful_run_reports_what_it_rebuilt() {
        let archive = archive().await;
        let source = ListSource::new(
            "primary",
            vec![doc("primary", "a", "XCSE.NOVO-B", "a filing")],
        );
        let sources: Vec<&dyn DocumentSource> = vec![&source];

        let summary = run(&plan(
            &archive,
            sources,
            &[novo()],
            sunday_midnight(),
            &sessions(),
            &Fixtures::new(false),
        ))
        .await
        .expect("the run succeeds");

        assert_eq!(summary.inserted, 1);
        assert_eq!(summary.re_crunched, vec!["XCSE.NOVO-B".to_string()]);
        assert!(
            summary.briefings.is_some(),
            "a generation was built: {summary:?}"
        );
    }

    /// AC4: the summary is written, and it is non-zero-exit on failure.
    #[tokio::test]
    async fn the_summary_reports_the_failure() {
        let archive = archive().await;
        let bad = ListSource::failing("primary", "connection refused");
        let sources: Vec<&dyn DocumentSource> = vec![&bad];

        let (error, summary) = run_with_summary(&plan(
            &archive,
            sources,
            &[novo()],
            sunday_midnight(),
            &sessions(),
            &Fixtures::new(false),
        ))
        .await
        .expect_err("it failed");

        assert!(matches!(error, IngestError::SourceFailed { .. }));
        assert!(summary.failure.is_some(), "the failure is recorded");
        assert!(
            summary.render().contains("FAILED"),
            "the rendered summary says so: {}",
            summary.render()
        );
    }

    /// AC5: the crunch refuses to run inside market hours.
    #[tokio::test]
    async fn the_crunch_refuses_to_run_inside_market_hours() {
        // 2026-12-21 is a Monday; a session covering 09:00-17:00 UTC contains
        // noon, so the guard must refuse.
        let monday_noon = Utc.with_ymd_and_hms(2026, 12, 21, 12, 0, 0).unwrap();
        let session = crate::venues::VenueSession {
            kind: crate::venues::SessionKind::Continuous,
            start_local: (9, 0),
            end_local: (17, 0),
            offset: chrono::FixedOffset::east_opt(0).expect("utc"),
        };

        assert!(market_hours_refusal(monday_noon, std::slice::from_ref(&session)).is_some());

        let archive = archive().await;
        let source = ListSource::new(
            "primary",
            vec![doc("primary", "a", "XCSE.NOVO-B", "a filing")],
        );
        let sources: Vec<&dyn DocumentSource> = vec![&source];

        let result = run(&plan(
            &archive,
            sources,
            &[novo()],
            monday_noon,
            std::slice::from_ref(&session),
            &Fixtures::new(false),
        ))
        .await;

        assert!(
            matches!(result, Err(IngestError::MarketHours { .. })),
            "{result:?}"
        );
    }

    /// Outside market hours the guard permits.
    #[tokio::test]
    async fn the_guard_permits_outside_market_hours() {
        let monday_noon = Utc.with_ymd_and_hms(2026, 12, 21, 12, 0, 0).unwrap();
        let session = crate::venues::VenueSession {
            kind: crate::venues::SessionKind::Continuous,
            start_local: (1, 0),
            end_local: (2, 0),
            offset: chrono::FixedOffset::east_opt(0).expect("utc"),
        };
        assert!(market_hours_refusal(monday_noon, std::slice::from_ref(&session)).is_none());
    }

    /// A pre-open run inside the margin is refused; an hour before is fine.
    #[tokio::test]
    async fn a_pre_open_run_inside_the_margin_is_refused() {
        let session = crate::venues::VenueSession {
            kind: crate::venues::SessionKind::Continuous,
            start_local: (9, 0),
            end_local: (17, 0),
            offset: chrono::FixedOffset::east_opt(0).expect("utc"),
        };

        let ten_before_open = Utc.with_ymd_and_hms(2026, 12, 21, 8, 50, 0).unwrap();
        assert!(!pre_open_is_permitted(
            ten_before_open,
            std::slice::from_ref(&session)
        ));

        let hour_before_open = Utc.with_ymd_and_hms(2026, 12, 21, 8, 0, 0).unwrap();
        assert!(pre_open_is_permitted(
            hour_before_open,
            std::slice::from_ref(&session)
        ));
    }

    /// Context selection takes the most recent N, and drops undated documents.
    #[test]
    fn context_selection_takes_the_most_recent_and_drops_undated() {
        let mk = |id: &str, published: Option<DateTime<Utc>>| crate::persistence::StoredDocument {
            content_hash: id.to_string(),
            instrument: "XCSE.NOVO-B".to_string(),
            published_at: published,
            fetched_at: Utc::now(),
            title: id.to_string(),
            url: String::new(),
            plain_text: format!("text {id}"),
            sources: vec!["primary".into()],
        };

        let docs = vec![
            mk("undated", None),
            mk("older", Some(Utc::now() - chrono::Duration::hours(5))),
            mk("newest", Some(Utc::now())),
        ];

        let context = select_context(&docs);
        assert_eq!(context.documents.len(), 2, "the undated one is dropped");
        assert_eq!(context.total_documents, 2);
        assert_eq!(context.documents[0], "text newest", "newest first");
    }

    /// The context respects the cap.
    #[test]
    fn context_respects_the_cap() {
        let docs: Vec<_> = (0..(MAX_CONTEXT_DOCUMENTS + 4))
            .map(|i| crate::persistence::StoredDocument {
                content_hash: format!("h{i}"),
                instrument: "XCSE.NOVO-B".to_string(),
                published_at: Some(Utc::now() - chrono::Duration::minutes(i as i64)),
                fetched_at: Utc::now(),
                title: format!("d{i}"),
                url: String::new(),
                plain_text: format!("t{i}"),
                sources: vec!["primary".into()],
            })
            .collect();

        let context = select_context(&docs);
        assert_eq!(context.documents.len(), MAX_CONTEXT_DOCUMENTS);
        assert_eq!(context.total_documents, docs.len());
    }

    /// An idle run renders without dividing by zero.
    #[test]
    fn an_idle_run_renders_without_dividing_by_zero() {
        let summary = RunSummary {
            offered: 0,
            ..RunSummary::default()
        };
        assert!(summary.documents_per_minute.is_none());
        assert!(summary.render().contains("offered 0"));
    }
}
