//! The pulse's knowledge graph, opened once and served by one thread.
//!
//! Every in-process user of the graph sends a request here instead of
//! opening a store of its own: archive ingest, the `graph_query` tool,
//! utility feedback, the pipeline and vigil syncs, the boot stats cache and
//! the extractor's pending scan. An embedded store admits one opener at a
//! time and every open re-runs the schema check, so a store per call was a
//! lock fight between the pulse's own callers and a cost paid each time.
//! (Extraction itself is the exception: recall-echo opens a store of its
//! own for it, which is why it only runs against a server.)
//!
//! ```text
//! reset · TTL cleanup · scheduler · comms ──┐
//! graph_query · feedback · stats · syncs ───┼──▶ queue (64, FIFO) ──▶ graph thread
//! extractor pending scan ───────────────────┘    oneshot replies      │
//!                                         embeds text? ─▶ model-cache guard
//!                                         first request ─▶ open, keep open
//!                                         every operation ─▶ deadline
//! ```
//!
//! - **In order.** One request at a time, as they arrived: an archive queued
//!   for ingest is in the store before any later request runs, and every
//!   request waits behind the whole-archive ingests queued before it.
//! - **Only ingest, feedback and recall never wait for room.**
//!   [`GraphHandle::ingest`] and [`GraphHandle::record_feedback`] only try
//!   to queue; a full queue is a WARN and the request is dropped (an archive
//!   stays on disk, not ingested). [`GraphHandle::recall_episodes`] is
//!   answered [`GraphServiceError::Busy`] instead, and a conversation turn
//!   waits for recall at most [`RECALL_DEADLINE`] in all ([`TurnRecall`]); a
//!   recall whose caller stopped waiting is dropped unserved. Every other
//!   request waits for room and for its answer.
//! - **A few recalls at a time.** A pulse has at most
//!   [`MAX_RECALLS_IN_FLIGHT`] recalls queued or served; another asked
//!   meanwhile is [`GraphServiceError::RecallsWaiting`] at once. Recalls
//!   whose turns gave up cannot fill the queue and push out an ingest.
//! - **Deadlines.** An operation gets 30 s (ingest, the syncs and opening the
//!   store get 300 s). One that runs past it is answered with a timeout, and
//!   the store is dropped and reopened on the next request; so is a store
//!   whose connection or credentials failed.
//! - **Contained.** A panic while serving a request is caught: it is logged
//!   with the request's kind, the store is dropped, and serving goes on. If
//!   the thread ever dies anyway, the first request to find it gone says so
//!   at WARN.
//! - **Quiet when broken.** A store that will not open is logged once per
//!   kind of failure and tried again at most once a minute; in between,
//!   requests fail at once.
//! - **The embedded store is the pulse's.** Once opened it is held while
//!   the pulse runs, so recall-echo's CLI, MCP and hooks cannot open the
//!   same store. When one of them holds it first, one WARN names the store
//!   and points to `[graph] mode = "server"`, and every caller is told the
//!   same.
//! - **Complete ingests are recorded** in the pulse's ingest ledger, which
//!   the boot catch-up reads ([`crate::graph_ingest`]): all chunks written,
//!   and for an untrusted archive its never-extract mark made.
//! - **Every ingest records its author** in the pulse's author record
//!   ([`crate::graph_authors`]), from the archive's header, before any of its
//!   episodes can be recalled; a turn recalls only what its sender may see
//!   ([`TurnRecall`]).
//! - **The pulse's own mode.** A pulse whose `pulse-null.toml` says
//!   `[graph] mode = "server"` never gets an embedded store: a
//!   `.recall-echo.toml` that is missing, unreadable or not in server mode
//!   is refused, naming both files.
//! - **No download unasked.** Before a request that embeds text, the model
//!   cache is checked. With `[graph] allow_model_download` off and a file
//!   missing, ingest, recall, the pipeline and vigil syncs and `graph_query`
//!   search/episodes are refused with one WARN naming the cache; the rest
//!   still run.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use recall_echo::graph::error::GraphError;
use recall_echo::graph::types::{
    EpisodeSearchResult, PipelineDocuments, PipelineSyncReport, VigilSyncReport,
};
use recall_echo::graph::utility::OutcomeKind;
use recall_echo::graph::{GraphMemory, IngestContext};
use tokio::sync::{mpsc, oneshot};

use crate::config::Config;
use crate::graph_authors::{ArchiveAuthors, Audience, Authorship};
use crate::graph_extract::GraphExtractor;
use crate::graph_ingest::{IngestLedger, HEADER_BYTES};
use crate::tools::graph_query::GraphQueryMode;

/// Requests waiting beyond the one being served.
const QUEUE_CAPACITY: usize = 64;
/// How long a store that failed to open is left before the next attempt.
const REOPEN_AFTER: Duration = Duration::from_secs(60);
/// Longest a stats, feedback, query, recall or pending-scan operation runs.
const QUICK_DEADLINE: Duration = Duration::from_secs(30);
/// Longest an ingest, a sync or opening the store runs. Opening can include
/// a schema migration.
const LONG_DEADLINE: Duration = Duration::from_secs(300);

// ── Errors ───────────────────────────────────────────────────────────────

/// Why the store is not serving. Each kind is logged once per outage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoreFailure {
    /// Another process holds the embedded store.
    Locked,
    /// The store mode or `memory/.recall-echo.toml` is wrong or unreadable.
    Config,
    /// A file the store needs could not be read or created.
    Io,
    /// The database refused: engine or schema.
    Database,
    /// The connection or its credentials failed.
    Connection,
    /// The store did not answer within its deadline.
    TimedOut,
    Other,
}

impl StoreFailure {
    fn of(err: &GraphError) -> Self {
        match err {
            _ if lost_connection(err) => Self::Connection,
            GraphError::Locked(_) => Self::Locked,
            GraphError::Parse(_) => Self::Config,
            GraphError::Io(_) => Self::Io,
            GraphError::Db(_) | GraphError::Migration(_) => Self::Database,
            _ => Self::Other,
        }
    }
}

/// What a caller is told when the embedded store is held by another
/// process. A statement of the situation, not an instruction: callers
/// include the pulse's own model.
const LOCKED_STORE: &str = "the embedded graph store (memory/graph/surreal) is locked by \
     another process, or briefly by a schema migration. The pulse holds its embedded store while \
     it runs, so recall-echo's CLI, MCP and hooks cannot open the same store then. The store \
     mode is [graph] mode in memory/.recall-echo.toml, matching pulse-null.toml; with \
     mode = \"server\" they share the graph";

impl StoreFailure {
    /// What a graph caller is told when the store is unavailable for this
    /// reason.
    fn explain(&self) -> String {
        match self {
            Self::Locked => LOCKED_STORE.to_string(),
            kind => format!("the graph store is unavailable ({kind})"),
        }
    }
}

impl fmt::Display for StoreFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Locked => "locked",
            Self::Config => "bad config",
            Self::Io => "io",
            Self::Database => "database",
            Self::Connection => "connection",
            Self::TimedOut => "timed out",
            Self::Other => "other",
        })
    }
}

/// Why a graph request was not served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphServiceError {
    /// The store did not open. The service logs it, once per kind.
    #[error("{}", .0.explain())]
    Unavailable(StoreFailure),
    /// The request embeds text and the model is not cached. The service
    /// logs it, once.
    #[error("the embedding model is not cached in {}", .0.display())]
    ModelNotCached(PathBuf),
    /// The operation ran past its deadline; the store was dropped. The
    /// service logs it, once per outage.
    #[error("the graph request took longer than {}s", .0.as_secs())]
    TimedOut(Duration),
    /// The store's connection or credentials failed; the store was dropped.
    /// The service logs it, once per outage.
    #[error("the graph store connection failed: {0}")]
    Disconnected(String),
    /// Serving the request panicked. The service logs it.
    #[error("the graph request failed unexpectedly")]
    Panicked,
    /// The request ran and failed.
    #[error("{0}")]
    Failed(String),
    /// The service is gone: the pulse is shutting down, or its thread died
    /// (said once at WARN).
    #[error("the graph service has stopped")]
    Stopped,
    /// The queue was full and the caller does not wait for room. Nothing
    /// logs it.
    #[error("the graph queue is full")]
    Busy,
    /// The pulse already has [`MAX_RECALLS_IN_FLIGHT`] recalls queued or
    /// served: ordinary when turns overlap, or one gave up behind an ingest.
    /// Nothing logs it.
    #[error("{MAX_RECALLS_IN_FLIGHT} recalls are already waiting on the graph")]
    RecallsWaiting,
}

impl GraphServiceError {
    /// Already logged by the service, or expected at shutdown: a caller logs
    /// it at debug, so an outage is not a WARN per request.
    #[must_use]
    pub fn is_reported(&self) -> bool {
        !matches!(self, Self::Failed(_) | Self::Busy | Self::RecallsWaiting)
    }
}

/// A store error as the service answers it: a connection or credentials
/// failure drops the store, anything else is the request's own failure.
fn failed(err: GraphError) -> GraphServiceError {
    if lost_connection(&err) {
        GraphServiceError::Disconnected(err.to_string())
    } else {
        GraphServiceError::Failed(err.to_string())
    }
}

/// The connection broke or the server refused the credentials: an open
/// store that is no use until it is opened again.
fn lost_connection(err: &GraphError) -> bool {
    use surrealdb::types::NotAllowedError;
    matches!(err, GraphError::Db(db) if db.is_connection()
        || matches!(db.not_allowed_details(), Some(NotAllowedError::Auth(_))))
}

// ── What requests carry and answer ──────────────────────────────────────

/// Entity, relationship and episode counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphCounts {
    pub entities: u64,
    pub relationships: u64,
    pub episodes: u64,
}

/// One episode a recall query returned. `text` is its abstract, else its
/// overview, else its content.
#[derive(Debug, Clone, PartialEq)]
pub struct Recalled {
    pub score: f64,
    pub log_number: Option<i64>,
    /// The label its archive was ingested under: `conversation-NNN` for the
    /// pulse's own archives, a CLI session id for recall-echo's.
    pub session_id: String,
    pub id: String,
    pub text: String,
}

/// Utility feedback on the entities one turn retrieved.
#[derive(Debug, Clone)]
pub struct Feedback {
    pub correlation_id: String,
    pub outcome: OutcomeKind,
    pub retrieved: Vec<String>,
    pub used: Vec<String>,
}

/// A `graph_query` answer: text for the model, and the entity ids it shows.
pub type QueryAnswer = (String, Vec<String>);

/// What happens to an archive's episodes once they are in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extraction {
    /// Hand the archive to the extractor now.
    Now,
    /// Leave it pending: a later catch-up may extract it.
    Later,
    /// Never extract it: its episodes are marked done, so no catch-up or
    /// backfill runs a model over text the pulse does not trust (#148).
    Never,
}

impl Extraction {
    /// Only the owner's sessions are extracted (now when the pulse extracts,
    /// else left pending); a guest's or a peer's never are.
    #[must_use]
    pub fn for_session(owner: bool, pulse_extracts: bool) -> Self {
        match (owner, pulse_extracts) {
            (true, true) => Self::Now,
            (true, false) => Self::Later,
            (false, _) => Self::Never,
        }
    }
}

/// What [`GraphHandle::ingest`] and [`GraphHandle::record_feedback`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    Queued,
    /// The queue was full; the request was dropped.
    Full,
    /// The service has stopped.
    Stopped,
}

type Reply<T> = oneshot::Sender<Result<T, GraphServiceError>>;

enum Request {
    Ingest {
        archive: PathBuf,
        extraction: Extraction,
        done: Option<oneshot::Sender<()>>,
    },
    Feedback(Feedback),
    /// Drop the open store; the next request opens it again.
    Close {
        done: oneshot::Sender<()>,
    },
    Call(Call),
}

/// A request whose caller waits for the answer.
enum Call {
    RecallEpisodes {
        query: String,
        limit: usize,
        reply: Reply<Vec<Recalled>>,
        /// Held while the recall is queued or served.
        lane: RecallLane,
    },
    Stats {
        reply: Reply<GraphCounts>,
    },
    Query {
        mode: GraphQueryMode,
        query: String,
        limit: usize,
        reply: Reply<QueryAnswer>,
    },
    SyncPipeline {
        docs: PipelineDocuments,
        reply: Reply<PipelineSyncReport>,
    },
    SyncVigil {
        signals: PathBuf,
        outcomes: PathBuf,
        reply: Reply<VigilSyncReport>,
    },
    UnextractedLogs {
        reply: Reply<Vec<u32>>,
    },
    NeverExtract {
        log_number: u32,
        reply: Reply<()>,
    },
}

impl Request {
    /// What the request is, for the log.
    fn kind(&self) -> &'static str {
        match self {
            Self::Ingest { .. } => "ingest",
            Self::Feedback(_) => "feedback",
            Self::Close { .. } => "close",
            Self::Call(call) => call.kind(),
        }
    }
}

impl Call {
    fn kind(&self) -> &'static str {
        match self {
            Self::RecallEpisodes { .. } => "recall",
            Self::Stats { .. } => "stats",
            Self::Query { .. } => "query",
            Self::SyncPipeline { .. } => "pipeline sync",
            Self::SyncVigil { .. } => "vigil sync",
            Self::UnextractedLogs { .. } => "pending scan",
            Self::NeverExtract { .. } => "never-extract mark",
        }
    }
}

// ── Handles ─────────────────────────────────────────────────────────────

/// Queues extraction for an archive just ingested, by log number.
type ExtractionQueue = Arc<OnceLock<Box<dyn Fn(u32) + Send + Sync>>>;

/// Whether the graph thread ended abnormally, shared with every handle.
#[derive(Debug, Default)]
struct Health {
    died: AtomicBool,
    reported: AtomicBool,
}

impl Health {
    /// Say that `what` failed because the service is gone: at WARN, once,
    /// when its thread died; at debug when it simply shut down.
    fn stopped(&self, what: &str) {
        if !self.died.load(Ordering::SeqCst) {
            tracing::debug!("graph: service stopped; {what}");
        } else if !self.reported.swap(true, Ordering::SeqCst) {
            tracing::warn!(
                "graph: the graph thread has died; {what}, and every graph request fails until \
                 the pulse restarts"
            );
        }
    }
}

/// Marks the service dead if its thread unwinds.
struct DeathWatch(Arc<Health>);

impl Drop for DeathWatch {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.died.store(true, Ordering::SeqCst);
        }
    }
}

/// What the pulse's own config tells its graph service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphOptions {
    /// `pulse-null.toml` sets `[graph] mode = "server"`: the store must be the
    /// server, never an embedded fallback.
    pub expects_server: bool,
    pub allow_model_download: bool,
}

impl GraphOptions {
    #[must_use]
    pub fn of(config: &Config) -> Self {
        Self {
            expects_server: config.graph.mode == "server",
            allow_model_download: config.graph.allow_model_download,
        }
    }
}

/// Recalls a pulse has queued or served at once at most.
pub const MAX_RECALLS_IN_FLIGHT: usize = 4;

/// One of the pulse's places for a recall in the queue, held until the
/// request leaves it: served, dropped unserved, or never queued.
struct RecallLane(Arc<AtomicUsize>);

impl RecallLane {
    /// A place, unless [`MAX_RECALLS_IN_FLIGHT`] are taken.
    fn take(in_flight: &Arc<AtomicUsize>) -> Option<Self> {
        let mut taken = in_flight.load(Ordering::SeqCst);
        while taken < MAX_RECALLS_IN_FLIGHT {
            match in_flight.compare_exchange_weak(
                taken,
                taken + 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return Some(Self(Arc::clone(in_flight))),
                Err(now) => taken = now,
            }
        }
        None
    }
}

impl Drop for RecallLane {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A pulse's way into its graph. Cheap to clone; the service thread ends
/// once every handle is gone.
#[derive(Clone)]
pub struct GraphHandle {
    requests: mpsc::Sender<Request>,
    extraction: ExtractionQueue,
    health: Arc<Health>,
    ledger: Option<Arc<IngestLedger>>,
    authors: Option<Arc<ArchiveAuthors>>,
    /// Recalls queued or served now; shared by every clone.
    recalls_in_flight: Arc<AtomicUsize>,
}

/// A handle that does not keep the service alive, for the extractor: the
/// service holds the extractor, so a strong handle there would never let
/// the thread end.
#[derive(Clone)]
pub struct WeakGraphHandle {
    requests: mpsc::WeakSender<Request>,
    health: Arc<Health>,
}

impl GraphHandle {
    /// The graph service for the pulse at `root_dir`, or `None` when
    /// `[graph] enabled` is off. Nothing is opened until the first request.
    /// With `[graph] auto_ingest` on, the service keeps the pulse's ingest
    /// ledger (see [`crate::graph_ingest`]).
    pub fn for_pulse(config: &Config, root_dir: &Path) -> Option<Self> {
        if !config.graph.enabled {
            return None;
        }
        let ledger = config
            .graph
            .auto_ingest
            .then(|| Arc::new(IngestLedger::open(root_dir)));
        let authors = Arc::new(ArchiveAuthors::open(root_dir));
        Some(Self::spawn_with_records(
            root_dir.join("memory").join("graph"),
            GraphOptions::of(config),
            ledger,
            Some(authors),
        ))
    }

    /// Start the service for the store at `graph_dir`, keeping no ingest
    /// ledger and no author record.
    #[cfg(test)]
    pub(crate) fn spawn(graph_dir: PathBuf, options: GraphOptions) -> Self {
        Self::spawn_with_records(graph_dir, options, None, None)
    }

    fn spawn_with_records(
        graph_dir: PathBuf,
        options: GraphOptions,
        ledger: Option<Arc<IngestLedger>>,
        authors: Option<Arc<ArchiveAuthors>>,
    ) -> Self {
        let cache_dir = model_cache_dir(&graph_dir);
        Self::start(
            RecallOpener {
                graph_dir: graph_dir.clone(),
                expects_server: options.expects_server,
            },
            Settings {
                guard: EmbedGuard::new(cache_dir, options.allow_model_download),
                reopen_after: REOPEN_AFTER,
                deadlines: DEADLINES,
                store_path: graph_dir,
                ledger,
                authors,
            },
        )
    }

    /// The pulse's ingest ledger, when it keeps one.
    #[must_use]
    pub fn ingest_ledger(&self) -> Option<Arc<IngestLedger>> {
        self.ledger.clone()
    }

    /// The pulse's author record, when it keeps one.
    #[must_use]
    pub fn archive_authors(&self) -> Option<Arc<ArchiveAuthors>> {
        self.authors.clone()
    }

    fn start<O: Opener + Send + 'static>(opener: O, settings: Settings) -> Self {
        let (requests, inbox) = mpsc::channel(QUEUE_CAPACITY);
        let extraction = ExtractionQueue::default();
        let health = Arc::new(Health::default());
        let ledger = settings.ledger.clone();
        let authors = settings.authors.clone();
        let service = ServiceParts {
            extraction: Arc::clone(&extraction),
            health: Arc::clone(&health),
        };
        // The thread logs wherever the code that started it logs.
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let spawned = std::thread::Builder::new()
            .name("graph".into())
            .spawn(move || {
                let _watch = DeathWatch(Arc::clone(&service.health));
                tracing::dispatcher::with_default(&dispatch, || {
                    Service::new(opener, settings, service).run(inbox);
                });
            });
        if let Err(e) = spawned {
            health.died.store(true, Ordering::SeqCst);
            tracing::warn!("graph: cannot start the graph thread ({e}); graph requests fail");
        }
        Self {
            requests,
            extraction,
            health,
            ledger,
            authors,
            recalls_in_flight: Arc::default(),
        }
    }

    #[must_use]
    pub fn downgrade(&self) -> WeakGraphHandle {
        WeakGraphHandle {
            requests: self.requests.downgrade(),
            health: Arc::clone(&self.health),
        }
    }

    /// Hand every archive ingested with [`Extraction::Now`] to `extractor`.
    pub fn attach_extractor(&self, extractor: GraphExtractor) {
        self.on_extractable(Box::new(move |log_number| extractor.enqueue(log_number)));
    }

    fn on_extractable(&self, queue: Box<dyn Fn(u32) + Send + Sync>) {
        if self.extraction.set(queue).is_err() {
            tracing::warn!("graph: an extractor is already attached; keeping the first");
        }
    }

    /// Queue `archive` for ingest and return at once: episodes always, then
    /// `extraction`. A full queue is a WARN; the archive stays on disk, not
    /// ingested.
    pub fn ingest(&self, archive: PathBuf, extraction: Extraction) -> Enqueued {
        let what = format!(
            "{} not ingested, the archive stays on disk",
            archive_name(&archive)
        );
        self.offer(
            Request::Ingest {
                archive,
                extraction,
                done: None,
            },
            &what,
        )
    }

    /// Queue `archive` for ingest, waiting for room, and return once it has
    /// been served. The service logs how it went.
    pub async fn ingest_and_wait(&self, archive: PathBuf, extraction: Extraction) {
        let what = format!("{} not ingested", archive_name(&archive));
        let (done, served) = oneshot::channel();
        let request = Request::Ingest {
            archive,
            extraction,
            done: Some(done),
        };
        if self.requests.send(request).await.is_err() || served.await.is_err() {
            self.health.stopped(&what);
        }
    }

    /// Queue utility feedback and return at once; the service records it and
    /// logs a failure. A full queue is a WARN and the feedback is dropped.
    pub fn record_feedback(&self, feedback: Feedback) -> Enqueued {
        let what = format!("feedback for {} not recorded", feedback.correlation_id);
        self.offer(Request::Feedback(feedback), &what)
    }

    /// Drop the open store on the graph thread, after everything queued
    /// before. Waits at most `budget`; says whether the store was closed.
    pub async fn close(&self, budget: Duration) -> bool {
        let (done, closed) = oneshot::channel();
        let close = async {
            self.requests.send(Request::Close { done }).await.is_ok() && closed.await.is_ok()
        };
        tokio::time::timeout(budget, close).await.unwrap_or(false)
    }

    /// The `limit` episodes closest to `query`. Never waits for room: a full
    /// queue is [`GraphServiceError::Busy`] at once, and
    /// [`MAX_RECALLS_IN_FLIGHT`] recalls already waiting is
    /// [`GraphServiceError::RecallsWaiting`].
    pub async fn recall_episodes(
        &self,
        query: String,
        limit: usize,
    ) -> Result<Vec<Recalled>, GraphServiceError> {
        let lane =
            RecallLane::take(&self.recalls_in_flight).ok_or(GraphServiceError::RecallsWaiting)?;
        ask_now(&self.requests, &self.health, |reply| Call::RecallEpisodes {
            query,
            limit,
            reply,
            lane,
        })
        .await
    }

    pub async fn stats(&self) -> Result<GraphCounts, GraphServiceError> {
        ask(&self.requests, &self.health, |reply| Call::Stats { reply }).await
    }

    pub async fn query(
        &self,
        mode: GraphQueryMode,
        query: String,
        limit: usize,
    ) -> Result<QueryAnswer, GraphServiceError> {
        ask(&self.requests, &self.health, |reply| Call::Query {
            mode,
            query,
            limit,
            reply,
        })
        .await
    }

    pub async fn sync_pipeline(
        &self,
        docs: PipelineDocuments,
    ) -> Result<PipelineSyncReport, GraphServiceError> {
        ask(&self.requests, &self.health, |reply| Call::SyncPipeline {
            docs,
            reply,
        })
        .await
    }

    pub async fn sync_vigil(
        &self,
        signals: PathBuf,
        outcomes: PathBuf,
    ) -> Result<VigilSyncReport, GraphServiceError> {
        ask(&self.requests, &self.health, |reply| Call::SyncVigil {
            signals,
            outcomes,
            reply,
        })
        .await
    }

    /// Try to queue a request that nobody waits for.
    fn offer(&self, request: Request, what: &str) -> Enqueued {
        match self.requests.try_send(request) {
            Ok(()) => Enqueued::Queued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!("graph: queue full ({QUEUE_CAPACITY}); {what}");
                Enqueued::Full
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.health.stopped(what);
                Enqueued::Stopped
            }
        }
    }
}

impl WeakGraphHandle {
    /// Log numbers the store still has awaiting extraction.
    pub async fn unextracted_logs(&self) -> Result<Vec<u32>, GraphServiceError> {
        let Some(requests) = self.requests.upgrade() else {
            self.health.stopped("pending scan not run");
            return Err(GraphServiceError::Stopped);
        };
        ask(&requests, &self.health, |reply| Call::UnextractedLogs {
            reply,
        })
        .await
    }

    /// Mark archive `log_number` as never to extract, so no pending scan
    /// lists it again.
    pub async fn never_extract(&self, log_number: u32) -> Result<(), GraphServiceError> {
        let Some(requests) = self.requests.upgrade() else {
            self.health.stopped("never-extract mark not made");
            return Err(GraphServiceError::Stopped);
        };
        ask(&requests, &self.health, |reply| Call::NeverExtract {
            log_number,
            reply,
        })
        .await
    }
}

// ── Recall for a conversation turn ───────────────────────────────────────

/// Longest a conversation turn waits for recall, queueing included.
pub const RECALL_DEADLINE: Duration = Duration::from_secs(2);

/// What a recall answers, boxed so a source can be a trait object.
pub type RecallFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<Recalled>, GraphServiceError>> + Send + 'a>>;

/// Where a conversation turn recalls episodes from: the pulse's graph.
pub trait RecallSource: Send + Sync {
    /// The `limit` episodes closest to `query`. Never waits for room in a
    /// queue.
    fn recall_episodes(&self, query: String, limit: usize) -> RecallFuture<'_>;
}

impl RecallSource for GraphHandle {
    fn recall_episodes(&self, query: String, limit: usize) -> RecallFuture<'_> {
        Box::pin(GraphHandle::recall_episodes(self, query, limit))
    }
}

/// What a conversation turn asks recall for.
#[derive(Debug, Clone)]
pub struct RecallAsk {
    pub query: String,
    /// Whose turn it is: what it may recall.
    pub audience: Audience,
    /// Episodes kept at most, best first.
    pub limit: usize,
    /// The turn just queued an archive for ingest ahead of this recall, so
    /// missing the deadline is expected: said at debug, not as an outage.
    pub behind_ingest: bool,
}

/// Candidates asked of the graph for each episode a turn keeps: the ones
/// its sender may not see are dropped after the search.
const CANDIDATES_PER_KEPT: usize = 4;

/// Recall as a conversation turn asks for it: answered within the deadline
/// or not at all, and only what the turn's sender may see. The deadline
/// covers the whole request, queueing and filtering included, so a boot
/// catch-up, queued ingests or an embedding running on the graph thread
/// cost the turn its recalled memory, never its reply.
pub struct TurnRecall {
    source: Arc<dyn RecallSource>,
    authors: Arc<ArchiveAuthors>,
    deadline: Duration,
    /// Recall missed (late, queue full, failed) and has not answered in
    /// time since. Said once per outage.
    missing: AtomicBool,
}

impl TurnRecall {
    #[must_use]
    pub fn new(source: Arc<dyn RecallSource>, authors: Arc<ArchiveAuthors>) -> Self {
        Self::with_deadline(source, authors, RECALL_DEADLINE)
    }

    #[must_use]
    pub fn with_deadline(
        source: Arc<dyn RecallSource>,
        authors: Arc<ArchiveAuthors>,
        deadline: Duration,
    ) -> Self {
        Self {
            source,
            authors,
            deadline,
            missing: AtomicBool::new(false),
        }
    }

    /// The episodes closest to the query that the audience may see, best
    /// first, at most `limit`; none when recall did not answer within the
    /// deadline, found the queue full or failed.
    pub async fn episodes(&self, ask: RecallAsk) -> Vec<Recalled> {
        let RecallAsk {
            query,
            audience,
            limit,
            behind_ingest,
        } = ask;
        let candidates = limit.saturating_mul(CANDIDATES_PER_KEPT);
        let answer =
            tokio::time::timeout(self.deadline, self.admitted(query, candidates, audience)).await;
        match answer {
            Ok(Ok(found)) => {
                if self.missing.swap(false, Ordering::SeqCst) {
                    tracing::info!("[recall] answering in time again");
                }
                crate::recall_block::best_first(found, limit)
            }
            Ok(Err(GraphServiceError::Busy)) => {
                self.missed(&GraphServiceError::Busy.to_string());
                Vec::new()
            }
            Ok(Err(e @ GraphServiceError::RecallsWaiting)) => {
                tracing::debug!("[recall] none: {e}");
                Vec::new()
            }
            Ok(Err(e)) if e.is_reported() => {
                tracing::debug!("[recall] none: {e}");
                Vec::new()
            }
            Ok(Err(e)) => {
                self.missed(&format!("recall failed: {e}"));
                Vec::new()
            }
            Err(_) if behind_ingest => {
                tracing::debug!(
                    "[recall] none: no answer within {} ms, behind the archive this turn's \
                     reset queued for ingest",
                    self.deadline.as_millis()
                );
                Vec::new()
            }
            Err(_) => {
                self.missed(&format!(
                    "the graph did not answer within {} ms",
                    self.deadline.as_millis()
                ));
                Vec::new()
            }
        }
    }

    /// The `candidates` closest episodes, less those `audience` may not
    /// see. The author record may read archive headers: off the async
    /// workers.
    async fn admitted(
        &self,
        query: String,
        candidates: usize,
        audience: Audience,
    ) -> Result<Vec<Recalled>, GraphServiceError> {
        let found = self.source.recall_episodes(query, candidates).await?;
        let authors = Arc::clone(&self.authors);
        tokio::task::spawn_blocking(move || authors.admit(found, &audience))
            .await
            .map_err(|e| {
                GraphServiceError::Failed(format!("sorting recalled episodes by author: {e}"))
            })
    }

    fn missed(&self, why: &str) {
        if self.missing.swap(true, Ordering::SeqCst) {
            tracing::debug!("[recall] none: {why}");
        } else {
            tracing::warn!(
                "[recall] {why}; turns go on without recalled memory until recall answers in \
                 time again"
            );
        }
    }
}

/// Send the call built around a fresh reply channel; wait for the answer.
/// A reply dropped while the service still runs was dropped by a panic.
async fn ask<T>(
    requests: &mpsc::Sender<Request>,
    health: &Health,
    call: impl FnOnce(Reply<T>) -> Call,
) -> Result<T, GraphServiceError> {
    let (reply, answer) = oneshot::channel();
    let call = call(reply);
    let kind = call.kind();
    if requests.send(Request::Call(call)).await.is_err() {
        health.stopped(&format!("{kind} not served"));
        return Err(GraphServiceError::Stopped);
    }
    answer_of(requests, health, kind, answer).await
}

/// [`ask`] for a caller that cannot wait for room in the queue.
async fn ask_now<T>(
    requests: &mpsc::Sender<Request>,
    health: &Health,
    call: impl FnOnce(Reply<T>) -> Call,
) -> Result<T, GraphServiceError> {
    let (reply, answer) = oneshot::channel();
    let call = call(reply);
    let kind = call.kind();
    match requests.try_send(Request::Call(call)) {
        Ok(()) => answer_of(requests, health, kind, answer).await,
        Err(mpsc::error::TrySendError::Full(_)) => Err(GraphServiceError::Busy),
        Err(mpsc::error::TrySendError::Closed(_)) => {
            health.stopped(&format!("{kind} not served"));
            Err(GraphServiceError::Stopped)
        }
    }
}

/// Wait for the answer to a queued call of `kind`.
async fn answer_of<T>(
    requests: &mpsc::Sender<Request>,
    health: &Health,
    kind: &str,
    answer: oneshot::Receiver<Result<T, GraphServiceError>>,
) -> Result<T, GraphServiceError> {
    match answer.await {
        Ok(result) => result,
        Err(_) if requests.is_closed() => {
            health.stopped(&format!("{kind} not served"));
            Err(GraphServiceError::Stopped)
        }
        Err(_) => Err(GraphServiceError::Panicked),
    }
}

/// `conversation-NNN` for an archive path.
fn archive_name(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("unknown")
        .to_string()
}

// ── Store mode ──────────────────────────────────────────────────────────

/// Which store recall-echo opens for a pulse's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreMode {
    Embedded,
    Server,
}

/// The store mode for the memory at `memory_dir`, read with recall-echo's
/// strict loader and checked against the pulse's own config: when
/// `pulse-null.toml` says `[graph] mode = "server"` (`expects_server`), a
/// `.recall-echo.toml` that is missing, unreadable or not in server mode is
/// an error naming both files, never an embedded fallback. Recall-echo opens
/// a store embedded for any mode but `server`.
pub fn store_mode(expects_server: bool, memory_dir: &Path) -> Result<StoreMode, String> {
    let recall_toml = recall_echo::config::config_path(memory_dir);
    let configured = recall_echo::config::try_load_from_dir(memory_dir)
        .map_err(|e| mode_refusal(expects_server, memory_dir, &e.to_string()))?
        .graph
        .map(|graph| graph.mode);
    if configured.as_deref() == Some("server") {
        return Ok(StoreMode::Server);
    }
    if !expects_server {
        return Ok(StoreMode::Embedded);
    }
    let problem = if recall_toml.exists() {
        format!(
            "{} does not set [graph] mode = \"server\"",
            recall_toml.display()
        )
    } else {
        format!("{} is missing", recall_toml.display())
    };
    Err(mode_refusal(true, memory_dir, &problem))
}

fn mode_refusal(expects_server: bool, memory_dir: &Path, problem: &str) -> String {
    if !expects_server {
        return problem.to_string();
    }
    let pulse_toml = memory_dir
        .parent()
        .unwrap_or(memory_dir)
        .join("pulse-null.toml");
    format!(
        "{} sets [graph] mode = \"server\", but {problem}; no embedded store is opened in its \
         place",
        pulse_toml.display()
    )
}

// ── Never-download guard ────────────────────────────────────────────────

/// The cache the embedding model for the store at `graph_dir` is read from.
pub(crate) fn model_cache_dir(graph_dir: &Path) -> PathBuf {
    cache_dir_with(graph_dir, std::env::var("HF_HOME").ok())
}

/// `HF_HOME` when set (the embedding crate reads it in place of the dir it
/// is given), else the store's models dir, which honours
/// `RECALL_ECHO_MODELS_DIR`.
fn cache_dir_with(graph_dir: &Path, hf_home: Option<String>) -> PathBuf {
    hf_home.map_or_else(
        || recall_echo::graph::embed::models_dir(graph_dir),
        PathBuf::from,
    )
}

/// Whether embedding now would download the model: downloads are off and
/// the cache at `cache_dir` lacks a file. A pure directory check.
pub(crate) fn download_refused(cache_dir: &Path, allow_download: bool) -> bool {
    !allow_download && recall_echo::graph::embed::offline_cache_missing(cache_dir, true).is_some()
}

/// Refuses requests that embed text while the model cache lacks a file and
/// downloading is not allowed. Nothing is opened or fetched to decide.
struct EmbedGuard {
    cache_dir: PathBuf,
    allow_download: bool,
    /// The cache was found complete; never checked again.
    cached: bool,
    warned: bool,
}

impl EmbedGuard {
    fn new(cache_dir: PathBuf, allow_download: bool) -> Self {
        Self {
            cache_dir,
            allow_download,
            cached: false,
            warned: false,
        }
    }

    fn check(&mut self) -> Result<(), GraphServiceError> {
        if self.cached || !download_refused(&self.cache_dir, self.allow_download) {
            self.cached = true;
            return Ok(());
        }
        if !std::mem::replace(&mut self.warned, true) {
            tracing::warn!(
                "graph: the embedding model is not fully cached in {} and [graph] \
                 allow_model_download is off; ingest, recall, the pipeline and vigil syncs and \
                 graph_query search/episodes are refused until it is, other graph requests \
                 still run",
                self.cache_dir.display()
            );
        }
        Err(GraphServiceError::ModelNotCached(self.cache_dir.clone()))
    }
}

// ── The service ─────────────────────────────────────────────────────────

/// A store that failed to open, classified.
struct OpenError {
    kind: StoreFailure,
    message: String,
}

/// Opens the store. A trait so the service can be tested without one.
trait Opener {
    type Store: Store;
    async fn open(&self) -> Result<Self::Store, OpenError>;
}

/// What the service asks of an open store.
trait Store {
    async fn write_episodes(&self, archive: ArchiveText)
        -> Result<IngestCounts, GraphServiceError>;
    /// Mark archive `log_number` as never to extract.
    async fn close_extraction(&self, log_number: u32) -> Result<(), GraphServiceError>;
    async fn episodes_like(
        &self,
        query: String,
        limit: usize,
    ) -> Result<Vec<Recalled>, GraphServiceError>;
    async fn counts(&self) -> Result<GraphCounts, GraphServiceError>;
    async fn feedback(&self, feedback: Feedback) -> Result<(), GraphServiceError>;
    async fn run_query(
        &self,
        mode: GraphQueryMode,
        query: String,
        limit: usize,
    ) -> Result<QueryAnswer, GraphServiceError>;
    async fn pipeline_sync(
        &self,
        docs: PipelineDocuments,
    ) -> Result<PipelineSyncReport, GraphServiceError>;
    async fn vigil_sync(
        &self,
        signals: PathBuf,
        outcomes: PathBuf,
    ) -> Result<VigilSyncReport, GraphServiceError>;
    async fn pending_logs(&self) -> Result<Vec<u32>, GraphServiceError>;
}

/// An archive read from disk, ready to ingest.
struct ArchiveText {
    label: ArchiveLabel,
    text: String,
}

#[derive(Debug, Clone)]
struct ArchiveLabel {
    /// `conversation-NNN`.
    name: String,
    log_number: Option<u32>,
}

impl ArchiveText {
    /// Read a regular file only: a link, a FIFO or a device is refused.
    fn read(path: &Path) -> std::io::Result<Self> {
        if !std::fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(std::io::Error::other("not a regular file"));
        }
        let text = std::fs::read_to_string(path)?;
        let name = archive_name(path);
        let log_number = name
            .strip_prefix("conversation-")
            .and_then(|n| n.parse().ok());
        Ok(Self {
            label: ArchiveLabel { name, log_number },
            text,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct IngestCounts {
    episodes: u32,
    entities: u32,
    relationships: u32,
    /// The first of the chunk errors the store reported, if any.
    first_error: Option<String>,
}

/// How long operations may run.
#[derive(Debug, Clone, Copy)]
struct Deadlines {
    quick: Duration,
    long: Duration,
}

const DEADLINES: Deadlines = Deadlines {
    quick: QUICK_DEADLINE,
    long: LONG_DEADLINE,
};

/// What the service runs with besides its opener.
struct Settings {
    guard: EmbedGuard,
    reopen_after: Duration,
    deadlines: Deadlines,
    /// The store's directory, for the log.
    store_path: PathBuf,
    /// Which session archives have been ingested; `None` when nothing is
    /// ingested automatically.
    ledger: Option<Arc<IngestLedger>>,
    /// Who wrote each ingested archive; `None` when nothing is recorded.
    authors: Option<Arc<ArchiveAuthors>>,
}

/// What the service shares with its handles.
struct ServiceParts {
    extraction: ExtractionQueue,
    health: Arc<Health>,
}

/// A boxed store operation, borrowing the store.
type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, GraphServiceError>> + 'a>>;

struct Service<O: Opener> {
    opener: O,
    store: Option<O::Store>,
    guard: EmbedGuard,
    reopen_after: Duration,
    deadlines: Deadlines,
    /// The last failed open: its kind, and when.
    failed_open: Option<(StoreFailure, Instant)>,
    /// Failure kinds already logged in this outage.
    logged: HashSet<StoreFailure>,
    store_path: PathBuf,
    ledger: Option<Arc<IngestLedger>>,
    authors: Option<Arc<ArchiveAuthors>>,
    parts: ServiceParts,
}

impl<O: Opener> Service<O> {
    fn new(opener: O, settings: Settings, parts: ServiceParts) -> Self {
        Self {
            opener,
            store: None,
            guard: settings.guard,
            reopen_after: settings.reopen_after,
            deadlines: settings.deadlines,
            failed_open: None,
            logged: HashSet::new(),
            store_path: settings.store_path,
            ledger: settings.ledger,
            authors: settings.authors,
            parts,
        }
    }

    /// Serve requests in arrival order until every handle is gone. Each
    /// request is served on its own, so a panic in one is caught, logged
    /// with its kind, and costs only the open store.
    fn run(mut self, mut inbox: mpsc::Receiver<Request>) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(e) => {
                self.parts.health.died.store(true, Ordering::SeqCst);
                tracing::warn!("graph: cannot build the graph runtime ({e}); graph requests fail");
                return;
            }
        };
        while let Some(request) = runtime.block_on(inbox.recv()) {
            let kind = request.kind();
            let served = std::panic::catch_unwind(AssertUnwindSafe(|| {
                runtime.block_on(self.serve(request))
            }));
            if served.is_err() {
                tracing::warn!(
                    "graph: a {kind} request panicked on the graph thread; the store is dropped \
                     and reopened on the next request"
                );
                runtime.block_on(async { self.store = None });
            }
        }
        runtime.block_on(async { self.store = None });
    }

    async fn serve(&mut self, request: Request) {
        match request {
            Request::Ingest {
                archive,
                extraction,
                done,
            } => {
                self.ingest(&archive, extraction).await;
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            Request::Feedback(feedback) => self.feedback(feedback).await,
            Request::Close { done } => {
                self.store = None;
                let _ = done.send(());
            }
            Request::Call(call) => self.call(call).await,
        }
    }

    async fn call(&mut self, call: Call) {
        let Deadlines { quick, long } = self.deadlines;
        match call {
            Call::RecallEpisodes {
                query,
                limit,
                reply,
                lane,
            } => {
                // Its turn went on without it: embedding the query now
                // would only delay what is queued behind.
                if reply.is_closed() {
                    tracing::debug!("graph: recall dropped, its caller stopped waiting");
                    return;
                }
                let result = self
                    .run_op(true, quick, |store| {
                        Box::pin(store.episodes_like(query, limit))
                    })
                    .await;
                // Free before answering, so the caller's next recall finds
                // the lane open.
                drop(lane);
                let _ = reply.send(result);
            }
            Call::Stats { reply } => {
                let result = self
                    .run_op(false, quick, |store| Box::pin(store.counts()))
                    .await;
                let _ = reply.send(result);
            }
            Call::Query {
                mode,
                query,
                limit,
                reply,
            } => {
                let result = self
                    .run_op(mode.embeds(), quick, |store| {
                        Box::pin(store.run_query(mode, query, limit))
                    })
                    .await;
                let _ = reply.send(result);
            }
            Call::SyncPipeline { docs, reply } => {
                let result = self
                    .run_op(true, long, |store| Box::pin(store.pipeline_sync(docs)))
                    .await;
                let _ = reply.send(result);
            }
            Call::SyncVigil {
                signals,
                outcomes,
                reply,
            } => {
                let result = self
                    .run_op(true, long, |store| {
                        Box::pin(store.vigil_sync(signals, outcomes))
                    })
                    .await;
                let _ = reply.send(result);
            }
            Call::UnextractedLogs { reply } => {
                let result = self
                    .run_op(false, quick, |store| Box::pin(store.pending_logs()))
                    .await;
                let _ = reply.send(result);
            }
            Call::NeverExtract { log_number, reply } => {
                let result = self
                    .run_op(false, long, |store| {
                        Box::pin(store.close_extraction(log_number))
                    })
                    .await;
                let _ = reply.send(result);
            }
        }
    }

    /// Run `op` on the ready store within `deadline`. A timeout or a lost
    /// connection drops the store, so the next request opens it again.
    async fn run_op<T>(
        &mut self,
        embeds: bool,
        deadline: Duration,
        op: impl FnOnce(&O::Store) -> StoreFuture<'_, T>,
    ) -> Result<T, GraphServiceError> {
        let store = self.ready(embeds).await?;
        let outcome = tokio::time::timeout(deadline, op(store))
            .await
            .unwrap_or(Err(GraphServiceError::TimedOut(deadline)));
        self.settle(&outcome);
        outcome
    }

    /// After an operation: drop a store that timed out or lost its
    /// connection, saying so once per outage.
    fn settle<T>(&mut self, outcome: &Result<T, GraphServiceError>) {
        let kind = match outcome {
            Err(GraphServiceError::TimedOut(_)) => StoreFailure::TimedOut,
            Err(GraphServiceError::Disconnected(_)) => StoreFailure::Connection,
            _ => return,
        };
        self.store = None;
        if let (true, Err(err)) = (self.logged.insert(kind), outcome) {
            tracing::warn!(
                "graph: {err}; the store is dropped and opened again on the next request"
            );
        }
    }

    /// The open store, opened now if need be; the model-cache guard first
    /// when the request embeds, so a refused request opens nothing.
    async fn ready(&mut self, embeds: bool) -> Result<&O::Store, GraphServiceError> {
        if embeds {
            self.guard.check()?;
        }
        let store = match self.store.take() {
            Some(store) => store,
            None => self.open().await?,
        };
        Ok(self.store.insert(store))
    }

    async fn open(&mut self) -> Result<O::Store, GraphServiceError> {
        let reopen_after = self.reopen_after;
        if let Some((kind, _)) = self
            .failed_open
            .filter(|(_, at)| at.elapsed() < reopen_after)
        {
            return Err(GraphServiceError::Unavailable(kind));
        }
        let deadline = self.deadlines.long;
        let opened = tokio::time::timeout(deadline, self.opener.open())
            .await
            .unwrap_or_else(|_| {
                Err(OpenError {
                    kind: StoreFailure::TimedOut,
                    message: format!("no answer within {}s", deadline.as_secs()),
                })
            });
        match opened {
            Ok(store) => {
                if self.failed_open.take().is_some() {
                    tracing::info!("graph: the store is open again");
                }
                self.logged.clear();
                Ok(store)
            }
            Err(err) => Err(self.open_failed(err)),
        }
    }

    fn open_failed(&mut self, err: OpenError) -> GraphServiceError {
        if self.logged.insert(err.kind) {
            self.warn_open_failure(&err);
        }
        self.failed_open = Some((err.kind, Instant::now()));
        GraphServiceError::Unavailable(err.kind)
    }

    fn warn_open_failure(&self, err: &OpenError) {
        let retry = self.reopen_after.as_secs();
        if err.kind == StoreFailure::Locked {
            tracing::warn!(
                "graph: the embedded graph store at {} is locked by another process, or briefly \
                 by a schema migration. The pulse holds its embedded store while it runs, so \
                 recall-echo's CLI, MCP and hooks cannot open the same store then. If they need \
                 the graph too, set [graph] mode = \"server\" in memory/.recall-echo.toml (the \
                 file that decides the store mode), matching pulse-null.toml. Graph requests \
                 fail until the store opens; next attempt in {retry}s at the earliest",
                self.store_path.join("surreal").display()
            );
        } else {
            tracing::warn!(
                "graph: cannot open the store ({}): {}; graph requests fail until it opens, \
                 next attempt in {retry}s at the earliest",
                err.kind,
                err.message,
            );
        }
    }

    /// Ingest one archive as episodes, then settle its extraction. Logs its
    /// own outcome: most callers do not wait.
    async fn ingest(&mut self, path: &Path, extraction: Extraction) {
        let archive = match ArchiveText::read(path) {
            Ok(archive) => archive,
            Err(e) => {
                tracing::warn!("graph ingest: cannot read archive {}: {e}", path.display());
                return;
            }
        };
        let label = archive.label.clone();
        self.record_author(&archive, extraction);
        let long = self.deadlines.long;
        let result = self
            .run_op(true, long, |store| Box::pin(store.write_episodes(archive)))
            .await;
        let ingested = report_ingest(&label, result);
        let mut complete = ingested == Ingested::Fully;
        // Never is settled even when the write failed or ran out of time:
        // some of the archive's episodes may be in the store already.
        if ingested != Ingested::No || extraction == Extraction::Never {
            complete &= self.settle_extraction(&label, extraction).await;
        }
        if complete {
            self.record_ingested(&label);
        }
    }

    /// Record who wrote `archive`, from its header, before any of its
    /// episodes can be recalled: as the caller sent it, never more trusted
    /// than a guest when it is never to be extracted.
    fn record_author(&self, archive: &ArchiveText, extraction: Extraction) {
        let (Some(authors), Some(log_number)) = (&self.authors, archive.label.log_number) else {
            return;
        };
        // Recall admits an episode only under the label the pulse writes for
        // its log; another name for the same number is not this archive.
        if archive.label.name != crate::graph_authors::archive_label(log_number) {
            return;
        }
        let head = crate::utils::safe_truncate(&archive.text, HEADER_BYTES as usize);
        let authorship = crate::graph_ingest::archive_authorship(head)
            .unwrap_or_else(Authorship::untrusted)
            .capped(extraction);
        authors.record(log_number, authorship);
    }

    /// Record a fully ingested (and, for `Never`, closed) archive in the
    /// ingest ledger.
    fn record_ingested(&self, label: &ArchiveLabel) {
        if let (Some(ledger), Some(log_number)) = (&self.ledger, label.log_number) {
            ledger.record(log_number);
        }
    }

    /// Hand the archive to the extractor (`Now`), leave it pending (`Later`),
    /// or close it to extraction (`Never`). False when a `Never` archive
    /// could not be closed.
    async fn settle_extraction(&mut self, label: &ArchiveLabel, extraction: Extraction) -> bool {
        let Some(log_number) = label.log_number else {
            return true;
        };
        match extraction {
            Extraction::Now => self.queue_extraction(log_number),
            Extraction::Later => {}
            Extraction::Never => return self.close_extraction(label, log_number).await,
        }
        true
    }

    fn queue_extraction(&self, log_number: u32) {
        if let Some(queue) = self.parts.extraction.get() {
            queue(log_number);
        }
    }

    /// Mark an untrusted archive's episodes done, so no catch-up or backfill
    /// ever extracts them.
    async fn close_extraction(&mut self, label: &ArchiveLabel, log_number: u32) -> bool {
        let long = self.deadlines.long;
        let marked = self
            .run_op(false, long, |store| {
                Box::pin(store.close_extraction(log_number))
            })
            .await;
        if let Err(e) = &marked {
            tracing::warn!(
                "graph: {} was not marked as never to extract ({e}); it stays pending, and the \
                 extractor refuses it by its session key",
                label.name
            );
        }
        marked.is_ok()
    }

    async fn feedback(&mut self, feedback: Feedback) {
        let id = feedback.correlation_id.clone();
        let quick = self.deadlines.quick;
        let recorded = self
            .run_op(false, quick, |store| Box::pin(store.feedback(feedback)))
            .await;
        match recorded {
            Ok(()) => {}
            Err(e) if e.is_reported() => {
                tracing::debug!("utility feedback {id}: not recorded: {e}");
            }
            Err(e) => tracing::warn!("utility feedback {id}: record failed: {e}"),
        }
    }
}

/// How much of an archive an ingest wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ingested {
    No,
    /// Some chunks failed. recall-echo writes only the missing chunks on a
    /// retry, so the archive stays pending.
    Partly,
    Fully,
}

/// Log how an ingest went. An archive that wrote no episodes because its
/// chunks failed is a failure, not an ingest of nothing.
fn report_ingest(
    label: &ArchiveLabel,
    result: Result<IngestCounts, GraphServiceError>,
) -> Ingested {
    let name = &label.name;
    match result {
        Ok(IngestCounts {
            episodes: 0,
            first_error: Some(error),
            ..
        }) => {
            tracing::warn!("graph: ingestion of {name} wrote no episodes: {error}");
            Ingested::No
        }
        Ok(IngestCounts {
            episodes,
            first_error: Some(error),
            ..
        }) => {
            tracing::warn!(
                "graph: ingested archive {name} only in part — {episodes} episodes, then: \
                 {error}; it stays pending for a retry"
            );
            Ingested::Partly
        }
        Ok(counts) => {
            tracing::info!(
                "graph: ingested archive {name} — {} episodes, {} entities, {} relationships",
                counts.episodes,
                counts.entities,
                counts.relationships,
            );
            Ingested::Fully
        }
        Err(e) if e.is_reported() => {
            tracing::debug!("graph: {name} not ingested: {e}");
            Ingested::No
        }
        Err(e) => {
            tracing::warn!("graph: ingestion failed for {name}: {e}");
            Ingested::No
        }
    }
}

// ── The real store ──────────────────────────────────────────────────────

/// The pulse's store, opened by recall-echo in the mode [`store_mode`]
/// settles. The one place in the process the pulse's code opens a store.
struct RecallOpener {
    graph_dir: PathBuf,
    expects_server: bool,
}

impl Opener for RecallOpener {
    type Store = GraphMemory;

    async fn open(&self) -> Result<GraphMemory, OpenError> {
        let memory_dir = self.graph_dir.parent().unwrap_or(&self.graph_dir);
        let mode = store_mode(self.expects_server, memory_dir).map_err(|message| OpenError {
            kind: StoreFailure::Config,
            message,
        })?;
        let opened = match mode {
            StoreMode::Server => GraphMemory::open_server(&self.graph_dir).await,
            StoreMode::Embedded => GraphMemory::open_embedded(&self.graph_dir).await,
        };
        opened.map_err(|err| OpenError {
            kind: StoreFailure::of(&err),
            message: err.to_string(),
        })
    }
}

impl Store for GraphMemory {
    async fn write_episodes(
        &self,
        archive: ArchiveText,
    ) -> Result<IngestCounts, GraphServiceError> {
        // Provenance is inferred per chunk from turn roles: the human's
        // turns count as `user` evidence, the pulse's own as `self`.
        let context = IngestContext::new(archive.label.name, archive.label.log_number);
        let report = self
            .ingest_archive(&archive.text, &context, None)
            .await
            .map_err(failed)?;
        Ok(IngestCounts {
            episodes: report.episodes_created,
            entities: report.entities_created,
            relationships: report.relationships_created,
            first_error: report.errors.into_iter().next(),
        })
    }

    async fn close_extraction(&self, log_number: u32) -> Result<(), GraphServiceError> {
        self.mark_extracted(log_number).await.map_err(failed)
    }

    async fn episodes_like(
        &self,
        query: String,
        limit: usize,
    ) -> Result<Vec<Recalled>, GraphServiceError> {
        let hits = self.search_episodes(&query, limit).await.map_err(failed)?;
        Ok(hits.into_iter().map(recalled).collect())
    }

    async fn counts(&self) -> Result<GraphCounts, GraphServiceError> {
        let stats = self.stats().await.map_err(failed)?;
        Ok(GraphCounts {
            entities: stats.entity_count,
            relationships: stats.relationship_count,
            episodes: stats.episode_count,
        })
    }

    async fn feedback(&self, feedback: Feedback) -> Result<(), GraphServiceError> {
        self.record_outcome_feedback(
            &feedback.correlation_id,
            feedback.outcome,
            &feedback.retrieved,
            Some(&feedback.used),
        )
        .await
        .map(|_| ())
        .map_err(failed)
    }

    async fn run_query(
        &self,
        mode: GraphQueryMode,
        query: String,
        limit: usize,
    ) -> Result<QueryAnswer, GraphServiceError> {
        crate::tools::graph_query::run_mode(self, mode, &query, limit)
            .await
            .map_err(GraphServiceError::Failed)
    }

    async fn pipeline_sync(
        &self,
        docs: PipelineDocuments,
    ) -> Result<PipelineSyncReport, GraphServiceError> {
        self.sync_pipeline(&docs).await.map_err(failed)
    }

    async fn vigil_sync(
        &self,
        signals: PathBuf,
        outcomes: PathBuf,
    ) -> Result<VigilSyncReport, GraphServiceError> {
        self.sync_vigil(&signals, &outcomes).await.map_err(failed)
    }

    async fn pending_logs(&self) -> Result<Vec<u32>, GraphServiceError> {
        let logs = self.unextracted_log_numbers().await.map_err(failed)?;
        Ok(logs
            .into_iter()
            .filter_map(|log| u32::try_from(log).ok())
            .collect())
    }
}

fn recalled(hit: EpisodeSearchResult) -> Recalled {
    let id = hit.episode.id_string();
    let episode = hit.episode;
    let text = [
        Some(episode.abstract_text),
        episode.overview,
        episode.content,
    ]
    .into_iter()
    .flatten()
    .find(|text| !text.trim().is_empty())
    .unwrap_or_default();
    Recalled {
        score: hit.score,
        log_number: episode.log_number,
        session_id: episode.session_id,
        id,
        text,
    }
}

// ── A fake store, for tests across the crate ────────────────────────────

#[cfg(test)]
pub(crate) mod testing {
    use std::collections::{BTreeSet, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use tokio::sync::Notify;

    use super::*;

    /// What a fake graph saw, shared with the test.
    #[derive(Default)]
    pub(crate) struct FakeGraph {
        calls: Mutex<Vec<String>>,
        extracted: Mutex<Vec<u32>>,
        /// Logs ingested and not marked never-to-extract: what a pending
        /// scan answers.
        unextracted: Mutex<BTreeSet<u32>>,
        opens: AtomicUsize,
        /// Failures the next opens answer with, in order; then opens succeed.
        open_failures: Mutex<VecDeque<StoreFailure>>,
        /// The next stats request panics.
        panic_next_stats: AtomicBool,
        /// The next ingest writes its episodes, then never finishes.
        stall_next_ingest: AtomicBool,
        /// Every chunk of the next ingest fails: no episodes, one error.
        fail_next_chunks: AtomicBool,
        /// Some chunks of the next ingest fail: one episode, one error.
        fail_some_next_chunks: AtomicBool,
        /// The next never-extract mark fails.
        fail_next_mark: AtomicBool,
        /// While set, a stats request waits for [`Self::release`].
        hold_stats: AtomicBool,
        stats_started: Notify,
        stats_released: Notify,
    }

    impl FakeGraph {
        /// Every request served so far, in order: `ingest conversation-007`,
        /// `never-extract 7`, `recall <query>`, `stats`, …
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        /// Log numbers handed to extraction.
        pub(crate) fn extracted(&self) -> Vec<u32> {
            self.extracted.lock().unwrap().clone()
        }

        pub(crate) fn opens(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }

        pub(crate) fn fail_opens(&self, kinds: impl IntoIterator<Item = StoreFailure>) {
            self.open_failures.lock().unwrap().extend(kinds);
        }

        pub(crate) fn panic_on_next_stats(&self) {
            self.panic_next_stats.store(true, Ordering::SeqCst);
        }

        pub(crate) fn stall_next_ingest(&self) {
            self.stall_next_ingest.store(true, Ordering::SeqCst);
        }

        pub(crate) fn fail_next_chunks(&self) {
            self.fail_next_chunks.store(true, Ordering::SeqCst);
        }

        pub(crate) fn fail_some_next_chunks(&self) {
            self.fail_some_next_chunks.store(true, Ordering::SeqCst);
        }

        pub(crate) fn fail_next_mark(&self) {
            self.fail_next_mark.store(true, Ordering::SeqCst);
        }

        pub(crate) fn hold_stats(&self) {
            self.hold_stats.store(true, Ordering::SeqCst);
        }

        pub(crate) async fn stats_started(&self) {
            self.stats_started.notified().await;
        }

        pub(crate) fn release(&self) {
            self.hold_stats.store(false, Ordering::SeqCst);
            self.stats_released.notify_one();
        }

        fn record(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }
    }

    struct FakeOpener(Arc<FakeGraph>);

    impl Opener for FakeOpener {
        type Store = FakeStore;

        async fn open(&self) -> Result<FakeStore, OpenError> {
            self.0.opens.fetch_add(1, Ordering::SeqCst);
            match self.0.open_failures.lock().unwrap().pop_front() {
                Some(kind) => Err(OpenError {
                    kind,
                    message: format!("fake {kind} failure"),
                }),
                None => Ok(FakeStore(Arc::clone(&self.0))),
            }
        }
    }

    struct FakeStore(Arc<FakeGraph>);

    impl Store for FakeStore {
        async fn write_episodes(
            &self,
            archive: ArchiveText,
        ) -> Result<IngestCounts, GraphServiceError> {
            self.0.record(format!("ingest {}", archive.label.name));
            if self.0.fail_next_chunks.swap(false, Ordering::SeqCst) {
                return Ok(IngestCounts {
                    first_error: Some("chunk 1: embedding failed".into()),
                    ..IngestCounts::default()
                });
            }
            if let Some(log) = archive.label.log_number {
                self.0.unextracted.lock().unwrap().insert(log);
            }
            if self.0.stall_next_ingest.swap(false, Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            if self.0.fail_some_next_chunks.swap(false, Ordering::SeqCst) {
                return Ok(IngestCounts {
                    episodes: 1,
                    first_error: Some("chunk 2: embedding failed".into()),
                    ..IngestCounts::default()
                });
            }
            Ok(IngestCounts {
                episodes: 1,
                ..IngestCounts::default()
            })
        }

        async fn close_extraction(&self, log_number: u32) -> Result<(), GraphServiceError> {
            if self.0.fail_next_mark.swap(false, Ordering::SeqCst) {
                return Err(GraphServiceError::Failed("mark refused".into()));
            }
            self.0.record(format!("never-extract {log_number}"));
            self.0.unextracted.lock().unwrap().remove(&log_number);
            Ok(())
        }

        async fn episodes_like(
            &self,
            query: String,
            _limit: usize,
        ) -> Result<Vec<Recalled>, GraphServiceError> {
            self.0.record(format!("recall {query}"));
            Ok(Vec::new())
        }

        async fn counts(&self) -> Result<GraphCounts, GraphServiceError> {
            if self.0.panic_next_stats.swap(false, Ordering::SeqCst) {
                panic!("fake stats panic");
            }
            if self.0.hold_stats.load(Ordering::SeqCst) {
                self.0.stats_started.notify_one();
                self.0.stats_released.notified().await;
            }
            self.0.record("stats");
            Ok(GraphCounts::default())
        }

        async fn feedback(&self, feedback: Feedback) -> Result<(), GraphServiceError> {
            self.0
                .record(format!("feedback {}", feedback.correlation_id));
            Ok(())
        }

        async fn run_query(
            &self,
            mode: GraphQueryMode,
            query: String,
            _limit: usize,
        ) -> Result<QueryAnswer, GraphServiceError> {
            self.0.record(format!("query {mode:?} {query}"));
            Ok((String::new(), Vec::new()))
        }

        async fn pipeline_sync(
            &self,
            _docs: PipelineDocuments,
        ) -> Result<PipelineSyncReport, GraphServiceError> {
            self.0.record("pipeline");
            Ok(PipelineSyncReport::default())
        }

        async fn vigil_sync(
            &self,
            _signals: PathBuf,
            _outcomes: PathBuf,
        ) -> Result<VigilSyncReport, GraphServiceError> {
            self.0.record("vigil");
            Ok(VigilSyncReport::default())
        }

        async fn pending_logs(&self) -> Result<Vec<u32>, GraphServiceError> {
            self.0.record("pending");
            Ok(self.0.unextracted.lock().unwrap().iter().copied().collect())
        }
    }

    /// Where a fake's store is said to live.
    pub(super) const FAKE_STORE: &str = "/srv/pulse/memory/graph";

    /// Settings for a fake: no model-cache check, the production backoff
    /// and deadlines, no ingest ledger.
    pub(super) fn settings() -> Settings {
        Settings {
            guard: EmbedGuard::new(PathBuf::new(), true),
            reopen_after: REOPEN_AFTER,
            deadlines: DEADLINES,
            store_path: PathBuf::from(FAKE_STORE),
            ledger: None,
            authors: None,
        }
    }

    /// A graph service over a fake store: no model-cache check, and every
    /// archive ingested with [`Extraction::Now`] is recorded in
    /// [`FakeGraph::extracted`].
    pub(crate) fn fake_graph() -> (GraphHandle, Arc<FakeGraph>) {
        fake_graph_with(settings())
    }

    pub(super) fn fake_graph_with(settings: Settings) -> (GraphHandle, Arc<FakeGraph>) {
        let fake = Arc::new(FakeGraph::default());
        let handle = GraphHandle::start(FakeOpener(Arc::clone(&fake)), settings);
        let seen = Arc::clone(&fake);
        handle.on_extractable(Box::new(move |log_number| {
            seen.extracted.lock().unwrap().push(log_number);
        }));
        (handle, fake)
    }

    /// A fake graph service that keeps `ledger`.
    pub(crate) fn fake_graph_with_ledger(
        ledger: Arc<IngestLedger>,
    ) -> (GraphHandle, Arc<FakeGraph>) {
        fake_graph_with(Settings {
            ledger: Some(ledger),
            ..settings()
        })
    }

    /// A recall source for turn tests: answers after a delay, and keeps the
    /// queries it was asked.
    pub(crate) struct FakeRecall {
        answer: Result<Vec<Recalled>, GraphServiceError>,
        delay: Duration,
        /// Delays for the next calls, in order; then `delay`.
        delays: Mutex<VecDeque<Duration>>,
        queries: Mutex<Vec<String>>,
        limits: Mutex<Vec<usize>>,
    }

    impl FakeRecall {
        /// Answers `items` at once.
        pub(crate) fn answering(items: Vec<Recalled>) -> Self {
            Self::slow(Duration::ZERO, items)
        }

        /// Answers `items` after `delay`.
        pub(crate) fn slow(delay: Duration, items: Vec<Recalled>) -> Self {
            Self {
                answer: Ok(items),
                delay,
                delays: Mutex::new(VecDeque::new()),
                queries: Mutex::new(Vec::new()),
                limits: Mutex::new(Vec::new()),
            }
        }

        /// Answers `items` after each of `delays` in turn, then at once.
        pub(crate) fn paced(delays: Vec<Duration>, items: Vec<Recalled>) -> Self {
            let fake = Self::answering(items);
            fake.delays.lock().unwrap().extend(delays);
            fake
        }

        /// Answers `error` at once.
        pub(crate) fn failing(error: GraphServiceError) -> Self {
            Self {
                answer: Err(error),
                ..Self::answering(Vec::new())
            }
        }

        pub(crate) fn queries(&self) -> Vec<String> {
            self.queries.lock().unwrap().clone()
        }

        /// How many episodes each call asked for.
        pub(crate) fn limits(&self) -> Vec<usize> {
            self.limits.lock().unwrap().clone()
        }
    }

    impl RecallSource for FakeRecall {
        fn recall_episodes(&self, query: String, limit: usize) -> RecallFuture<'_> {
            self.queries.lock().unwrap().push(query);
            self.limits.lock().unwrap().push(limit);
            let delay = self
                .delays
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(self.delay);
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                self.answer.clone()
            })
        }
    }

    /// A fake graph service that keeps `authors`.
    pub(crate) fn fake_graph_with_authors(
        authors: Arc<ArchiveAuthors>,
    ) -> (GraphHandle, Arc<FakeGraph>) {
        fake_graph_with(Settings {
            authors: Some(authors),
            ..settings()
        })
    }

    /// A handle whose graph thread died.
    pub(super) fn dead_graph() -> GraphHandle {
        let (requests, _inbox) = mpsc::channel(1);
        let health = Arc::new(Health::default());
        health.died.store(true, Ordering::SeqCst);
        GraphHandle {
            requests,
            extraction: ExtractionQueue::default(),
            health,
            ledger: None,
            authors: None,
            recalls_in_flight: Arc::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{dead_graph, fake_graph, fake_graph_with, settings};
    use super::*;

    /// `conversation-<log>.md` in `dir`.
    fn archive(dir: &Path, log: u32) -> PathBuf {
        let path = dir.join(format!("conversation-{log:03}.md"));
        std::fs::write(&path, "---\nlog: 1\n---\n\n### D\n\nhello\n").unwrap();
        path
    }

    /// WARN lines logged while `run` drives a fresh current-thread runtime.
    /// Handles started inside log here too, from their own thread.
    fn warnings_of(run: impl Future<Output = ()>) -> String {
        logs_of(tracing::Level::WARN, run)
    }

    struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn feedback(id: &str) -> Feedback {
        Feedback {
            correlation_id: id.into(),
            outcome: OutcomeKind::Success,
            retrieved: vec!["ent-a".into()],
            used: vec!["ent-a".into()],
        }
    }

    #[tokio::test]
    async fn ingest_is_served_before_a_later_recall() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        let queued = graph.ingest(archive(dir.path(), 7), Extraction::Later);
        assert_eq!(queued, Enqueued::Queued);
        graph.recall_episodes("hello".into(), 3).await.unwrap();

        assert_eq!(fake.calls(), ["ingest conversation-007", "recall hello"]);
        assert!(fake.extracted().is_empty(), "Later queues nothing now");
    }

    #[tokio::test]
    async fn an_archive_ingested_for_extraction_now_is_handed_to_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        graph
            .ingest_and_wait(archive(dir.path(), 12), Extraction::Now)
            .await;

        assert_eq!(fake.calls(), ["ingest conversation-012"]);
        assert_eq!(fake.extracted(), [12]);
    }

    /// An untrusted archive is marked done, so the catch-up's pending scan
    /// never offers it; one left for later still is.
    #[tokio::test]
    async fn an_archive_never_to_extract_is_not_left_for_the_catch_up() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        graph
            .ingest_and_wait(archive(dir.path(), 2), Extraction::Never)
            .await;
        graph
            .ingest_and_wait(archive(dir.path(), 3), Extraction::Later)
            .await;
        graph
            .ingest_and_wait(archive(dir.path(), 4), Extraction::Now)
            .await;

        assert_eq!(graph.downgrade().unextracted_logs().await, Ok(vec![3, 4]));
        assert_eq!(fake.extracted(), [4]);
        assert_eq!(
            fake.calls(),
            [
                "ingest conversation-002",
                "never-extract 2",
                "ingest conversation-003",
                "ingest conversation-004",
                "pending",
            ]
        );
    }

    /// An untrusted archive whose ingest ran out of time may have some of
    /// its episodes in the store: it is still closed to extraction.
    #[test]
    fn a_never_ingest_that_times_out_is_still_closed_to_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let path = archive(dir.path(), 9);
        let deadline = Duration::from_millis(100);
        let mut pending = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                deadlines: Deadlines {
                    quick: deadline,
                    long: deadline,
                },
                ..settings()
            });
            fake.stall_next_ingest();
            graph.ingest_and_wait(path, Extraction::Never).await;

            pending = Some(graph.downgrade().unextracted_logs().await);
            assert_eq!(
                fake.calls(),
                ["ingest conversation-009", "never-extract 9", "pending"]
            );
            assert_eq!(fake.opens(), 2, "the mark reopened the dropped store");
        });
        assert_eq!(pending, Some(Ok(Vec::new())));
        assert_eq!(
            warnings.matches("took longer than").count(),
            1,
            "{warnings}"
        );
        assert!(!warnings.contains("was not marked"), "{warnings}");
    }

    /// recall-echo reports chunk failures and still answers Ok: an archive
    /// that wrote no episodes is a failure, not an ingest of nothing.
    #[test]
    fn an_ingest_whose_chunks_all_failed_is_a_warning_not_an_ingest() {
        let dir = tempfile::tempdir().unwrap();
        let owner = archive(dir.path(), 4);
        let guest = archive(dir.path(), 5);
        let mut extracted = None;
        let mut calls = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph();
            fake.fail_next_chunks();
            graph.ingest_and_wait(owner, Extraction::Now).await;
            fake.fail_next_chunks();
            graph.ingest_and_wait(guest, Extraction::Never).await;
            extracted = Some(fake.extracted());
            calls = Some(fake.calls());
        });
        assert_eq!(
            extracted,
            Some(Vec::new()),
            "nothing was written to extract"
        );
        assert_eq!(
            calls.unwrap(),
            [
                "ingest conversation-004",
                "ingest conversation-005",
                "never-extract 5",
            ],
            "the untrusted archive is still closed"
        );
        assert_eq!(
            warnings.matches("wrote no episodes").count(),
            2,
            "{warnings}"
        );
        assert!(warnings.contains("chunk 1: embedding failed"), "{warnings}");
    }

    #[tokio::test]
    async fn a_weak_handle_marks_an_archive_never_to_extract() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();
        graph
            .ingest_and_wait(archive(dir.path(), 6), Extraction::Later)
            .await;
        let weak = graph.downgrade();

        assert_eq!(weak.never_extract(6).await, Ok(()));

        assert_eq!(weak.unextracted_logs().await, Ok(Vec::new()));
        assert_eq!(
            fake.calls(),
            ["ingest conversation-006", "never-extract 6", "pending"]
        );
    }

    #[test]
    fn only_the_owners_sessions_are_extracted() {
        assert_eq!(Extraction::for_session(true, true), Extraction::Now);
        assert_eq!(Extraction::for_session(true, false), Extraction::Later);
        assert_eq!(Extraction::for_session(false, true), Extraction::Never);
        assert_eq!(Extraction::for_session(false, false), Extraction::Never);
    }

    #[tokio::test]
    async fn an_unreadable_archive_is_skipped_without_opening_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        graph
            .ingest_and_wait(dir.path().join("conversation-404.md"), Extraction::Now)
            .await;

        assert!(fake.calls().is_empty());
        assert_eq!(fake.opens(), 0);
    }

    #[test]
    fn a_full_queue_refuses_an_ingest_at_once_and_warns() {
        let dir = tempfile::tempdir().unwrap();
        let path = archive(dir.path(), 1);
        let mut outcome = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph();
            fake.hold_stats();
            // Occupy the service with a stats request it holds open.
            let held = tokio::spawn({
                let graph = graph.clone();
                async move { graph.stats().await }
            });
            fake.stats_started().await;
            for _ in 0..QUEUE_CAPACITY {
                assert_eq!(
                    graph.ingest(path.clone(), Extraction::Later),
                    Enqueued::Queued
                );
            }

            let asked = Instant::now();
            outcome = Some(graph.ingest(path.clone(), Extraction::Later));
            assert!(
                asked.elapsed() < Duration::from_secs(1),
                "try_send never waits"
            );

            fake.release();
            held.await.unwrap().unwrap();
            graph.stats().await.unwrap();
            let ingested = fake
                .calls()
                .iter()
                .filter(|c| c.starts_with("ingest"))
                .count();
            assert_eq!(
                ingested, QUEUE_CAPACITY,
                "the refused archive was never queued"
            );
        });
        assert_eq!(outcome, Some(Enqueued::Full));
        assert_eq!(warnings.matches("queue full").count(), 1, "{warnings}");
        assert!(
            warnings.contains("conversation-001 not ingested"),
            "{warnings}"
        );
    }

    /// Feedback never waits for the graph: it is queued at once even while
    /// the service is busy, and a full queue drops it with a WARN.
    #[test]
    fn feedback_is_queued_without_waiting() {
        let mut refused = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph();
            fake.hold_stats();
            let held = tokio::spawn({
                let graph = graph.clone();
                async move { graph.stats().await }
            });
            fake.stats_started().await;
            for n in 0..QUEUE_CAPACITY {
                let queued = graph.record_feedback(feedback(&format!("turn-{n}")));
                assert_eq!(queued, Enqueued::Queued);
            }
            refused = Some(graph.record_feedback(feedback("turn-late")));

            fake.release();
            held.await.unwrap().unwrap();
            graph.stats().await.unwrap();
            let recorded = fake
                .calls()
                .iter()
                .filter(|c| c.starts_with("feedback"))
                .count();
            assert_eq!(recorded, QUEUE_CAPACITY);
        });
        assert_eq!(refused, Some(Enqueued::Full));
        assert!(
            warnings.contains("feedback for turn-late not recorded"),
            "{warnings}"
        );
    }

    #[test]
    fn an_unopenable_store_is_logged_once_per_kind() {
        let mut answers = Vec::new();
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                reopen_after: Duration::ZERO,
                ..settings()
            });
            fake.fail_opens([
                StoreFailure::Io,
                StoreFailure::Io,
                StoreFailure::Config,
                StoreFailure::Config,
            ]);
            for _ in 0..5 {
                answers.push(graph.stats().await);
            }
            assert_eq!(fake.opens(), 5);
        });

        assert_eq!(
            answers,
            [
                Err(GraphServiceError::Unavailable(StoreFailure::Io)),
                Err(GraphServiceError::Unavailable(StoreFailure::Io)),
                Err(GraphServiceError::Unavailable(StoreFailure::Config)),
                Err(GraphServiceError::Unavailable(StoreFailure::Config)),
                Ok(GraphCounts::default()),
            ]
        );
        assert_eq!(
            warnings.matches("cannot open the store").count(),
            2,
            "{warnings}"
        );
        assert_eq!(warnings.matches("(io)").count(), 1, "{warnings}");
        assert_eq!(warnings.matches("(bad config)").count(), 1, "{warnings}");
    }

    /// The pulse owns its embedded store: when another process holds it,
    /// one WARN names the store and says what to do, and every caller is
    /// told the same, not a bare "locked".
    #[test]
    fn a_locked_store_is_explained_once_and_to_every_caller() {
        let mut answers = Vec::new();
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                reopen_after: Duration::ZERO,
                ..settings()
            });
            fake.fail_opens([StoreFailure::Locked, StoreFailure::Locked]);
            answers.push(graph.stats().await);
            answers.push(graph.stats().await);
        });

        for answer in &answers {
            assert_eq!(
                answer,
                &Err(GraphServiceError::Unavailable(StoreFailure::Locked))
            );
            let told = answer.as_ref().unwrap_err().to_string();
            assert!(told.contains("memory/graph/surreal"), "{told}");
            assert!(told.contains("locked by another process"), "{told}");
            assert!(told.contains("schema migration"), "{told}");
            assert!(told.contains("recall-echo's CLI, MCP and hooks"), "{told}");
            assert!(told.contains("memory/.recall-echo.toml"), "{told}");
        }
        assert_eq!(
            warnings.matches("is locked by another process").count(),
            1,
            "{warnings}"
        );
        let store = format!("{}/surreal", testing::FAKE_STORE);
        assert!(warnings.contains(&store), "{warnings}");
        assert!(warnings.contains("schema migration"), "{warnings}");
        assert!(warnings.contains("memory/.recall-echo.toml"), "{warnings}");
        assert!(
            warnings.contains("recall-echo's CLI, MCP and hooks"),
            "{warnings}"
        );
    }

    /// recall-echo writes only the missing chunks on a retry, so a partial
    /// ingest stays pending; so does an untrusted archive whose never-extract
    /// mark did not land.
    #[test]
    fn a_partial_ingest_or_an_unclosed_untrusted_archive_stays_pending() {
        let root = tempfile::tempdir().unwrap();
        let archives = tempfile::tempdir().unwrap();
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let mut extracted = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                ledger: Some(Arc::clone(&ledger)),
                ..settings()
            });
            fake.fail_some_next_chunks();
            graph
                .ingest_and_wait(archive(archives.path(), 1), Extraction::Now)
                .await;
            fake.fail_next_mark();
            graph
                .ingest_and_wait(archive(archives.path(), 2), Extraction::Never)
                .await;
            graph
                .ingest_and_wait(archive(archives.path(), 3), Extraction::Never)
                .await;
            extracted = Some(fake.extracted());
        });

        assert_eq!(extracted, Some(vec![1]), "what landed is still extracted");
        let state = ledger.state();
        assert_eq!(state.watermark, 0);
        assert_eq!(state.above, std::collections::BTreeSet::from([3]));
        assert!(warnings.contains("only in part"), "{warnings}");
        assert!(warnings.contains("was not marked"), "{warnings}");
    }

    /// The ingest ledger moves only when an ingest lands: not when it is
    /// refused, its chunks all fail, it times out, or it is dropped.
    #[test]
    fn the_ingest_ledger_moves_only_on_a_landed_ingest() {
        let root = tempfile::tempdir().unwrap();
        let archives = tempfile::tempdir().unwrap();
        let path = |log| archive(archives.path(), log);
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let deadline = Duration::from_millis(100);
        warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                ledger: Some(Arc::clone(&ledger)),
                deadlines: Deadlines {
                    quick: deadline,
                    long: deadline,
                },
                ..settings()
            });
            graph.ingest_and_wait(path(1), Extraction::Later).await;
            fake.fail_next_chunks();
            graph.ingest_and_wait(path(2), Extraction::Later).await;
            fake.stall_next_ingest();
            graph.ingest_and_wait(path(3), Extraction::Later).await;
            graph.ingest_and_wait(path(4), Extraction::Later).await;

            let (refusing, _) = fake_graph_with(Settings {
                ledger: Some(Arc::clone(&ledger)),
                guard: EmbedGuard::new(archives.path().join("no-model"), false),
                ..settings()
            });
            refusing.ingest_and_wait(path(5), Extraction::Later).await;
        });

        let state = ledger.state();
        assert_eq!(state.watermark, 1, "only log 1 landed in a row");
        assert_eq!(
            state.above,
            std::collections::BTreeSet::from([4]),
            "2 failed, 3 timed out, 5 was refused"
        );
    }

    #[test]
    fn a_dropped_ingest_leaves_the_ledger_alone() {
        let root = tempfile::tempdir().unwrap();
        let archives = tempfile::tempdir().unwrap();
        let ledger = Arc::new(IngestLedger::open(root.path()));
        let dropped = archive(archives.path(), 99);
        let queued = archive(archives.path(), 1);
        warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                ledger: Some(Arc::clone(&ledger)),
                ..settings()
            });
            fake.hold_stats();
            let held = tokio::spawn({
                let graph = graph.clone();
                async move { graph.stats().await }
            });
            fake.stats_started().await;
            for _ in 0..QUEUE_CAPACITY {
                graph.ingest(queued.clone(), Extraction::Later);
            }
            assert_eq!(graph.ingest(dropped, Extraction::Later), Enqueued::Full);
            fake.release();
            held.await.unwrap().unwrap();
            graph.stats().await.unwrap();
        });
        assert_eq!(ledger.state().watermark, 1);
        assert!(
            !ledger.state().above.contains(&99),
            "the dropped archive is pending"
        );
    }

    #[tokio::test]
    async fn a_failed_open_is_not_retried_before_the_backoff() {
        let (graph, fake) = fake_graph_with(Settings {
            reopen_after: Duration::from_secs(3600),
            ..settings()
        });
        fake.fail_opens([StoreFailure::Locked]);

        for _ in 0..3 {
            assert_eq!(
                graph.stats().await,
                Err(GraphServiceError::Unavailable(StoreFailure::Locked))
            );
        }
        assert_eq!(fake.opens(), 1, "requests in the backoff fail at once");
    }

    #[test]
    fn a_stalled_request_times_out_drops_the_store_and_the_next_is_served() {
        let deadline = Duration::from_millis(100);
        let mut stalled = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                deadlines: Deadlines {
                    quick: deadline,
                    long: deadline,
                },
                ..settings()
            });
            fake.hold_stats();
            stalled = Some(graph.stats().await);
            fake.release();

            assert_eq!(graph.stats().await, Ok(GraphCounts::default()));
            assert_eq!(
                fake.opens(),
                2,
                "the stalled store was dropped and reopened"
            );
        });
        assert_eq!(stalled, Some(Err(GraphServiceError::TimedOut(deadline))));
        assert_eq!(
            warnings.matches("took longer than").count(),
            1,
            "{warnings}"
        );
    }

    #[test]
    fn a_panicking_request_is_contained_and_the_next_is_served() {
        let mut first = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph();
            fake.panic_on_next_stats();
            first = Some(graph.stats().await);

            assert_eq!(graph.stats().await, Ok(GraphCounts::default()));
            assert_eq!(fake.opens(), 2, "the store was dropped after the panic");
        });
        assert_eq!(first, Some(Err(GraphServiceError::Panicked)));
        assert!(warnings.contains("a stats request panicked"), "{warnings}");
    }

    #[test]
    fn a_dead_graph_thread_is_reported_once_at_warn() {
        let dir = tempfile::tempdir().unwrap();
        let path = archive(dir.path(), 5);
        let mut answer = None;
        let warnings = warnings_of(async {
            let graph = dead_graph();
            assert_eq!(graph.ingest(path, Extraction::Now), Enqueued::Stopped);
            answer = Some(graph.stats().await);
            assert_eq!(graph.record_feedback(feedback("t")), Enqueued::Stopped);
        });
        assert_eq!(answer, Some(Err(GraphServiceError::Stopped)));
        assert_eq!(
            warnings.matches("graph thread has died").count(),
            1,
            "{warnings}"
        );
    }

    #[tokio::test]
    async fn close_drops_the_store_and_the_next_request_reopens_it() {
        let (graph, fake) = fake_graph();
        graph.stats().await.unwrap();

        assert!(graph.close(Duration::from_secs(5)).await);
        graph.stats().await.unwrap();

        assert_eq!(fake.opens(), 2);
    }

    #[test]
    fn guard_refuses_incomplete_cache_without_network() {
        let empty = tempfile::tempdir().unwrap();
        let mut guard = EmbedGuard::new(empty.path().to_path_buf(), false);
        assert_eq!(
            guard.check(),
            Err(GraphServiceError::ModelNotCached(
                empty.path().to_path_buf()
            ))
        );
        assert!(download_refused(empty.path(), false));
        assert!(!download_refused(empty.path(), true));
        assert_eq!(
            std::fs::read_dir(empty.path()).unwrap().count(),
            0,
            "a pure directory check: nothing fetched or created"
        );

        let mut allowed = EmbedGuard::new(empty.path().to_path_buf(), true);
        assert_eq!(allowed.check(), Ok(()));
    }

    #[test]
    fn embedding_requests_are_refused_with_one_warning_and_the_rest_still_run() {
        let empty = tempfile::tempdir().unwrap();
        let cache = empty.path().to_path_buf();
        let archives = tempfile::tempdir().unwrap();
        let path = archive(archives.path(), 3);
        let mut recall = None;
        let mut query = None;
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph_with(Settings {
                guard: EmbedGuard::new(cache.clone(), false),
                ..settings()
            });
            graph.ingest_and_wait(path, Extraction::Now).await;
            recall = Some(graph.recall_episodes("q".into(), 3).await);
            query = Some(graph.query(GraphQueryMode::Search, "q".into(), 3).await);
            assert_eq!(fake.opens(), 0, "a refused request opens nothing");

            graph.stats().await.unwrap();
            graph
                .query(GraphQueryMode::Entity, "Atlas".into(), 3)
                .await
                .unwrap();
            assert_eq!(fake.calls(), ["stats", "query Entity Atlas"]);
            assert!(fake.extracted().is_empty());
        });

        let refused = GraphServiceError::ModelNotCached(cache.clone());
        assert_eq!(recall, Some(Err(refused.clone())));
        assert_eq!(query, Some(Err(refused)));
        assert_eq!(
            warnings.matches("not fully cached").count(),
            1,
            "{warnings}"
        );
        assert!(
            warnings.contains(&cache.display().to_string()),
            "{warnings}"
        );
        assert!(warnings.contains("pipeline and vigil syncs"), "{warnings}");
    }

    #[test]
    fn the_model_cache_is_hf_home_when_set_else_the_store_models_dir() {
        let graph = Path::new("/srv/pulse/memory/graph");
        assert_eq!(
            cache_dir_with(graph, Some("/var/cache/hf".into())),
            PathBuf::from("/var/cache/hf")
        );
        assert_eq!(
            cache_dir_with(graph, None),
            recall_echo::graph::embed::models_dir(graph)
        );
    }

    #[test]
    fn store_failures_are_classified_by_kind() {
        use surrealdb::types::{AuthError, ConnectionError, NotAllowedError};
        let kind = |err: GraphError| StoreFailure::of(&err);
        assert_eq!(
            kind(GraphError::Locked("held".into())),
            StoreFailure::Locked
        );
        assert_eq!(kind(GraphError::Parse("toml".into())), StoreFailure::Config);
        assert_eq!(
            kind(GraphError::Io(std::io::Error::other("password file"))),
            StoreFailure::Io
        );
        assert_eq!(
            kind(GraphError::Migration("v2".into())),
            StoreFailure::Database
        );
        assert_eq!(kind(GraphError::Embed("model".into())), StoreFailure::Other);

        let down = || {
            GraphError::Db(surrealdb::Error::connection(
                "socket closed".into(),
                Some(ConnectionError::ConnectionFailed),
            ))
        };
        let refused = || {
            GraphError::Db(surrealdb::Error::not_allowed(
                "bad password".into(),
                Some(NotAllowedError::Auth(AuthError::InvalidAuth)),
            ))
        };
        let broken = || GraphError::Db(surrealdb::Error::internal("bad query".into()));
        assert_eq!(kind(down()), StoreFailure::Connection);
        assert_eq!(kind(refused()), StoreFailure::Connection);
        assert_eq!(kind(broken()), StoreFailure::Database);
        assert!(matches!(failed(down()), GraphServiceError::Disconnected(_)));
        assert!(matches!(
            failed(refused()),
            GraphServiceError::Disconnected(_)
        ));
        assert!(matches!(failed(broken()), GraphServiceError::Failed(_)));
    }

    /// A memory dir holding `.recall-echo.toml` with `content` (`None`: no
    /// file), under a pulse root.
    fn memory_with(content: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let memory = root.path().join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        if let Some(content) = content {
            std::fs::write(memory.join(".recall-echo.toml"), content).unwrap();
        }
        root
    }

    #[test]
    fn the_store_mode_follows_recall_echo_unless_the_pulse_expects_a_server() {
        let mode = |expects_server: bool, content: Option<&str>| {
            let root = memory_with(content);
            store_mode(expects_server, &root.path().join("memory"))
        };
        let server = Some("[graph]\nmode = \"server\"\n");
        assert_eq!(mode(false, None), Ok(StoreMode::Embedded));
        assert_eq!(mode(false, Some("")), Ok(StoreMode::Embedded));
        assert_eq!(mode(false, server), Ok(StoreMode::Server));
        assert_eq!(mode(true, server), Ok(StoreMode::Server));

        let missing = mode(true, None).unwrap_err();
        assert!(missing.contains("pulse-null.toml"), "{missing}");
        assert!(
            missing.contains(".recall-echo.toml is missing"),
            "{missing}"
        );
        let unset = mode(true, Some("[graph]\nmode = \"embedded\"\n")).unwrap_err();
        assert!(unset.contains("does not set [graph] mode"), "{unset}");

        for expects_server in [false, true] {
            let broken = mode(expects_server, Some("[graph\nmode =")).unwrap_err();
            assert!(broken.contains(".recall-echo.toml"), "{broken}");
            assert!(!broken.contains("store is embedded"), "{broken}");
        }
    }

    /// A pulse whose `pulse-null.toml` says server never gets an embedded
    /// store: the open is refused before any store is touched.
    #[test]
    fn a_server_pulse_never_opens_an_embedded_store() {
        for content in [None, Some("[llm]\nprovider = \"anthropic\"\n")] {
            let root = memory_with(content);
            let graph_dir = root.path().join("memory").join("graph");
            let mut answer = None;
            let warnings = warnings_of(async {
                let options = GraphOptions {
                    expects_server: true,
                    allow_model_download: false,
                };
                let graph = GraphHandle::spawn(graph_dir.clone(), options);
                answer = Some(graph.stats().await);
            });
            assert_eq!(
                answer,
                Some(Err(GraphServiceError::Unavailable(StoreFailure::Config)))
            );
            assert!(!graph_dir.exists(), "no store dir is created");
            assert_eq!(
                warnings.matches("cannot open the store").count(),
                1,
                "{warnings}"
            );
            assert!(warnings.contains("pulse-null.toml"), "{warnings}");
            assert!(warnings.contains(".recall-echo.toml"), "{warnings}");
        }
    }

    #[tokio::test]
    async fn a_weak_handle_does_not_keep_the_service_alive() {
        let (graph, fake) = fake_graph();
        let weak = graph.downgrade();
        assert_eq!(weak.unextracted_logs().await, Ok(Vec::new()));
        drop(graph);
        assert_eq!(
            weak.unextracted_logs().await,
            Err(GraphServiceError::Stopped)
        );
        assert_eq!(fake.calls(), ["pending"]);
    }

    /// No other code in the process opens a graph store: every in-process
    /// user goes through this service.
    #[test]
    fn only_the_graph_service_opens_a_graph_store() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let constructors = ["GraphMemory::open", "GraphMemory::connect"];
        let mut openers = Vec::new();
        for file in rust_files(&src) {
            let text = std::fs::read_to_string(&file).unwrap();
            let opens = text.lines().any(|line| {
                let code = line.trim_start();
                !code.starts_with("//") && constructors.iter().any(|c| code.contains(c))
            });
            if opens {
                openers.push(file.strip_prefix(&src).unwrap().display().to_string());
            }
        }
        assert_eq!(openers, ["graph_service.rs"]);
    }

    fn rust_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(rust_files(&path));
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
        files.sort();
        files
    }

    fn hit(
        abstract_text: &str,
        overview: Option<&str>,
        content: Option<&str>,
    ) -> EpisodeSearchResult {
        let episode = serde_json::from_value(serde_json::json!({
            "id": "episode:abc",
            "session_id": "conversation-012",
            "timestamp": "2026-12-01T00:00:00Z",
            "abstract": abstract_text,
            "overview": overview,
            "content": content,
            "log_number": 12,
        }))
        .unwrap();
        EpisodeSearchResult {
            episode,
            score: 0.8,
            distance: 0.2,
        }
    }

    #[test]
    fn a_recalled_episode_reads_its_abstract_then_overview_then_content() {
        let text = |a: &str, o: Option<&str>, c: Option<&str>| recalled(hit(a, o, c)).text;
        assert_eq!(text("the gist", Some("more"), Some("all")), "the gist");
        assert_eq!(text(" ", Some("more"), Some("all")), "more");
        assert_eq!(text("", None, Some("all")), "all");
        assert_eq!(text("", Some("\n"), None), "");
        let one = recalled(hit("gist", None, None));
        assert_eq!(
            (
                one.score,
                one.log_number,
                one.session_id.as_str(),
                one.id.as_str()
            ),
            (0.8, Some(12), "conversation-012", "episode:abc")
        );
    }

    /// Recall never waits for room in the queue.
    #[tokio::test]
    async fn a_recall_that_finds_the_queue_full_is_busy_at_once() {
        let (graph, fake) = fake_graph();
        fake.hold_stats();
        let held = tokio::spawn({
            let graph = graph.clone();
            async move { graph.stats().await }
        });
        fake.stats_started().await;
        for n in 0..QUEUE_CAPACITY {
            let queued = graph.record_feedback(feedback(&format!("turn-{n}")));
            assert_eq!(queued, Enqueued::Queued);
        }

        let asked = Instant::now();
        let answer = graph.recall_episodes("hello".into(), 8).await;
        assert!(
            asked.elapsed() < Duration::from_secs(1),
            "try_send never waits"
        );
        assert_eq!(answer, Err(GraphServiceError::Busy));

        fake.release();
        held.await.unwrap().unwrap();
        graph.stats().await.unwrap();
        assert!(!fake.calls().iter().any(|c| c.starts_with("recall")));
    }

    /// A recall given up on keeps its place until the graph thread reaches
    /// it. Up to four overlap; a fifth is refused at once, so turns that give
    /// up cannot fill the queue. A place opens again once its recall is
    /// passed.
    #[tokio::test]
    async fn a_pulse_has_four_recalls_in_the_queue_at_most() {
        let (graph, fake) = fake_graph();
        fake.hold_stats();
        let held = tokio::spawn({
            let graph = graph.clone();
            async move { graph.stats().await }
        });
        fake.stats_started().await;

        for n in 0..MAX_RECALLS_IN_FLIGHT {
            let given_up = tokio::time::timeout(
                Duration::from_millis(20),
                graph.recall_episodes(format!("given up {n}"), 8),
            )
            .await;
            assert!(given_up.is_err(), "the held graph cannot answer");
        }
        for _ in 0..3 {
            let asked = Instant::now();
            let another = graph.recall_episodes("meanwhile".into(), 8).await;
            assert_eq!(another, Err(GraphServiceError::RecallsWaiting));
            assert!(asked.elapsed() < Duration::from_secs(1));
        }

        fake.release();
        held.await.unwrap().unwrap();
        graph.stats().await.unwrap();
        assert_eq!(
            graph.recall_episodes("after".into(), 8).await,
            Ok(Vec::new())
        );
        assert_eq!(
            fake.calls(),
            ["stats", "stats", "recall after"],
            "the recalls given up on were passed over unserved"
        );
    }

    #[test]
    fn busy_is_not_an_error_the_service_logged() {
        assert!(!GraphServiceError::Busy.is_reported());
        assert!(!GraphServiceError::RecallsWaiting.is_reported());
        assert!(!GraphServiceError::Failed("x".into()).is_reported());
        assert!(GraphServiceError::Stopped.is_reported());
    }

    /// Answers each recall with the next of its answers.
    struct Answers(
        std::sync::Mutex<std::collections::VecDeque<Result<Vec<Recalled>, GraphServiceError>>>,
    );

    impl RecallSource for Answers {
        fn recall_episodes(&self, _query: String, _limit: usize) -> RecallFuture<'_> {
            let answer = self.0.lock().unwrap().pop_front().unwrap_or(Ok(Vec::new()));
            Box::pin(async move { answer })
        }
    }

    /// Overlapping turns are ordinary: recalls already waiting are said at
    /// debug and leave the outage state alone, so a real miss after them
    /// still warns.
    #[test]
    fn recalls_already_waiting_are_not_an_outage() {
        let logs = logs_of(tracing::Level::DEBUG, async {
            let answers = [
                Err(GraphServiceError::RecallsWaiting),
                Err(GraphServiceError::RecallsWaiting),
                Err(GraphServiceError::Busy),
            ];
            let source = Answers(std::sync::Mutex::new(answers.into_iter().collect()));
            let recall = TurnRecall::new(Arc::new(source), no_authors());
            for _ in 0..3 {
                assert!(recall.episodes(ask("q")).await.is_empty());
            }
        });
        let warnings: Vec<&str> = logs.lines().filter(|line| line.contains("WARN")).collect();
        assert_eq!(warnings.len(), 1, "{logs}");
        assert!(warnings[0].contains("queue is full"), "{logs}");
        assert_eq!(
            logs.matches("recalls are already waiting on the graph")
                .count(),
            2,
            "{logs}"
        );
    }

    /// The deadline holds while the graph thread is busy with another
    /// request; the recalls given up on are never served, and the outage is
    /// one WARN.
    #[test]
    fn a_turn_recall_gives_up_at_its_deadline_while_the_graph_is_busy() {
        let mut answers = Vec::new();
        let mut calls = Vec::new();
        let warnings = warnings_of(async {
            let (graph, fake) = fake_graph();
            let recall = TurnRecall::with_deadline(
                Arc::new(graph.clone()),
                no_authors(),
                Duration::from_millis(100),
            );
            fake.hold_stats();
            let held = tokio::spawn({
                let graph = graph.clone();
                async move { graph.stats().await }
            });
            fake.stats_started().await;
            for _ in 0..2 {
                let asked = Instant::now();
                answers.push(recall.episodes(ask("while busy")).await);
                assert!(
                    asked.elapsed() < Duration::from_secs(1),
                    "{:?}",
                    asked.elapsed()
                );
            }

            fake.release();
            held.await.unwrap().unwrap();
            graph.stats().await.unwrap();
            answers.push(recall.episodes(ask("in time")).await);
            calls = fake.calls();
        });
        assert!(answers.iter().all(Vec::is_empty), "{answers:?}");
        assert_eq!(answers.len(), 3);
        assert_eq!(calls, ["stats", "stats", "recall in time"]);
        assert_eq!(
            warnings.matches("did not answer within 100 ms").count(),
            1,
            "{warnings}"
        );
    }

    #[test]
    fn a_full_queue_is_a_miss_said_once_and_an_error_the_service_logged_is_quiet() {
        use super::testing::FakeRecall;
        let warnings = warnings_of(async {
            let busy = TurnRecall::new(
                Arc::new(FakeRecall::failing(GraphServiceError::Busy)),
                no_authors(),
            );
            assert!(busy.episodes(ask("q")).await.is_empty());
            assert!(busy.episodes(ask("q")).await.is_empty());
            let uncached = TurnRecall::new(
                Arc::new(FakeRecall::failing(GraphServiceError::ModelNotCached(
                    PathBuf::from("/models"),
                ))),
                no_authors(),
            );
            assert!(uncached.episodes(ask("q")).await.is_empty());
            let failing = TurnRecall::new(
                Arc::new(FakeRecall::failing(GraphServiceError::Failed(
                    "bad query".into(),
                ))),
                no_authors(),
            );
            assert!(failing.episodes(ask("q")).await.is_empty());
        });
        assert_eq!(warnings.matches("queue is full").count(), 1, "{warnings}");
        assert!(!warnings.contains("not cached"), "{warnings}");
        assert_eq!(
            warnings.matches("recall failed: bad query").count(),
            1,
            "{warnings}"
        );
    }

    /// An author record that knows no archive, over a pulse with none.
    fn no_authors() -> Arc<ArchiveAuthors> {
        let root = tempfile::tempdir().unwrap();
        Arc::new(ArchiveAuthors::open(root.path()))
    }

    /// An owner's ask for `query`, eight episodes, no reset ahead of it.
    fn ask(query: &str) -> RecallAsk {
        RecallAsk {
            query: query.to_string(),
            audience: Audience::Owner,
            limit: 8,
            behind_ingest: false,
        }
    }

    /// Log lines at `level` and above while `run` drives a fresh
    /// current-thread runtime.
    fn logs_of(level: tracing::Level, run: impl Future<Output = ()>) -> String {
        let buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&buf);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(move || LogSink(Arc::clone(&sink)))
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(run);
        });
        let text = buf.lock().unwrap().clone();
        String::from_utf8(text).unwrap()
    }

    fn recalled_episode(score: f64, log: i64) -> Recalled {
        Recalled {
            score,
            log_number: Some(log),
            session_id: crate::graph_authors::archive_label(u32::try_from(log).unwrap()),
            id: format!("episode:{log}"),
            text: format!("episode {log}"),
        }
    }

    /// The graph is asked for four candidates per episode kept; those the
    /// sender may not see are dropped, and the best eight of the rest are
    /// kept in the block's order.
    #[tokio::test]
    async fn a_turn_recall_keeps_the_best_eight_its_sender_may_see() {
        let root = tempfile::tempdir().unwrap();
        let authors = Arc::new(ArchiveAuthors::open(root.path()));
        for log in 1..=30 {
            let authorship = if log % 3 == 0 {
                crate::graph_authors::Authorship::of(
                    crate::graph_authors::AuthorClass::Guest,
                    Some("guest:dee"),
                )
            } else {
                crate::graph_authors::Authorship::of(
                    crate::graph_authors::AuthorClass::Owner,
                    Some("owner"),
                )
            };
            authors.record(log, authorship);
        }
        let found: Vec<Recalled> = (1..=30)
            .map(|log| recalled_episode(log as f64 / 100.0, log))
            .collect();
        let source = Arc::new(super::testing::FakeRecall::answering(found));
        let recall = TurnRecall::new(source.clone(), Arc::clone(&authors));

        let owner = recall.episodes(ask("q")).await;
        let logs: Vec<i64> = owner.iter().filter_map(|r| r.log_number).collect();
        assert_eq!(logs, [29, 28, 26, 25, 23, 22, 20, 19]);
        assert_eq!(source.limits(), [32]);

        let dee = recall
            .episodes(RecallAsk {
                audience: Audience::Own("guest:dee".into()),
                ..ask("q")
            })
            .await;
        let logs: Vec<i64> = dee.iter().filter_map(|r| r.log_number).collect();
        assert_eq!(logs, [30, 27, 24, 21, 18, 15, 12, 9]);
    }

    /// Q3: a reset's ingest is queued ahead of the turn's recall, so a miss
    /// then is expected: debug, not the outage WARN, and the outage state
    /// is left alone.
    #[test]
    fn a_deadline_missed_behind_a_reset_ingest_is_not_a_warning() {
        let logs = logs_of(tracing::Level::DEBUG, async {
            let source = Arc::new(super::testing::FakeRecall::slow(
                Duration::from_secs(30),
                Vec::new(),
            ));
            let recall = TurnRecall::with_deadline(source, no_authors(), Duration::from_millis(50));
            let behind = RecallAsk {
                behind_ingest: true,
                ..ask("q")
            };
            assert!(recall.episodes(behind.clone()).await.is_empty());
            assert!(recall.episodes(behind).await.is_empty());
            assert!(recall.episodes(ask("q")).await.is_empty());
        });
        let warnings: Vec<&str> = logs.lines().filter(|line| line.contains("WARN")).collect();
        assert_eq!(warnings.len(), 1, "only the plain miss warns: {logs}");
        assert!(
            warnings[0].contains("did not answer within 50 ms"),
            "{logs}"
        );
        assert_eq!(
            logs.matches("behind the archive this turn's reset queued")
                .count(),
            2,
            "{logs}"
        );
    }

    fn headed_archive(dir: &Path, log: u32, trigger: &str, key: &str) -> PathBuf {
        let path = dir.join(format!("conversation-{log:03}.md"));
        std::fs::write(
            &path,
            format!(
                "---\nlog: {log}\ntrigger: {trigger}\nchannel: chat\npulse: \"Echo\"\n\
                 session_key: \"{key}\"\nmessage_count: 2\n---\n\n### D\n\nhello\n"
            ),
        )
        .unwrap();
        path
    }

    /// Q1: every ingest records the archive's author from its header, never
    /// above a guest's class when the caller sent it never to be extracted.
    #[tokio::test]
    async fn an_ingest_records_the_archives_author_from_its_header() {
        use crate::graph_authors::{AuthorClass, Authorship};
        let dir = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let authors = Arc::new(ArchiveAuthors::open(root.path()));
        let (graph, _fake) = super::testing::fake_graph_with_authors(Arc::clone(&authors));

        let owner = headed_archive(dir.path(), 1, "session-reset", "owner");
        graph.ingest_and_wait(owner, Extraction::Now).await;
        let guest = headed_archive(dir.path(), 2, "session-expired", "guest:dee");
        graph.ingest_and_wait(guest, Extraction::Now).await;
        let owner_sent_never = headed_archive(dir.path(), 3, "session-reset", "owner");
        graph
            .ingest_and_wait(owner_sent_never, Extraction::Never)
            .await;
        let task = headed_archive(dir.path(), 4, "task-end-digest", "owner");
        graph.ingest_and_wait(task, Extraction::Later).await;
        graph
            .ingest_and_wait(archive(dir.path(), 5), Extraction::Now)
            .await;

        assert_eq!(
            authors.recorded(1),
            Some(Authorship::of(AuthorClass::Owner, Some("owner")))
        );
        assert_eq!(
            authors.recorded(2),
            Some(Authorship::of(AuthorClass::Guest, Some("guest:dee"))),
            "the header, not the caller's flag"
        );
        assert_eq!(authors.recorded(3), Some(Authorship::untrusted()));
        assert_eq!(
            authors.recorded(4),
            Some(Authorship::of(AuthorClass::Task, None))
        );
        assert_eq!(
            authors.recorded(5),
            Some(Authorship::untrusted()),
            "no trigger: not one a live path ingests"
        );
        let again = ArchiveAuthors::open(root.path());
        assert_eq!(
            again.recorded(1),
            Some(Authorship::of(AuthorClass::Owner, Some("owner")))
        );
    }

    /// The real store end to end. Opens an embedded store in a temp dir and
    /// embeds text, so it needs the model cached at `RECALL_ECHO_MODELS_DIR`.
    #[tokio::test]
    #[ignore = "opens a real store and embeds: set RECALL_ECHO_MODELS_DIR to a seeded models dir"]
    async fn a_real_store_ingests_an_archive_and_recalls_it() {
        let dir = tempfile::tempdir().unwrap();
        let options = GraphOptions {
            expects_server: false,
            allow_model_download: false,
        };
        let graph = GraphHandle::spawn(dir.path().join("memory").join("graph"), options);
        let conversations = dir.path().join("conversations");
        std::fs::create_dir_all(&conversations).unwrap();
        graph
            .ingest_and_wait(archive(&conversations, 1), Extraction::Later)
            .await;
        assert_eq!(graph.stats().await.unwrap().episodes, 1);
        let recalled = graph.recall_episodes("hello".into(), 3).await.unwrap();
        assert_eq!(recalled.first().and_then(|r| r.log_number), Some(1));
    }
}
