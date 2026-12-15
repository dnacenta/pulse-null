//! The pulse's knowledge graph, opened once and served by one thread.
//!
//! Every in-process user of the graph sends a request here instead of
//! opening a store of its own: archive ingest, the `graph_query` tool,
//! utility feedback, the pipeline and vigil syncs, the boot stats cache and
//! the extractor's pending scan. An embedded store admits one opener at a
//! time and every open re-runs the schema check, so a store per call was a
//! lock fight between the pulse's own callers and a cost paid each time.
//!
//! ```text
//! reset · TTL cleanup · scheduler · comms ──┐
//! graph_query · feedback · stats · syncs ───┼──▶ queue (64, FIFO) ──▶ graph thread
//! extractor pending scan ───────────────────┘    oneshot replies      │
//!                                         embeds text? ─▶ model-cache guard
//!                                         first request ─▶ open, keep open
//! ```
//!
//! - **In order.** One request at a time, as they arrived: an archive queued
//!   for ingest is in the store before any later request runs.
//! - **A turn never waits.** [`GraphHandle::ingest`] only tries to queue; a
//!   full queue is a WARN and the archive stays on disk, not ingested.
//! - **Quiet when broken.** A store that will not open is logged once per
//!   kind of failure and tried again at most once a minute; in between,
//!   requests fail at once.
//! - **No download unasked.** Before a request that embeds text, the model
//!   cache is checked. With `[graph] allow_model_download` off and a file
//!   missing, those requests fail with one WARN naming the cache, and the
//!   rest still run.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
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
use crate::graph_extract::GraphExtractor;
use crate::tools::graph_query::GraphQueryMode;

/// Requests waiting beyond the one being served.
const QUEUE_CAPACITY: usize = 64;
/// How long a store that failed to open is left before the next attempt.
const REOPEN_AFTER: Duration = Duration::from_secs(60);

// ── Errors ───────────────────────────────────────────────────────────────

/// Why the store did not open. Each kind is logged once per outage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenFailure {
    /// Another process holds the embedded store.
    Locked,
    /// `memory/.recall-echo.toml` could not be read.
    Config,
    /// A file the store needs could not be read or created.
    Io,
    /// The database refused: engine, connection, credentials or schema.
    Database,
    Other,
}

impl OpenFailure {
    fn of(err: &GraphError) -> Self {
        match err {
            GraphError::Locked(_) => Self::Locked,
            GraphError::Parse(_) => Self::Config,
            GraphError::Io(_) => Self::Io,
            GraphError::Db(_) | GraphError::Migration(_) => Self::Database,
            _ => Self::Other,
        }
    }
}

impl fmt::Display for OpenFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Locked => "locked",
            Self::Config => "bad config",
            Self::Io => "io",
            Self::Database => "database",
            Self::Other => "other",
        })
    }
}

/// Why a graph request was not served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GraphServiceError {
    /// The store did not open. The service logs it, once per kind.
    #[error("the graph store is unavailable ({0})")]
    Unavailable(OpenFailure),
    /// The request embeds text and the model is not cached. The service
    /// logs it, once.
    #[error("the embedding model is not cached in {}", .0.display())]
    ModelNotCached(PathBuf),
    /// The request ran and failed.
    #[error("{0}")]
    Failed(String),
    /// The service is gone: the pulse is shutting down.
    #[error("the graph service has stopped")]
    Stopped,
}

impl GraphServiceError {
    /// Already logged by the service, or expected at shutdown: a caller logs
    /// it at debug, so an outage is not a WARN per request.
    #[must_use]
    pub fn is_reported(&self) -> bool {
        !matches!(self, Self::Failed(_))
    }
}

fn failed(err: GraphError) -> GraphServiceError {
    GraphServiceError::Failed(err.to_string())
}

// ── What requests carry and answer ──────────────────────────────────────

/// Entity, relationship and episode counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphCounts {
    pub entities: u64,
    pub relationships: u64,
    pub episodes: u64,
}

/// One episode a recall query returned.
#[allow(dead_code)] // first reader: the /chat recall block, next increment
#[derive(Debug, Clone, PartialEq)]
pub struct Recalled {
    pub score: f64,
    pub log_number: Option<i64>,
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

/// What [`GraphHandle::ingest`] did with an archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    Queued,
    /// The queue was full; the archive was not queued.
    Full,
    /// The service has stopped.
    Stopped,
}

type Reply<T> = oneshot::Sender<Result<T, GraphServiceError>>;

enum Request {
    Ingest {
        archive: PathBuf,
        extract: bool,
        done: Option<oneshot::Sender<()>>,
    },
    RecallEpisodes {
        query: String,
        limit: usize,
        reply: Reply<Vec<Recalled>>,
    },
    Stats {
        reply: Reply<GraphCounts>,
    },
    Feedback {
        feedback: Feedback,
        reply: Reply<()>,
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
}

// ── Handles ─────────────────────────────────────────────────────────────

/// Queues extraction for an archive just ingested, by log number.
type ExtractionQueue = Arc<OnceLock<Box<dyn Fn(u32) + Send + Sync>>>;

/// A pulse's way into its graph. Cheap to clone; the service thread ends
/// once every handle is gone.
#[derive(Clone)]
pub struct GraphHandle {
    requests: mpsc::Sender<Request>,
    extraction: ExtractionQueue,
}

/// A handle that does not keep the service alive, for the extractor: the
/// service holds the extractor, so a strong handle there would never let
/// the thread end.
#[derive(Clone)]
pub struct WeakGraphHandle {
    requests: mpsc::WeakSender<Request>,
}

impl GraphHandle {
    /// The graph service for the pulse at `root_dir`, or `None` when
    /// `[graph] enabled` is off. Nothing is opened until the first request.
    pub fn for_pulse(config: &Config, root_dir: &Path) -> Option<Self> {
        config.graph.enabled.then(|| {
            Self::spawn(
                root_dir.join("memory").join("graph"),
                config.graph.allow_model_download,
            )
        })
    }

    /// Start the service for the store at `graph_dir`.
    pub fn spawn(graph_dir: PathBuf, allow_download: bool) -> Self {
        let cache_dir = model_cache_dir(&graph_dir, std::env::var("HF_HOME").ok());
        Self::start(
            RecallOpener { graph_dir },
            Settings {
                guard: EmbedGuard::new(cache_dir, allow_download),
                reopen_after: REOPEN_AFTER,
            },
        )
    }

    fn start<O: Opener + Send + 'static>(opener: O, settings: Settings) -> Self {
        let (requests, inbox) = mpsc::channel(QUEUE_CAPACITY);
        let extraction = ExtractionQueue::default();
        let queue = Arc::clone(&extraction);
        // The thread logs wherever the code that started it logs.
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let spawned = std::thread::Builder::new()
            .name("graph".into())
            .spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    Service::new(opener, settings, queue).run(inbox);
                });
            });
        if let Err(e) = spawned {
            tracing::warn!("graph: cannot start the graph thread ({e}); graph requests fail");
        }
        Self {
            requests,
            extraction,
        }
    }

    #[must_use]
    pub fn downgrade(&self) -> WeakGraphHandle {
        WeakGraphHandle {
            requests: self.requests.downgrade(),
        }
    }

    /// Hand every archive ingested with extraction on to `extractor`.
    pub fn attach_extractor(&self, extractor: GraphExtractor) {
        self.on_extractable(Box::new(move |log_number| extractor.enqueue(log_number)));
    }

    fn on_extractable(&self, queue: Box<dyn Fn(u32) + Send + Sync>) {
        if self.extraction.set(queue).is_err() {
            tracing::warn!("graph: an extractor is already attached; keeping the first");
        }
    }

    /// Queue `archive` for ingest and return at once: episodes always, then
    /// extraction when `extract` is on and the pulse extracts. A full queue
    /// is a WARN; the archive stays on disk, not ingested.
    pub fn ingest(&self, archive: PathBuf, extract: bool) -> Enqueued {
        let name = archive_name(&archive);
        let request = Request::Ingest {
            archive,
            extract,
            done: None,
        };
        match self.requests.try_send(request) {
            Ok(()) => Enqueued::Queued,
            Err(mpsc::error::TrySendError::Full(_)) => {
                tracing::warn!(
                    "graph: ingest queue full ({QUEUE_CAPACITY}); {name} not ingested, the \
                     archive stays on disk"
                );
                Enqueued::Full
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("graph: service stopped; {name} not ingested");
                Enqueued::Stopped
            }
        }
    }

    /// Queue `archive` for ingest, waiting for room, and return once it has
    /// been served. The service logs how it went.
    pub async fn ingest_and_wait(&self, archive: PathBuf, extract: bool) {
        let (done, served) = oneshot::channel();
        let request = Request::Ingest {
            archive,
            extract,
            done: Some(done),
        };
        if self.requests.send(request).await.is_ok() {
            let _ = served.await;
        }
    }

    /// The `limit` episodes closest to `query`.
    #[allow(dead_code)] // first caller: the /chat recall block, next increment
    pub async fn recall_episodes(
        &self,
        query: String,
        limit: usize,
    ) -> Result<Vec<Recalled>, GraphServiceError> {
        ask(&self.requests, |reply| Request::RecallEpisodes {
            query,
            limit,
            reply,
        })
        .await
    }

    pub async fn stats(&self) -> Result<GraphCounts, GraphServiceError> {
        ask(&self.requests, |reply| Request::Stats { reply }).await
    }

    pub async fn record_feedback(&self, feedback: Feedback) -> Result<(), GraphServiceError> {
        ask(&self.requests, |reply| Request::Feedback {
            feedback,
            reply,
        })
        .await
    }

    pub async fn query(
        &self,
        mode: GraphQueryMode,
        query: String,
        limit: usize,
    ) -> Result<QueryAnswer, GraphServiceError> {
        ask(&self.requests, |reply| Request::Query {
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
        ask(&self.requests, |reply| Request::SyncPipeline {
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
        ask(&self.requests, |reply| Request::SyncVigil {
            signals,
            outcomes,
            reply,
        })
        .await
    }
}

impl WeakGraphHandle {
    /// Log numbers the store still has awaiting extraction.
    pub async fn unextracted_logs(&self) -> Result<Vec<u32>, GraphServiceError> {
        let requests = self.requests.upgrade().ok_or(GraphServiceError::Stopped)?;
        ask(&requests, |reply| Request::UnextractedLogs { reply }).await
    }
}

/// Send the request built around a fresh reply channel; wait for the answer.
async fn ask<T>(
    requests: &mpsc::Sender<Request>,
    request: impl FnOnce(Reply<T>) -> Request,
) -> Result<T, GraphServiceError> {
    let (reply, answer) = oneshot::channel();
    requests
        .send(request(reply))
        .await
        .map_err(|_| GraphServiceError::Stopped)?;
    answer.await.unwrap_or(Err(GraphServiceError::Stopped))
}

/// `conversation-NNN` for an archive path.
fn archive_name(path: &Path) -> String {
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("unknown")
        .to_string()
}

// ── Never-download guard ────────────────────────────────────────────────

/// The cache the embedding model is read from: `HF_HOME` when set (the
/// embedding crate reads it in place of the dir it is given), else the
/// store's models dir, which honours `RECALL_ECHO_MODELS_DIR`.
fn model_cache_dir(graph_dir: &Path, hf_home: Option<String>) -> PathBuf {
    hf_home.map_or_else(
        || recall_echo::graph::embed::models_dir(graph_dir),
        PathBuf::from,
    )
}

/// Refuses requests that embed text while the model cache lacks a file and
/// downloading is not allowed. A pure directory check: nothing is opened or
/// fetched to answer it.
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
        if self.cached || self.allow_download {
            return Ok(());
        }
        if recall_echo::graph::embed::offline_cache_missing(&self.cache_dir, true).is_none() {
            self.cached = true;
            return Ok(());
        }
        if !std::mem::replace(&mut self.warned, true) {
            tracing::warn!(
                "graph: the embedding model is not fully cached in {} and [graph] \
                 allow_model_download is off; ingest and recall are skipped until it is, \
                 other graph requests still run",
                self.cache_dir.display()
            );
        }
        Err(GraphServiceError::ModelNotCached(self.cache_dir.clone()))
    }
}

// ── The service ─────────────────────────────────────────────────────────

/// A store that failed to open, classified.
struct OpenError {
    kind: OpenFailure,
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
    fn read(path: &Path) -> std::io::Result<Self> {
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

#[derive(Debug, Clone, Copy, Default)]
struct IngestCounts {
    episodes: u32,
    entities: u32,
    relationships: u32,
}

/// What the service runs with besides its opener.
struct Settings {
    guard: EmbedGuard,
    reopen_after: Duration,
}

/// A boxed store operation, borrowing the store.
type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, GraphServiceError>> + 'a>>;

struct Service<O: Opener> {
    opener: O,
    store: Option<O::Store>,
    guard: EmbedGuard,
    reopen_after: Duration,
    /// The last failed open: its kind, and when.
    failed_open: Option<(OpenFailure, Instant)>,
    /// Failure kinds already logged in this outage.
    logged: HashSet<OpenFailure>,
    extraction: ExtractionQueue,
}

impl<O: Opener> Service<O> {
    fn new(opener: O, settings: Settings, extraction: ExtractionQueue) -> Self {
        Self {
            opener,
            store: None,
            guard: settings.guard,
            reopen_after: settings.reopen_after,
            failed_open: None,
            logged: HashSet::new(),
            extraction,
        }
    }

    /// Serve requests in arrival order until every handle is gone.
    fn run(mut self, mut inbox: mpsc::Receiver<Request>) {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(e) => {
                tracing::warn!("graph: cannot build the graph runtime ({e}); graph requests fail");
                return;
            }
        };
        runtime.block_on(async move {
            while let Some(request) = inbox.recv().await {
                self.serve(request).await;
            }
        });
    }

    async fn serve(&mut self, request: Request) {
        match request {
            Request::Ingest {
                archive,
                extract,
                done,
            } => {
                self.ingest(&archive, extract).await;
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            Request::RecallEpisodes {
                query,
                limit,
                reply,
            } => {
                self.answer(reply, true, |store| {
                    Box::pin(store.episodes_like(query, limit))
                })
                .await;
            }
            Request::Stats { reply } => {
                self.answer(reply, false, |store| Box::pin(store.counts()))
                    .await;
            }
            Request::Feedback { feedback, reply } => {
                self.answer(reply, false, |store| Box::pin(store.feedback(feedback)))
                    .await;
            }
            Request::Query {
                mode,
                query,
                limit,
                reply,
            } => {
                self.answer(reply, mode.embeds(), |store| {
                    Box::pin(store.run_query(mode, query, limit))
                })
                .await;
            }
            Request::SyncPipeline { docs, reply } => {
                self.answer(reply, true, |store| Box::pin(store.pipeline_sync(docs)))
                    .await;
            }
            Request::SyncVigil {
                signals,
                outcomes,
                reply,
            } => {
                self.answer(reply, true, |store| {
                    Box::pin(store.vigil_sync(signals, outcomes))
                })
                .await;
            }
            Request::UnextractedLogs { reply } => {
                self.answer(reply, false, |store| Box::pin(store.pending_logs()))
                    .await;
            }
        }
    }

    /// Run `op` on the ready store and send what it answered, or why the
    /// store was not ready.
    async fn answer<T>(
        &mut self,
        reply: Reply<T>,
        embeds: bool,
        op: impl FnOnce(&O::Store) -> StoreFuture<'_, T>,
    ) {
        let result = match self.ready(embeds).await {
            Ok(store) => op(store).await,
            Err(e) => Err(e),
        };
        let _ = reply.send(result);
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
        match self.opener.open().await {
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
            tracing::warn!(
                "graph: cannot open the store ({}): {}; graph requests fail until it opens, \
                 next attempt in {}s at the earliest",
                err.kind,
                err.message,
                self.reopen_after.as_secs()
            );
        }
        self.failed_open = Some((err.kind, Instant::now()));
        GraphServiceError::Unavailable(err.kind)
    }

    /// Ingest one archive as episodes, then hand it to extraction when
    /// `extract` is on. Logs its own outcome: most callers do not wait.
    async fn ingest(&mut self, path: &Path, extract: bool) {
        let archive = match ArchiveText::read(path) {
            Ok(archive) => archive,
            Err(e) => {
                tracing::warn!("graph ingest: cannot read archive {}: {e}", path.display());
                return;
            }
        };
        let label = archive.label.clone();
        let result = match self.ready(true).await {
            Ok(store) => store.write_episodes(archive).await,
            Err(e) => Err(e),
        };
        self.after_ingest(&label, extract, result);
    }

    fn after_ingest(
        &self,
        label: &ArchiveLabel,
        extract: bool,
        result: Result<IngestCounts, GraphServiceError>,
    ) {
        let name = &label.name;
        match result {
            Ok(counts) => {
                tracing::info!(
                    "graph: ingested archive {name} — {} episodes, {} entities, {} relationships",
                    counts.episodes,
                    counts.entities,
                    counts.relationships,
                );
                if extract {
                    self.queue_extraction(label.log_number);
                }
            }
            Err(e) if e.is_reported() => tracing::debug!("graph: {name} not ingested: {e}"),
            Err(e) => tracing::warn!("graph: ingestion failed for {name}: {e}"),
        }
    }

    fn queue_extraction(&self, log_number: Option<u32>) {
        if let (Some(log_number), Some(queue)) = (log_number, self.extraction.get()) {
            queue(log_number);
        }
    }
}

// ── The real store ──────────────────────────────────────────────────────

/// The pulse's store, opened by recall-echo in the mode
/// `memory/.recall-echo.toml` names. The one place in the process a store
/// is opened.
struct RecallOpener {
    graph_dir: PathBuf,
}

impl Opener for RecallOpener {
    type Store = GraphMemory;

    async fn open(&self) -> Result<GraphMemory, OpenError> {
        GraphMemory::open(&self.graph_dir)
            .await
            .map_err(|err| OpenError {
                kind: OpenFailure::of(&err),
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
        })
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
    Recalled {
        score: hit.score,
        log_number: hit.episode.log_number,
        id,
        text: hit.episode.content.unwrap_or(hit.episode.abstract_text),
    }
}

// ── A fake store, for tests across the crate ────────────────────────────

#[cfg(test)]
pub(crate) mod testing {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use tokio::sync::Notify;

    use super::*;

    /// What a fake graph saw, shared with the test.
    #[derive(Default)]
    pub(crate) struct FakeGraph {
        calls: Mutex<Vec<String>>,
        extracted: Mutex<Vec<u32>>,
        opens: AtomicUsize,
        /// Failures the next opens answer with, in order; then opens succeed.
        open_failures: Mutex<VecDeque<OpenFailure>>,
        /// While set, a stats request waits for [`Self::release`].
        hold_stats: AtomicBool,
        stats_started: Notify,
        stats_released: Notify,
    }

    impl FakeGraph {
        /// Every request served so far, in order: `ingest conversation-007`,
        /// `recall <query>`, `stats`, …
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

        pub(crate) fn fail_opens(&self, kinds: impl IntoIterator<Item = OpenFailure>) {
            self.open_failures.lock().unwrap().extend(kinds);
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
            Ok(IngestCounts {
                episodes: 1,
                ..IngestCounts::default()
            })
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
            Ok(Vec::new())
        }
    }

    /// A graph service over a fake store: no model-cache check, and every
    /// archive ingested with extraction on is recorded in
    /// [`FakeGraph::extracted`].
    pub(crate) fn fake_graph() -> (GraphHandle, Arc<FakeGraph>) {
        fake_graph_with(EmbedGuard::new(PathBuf::new(), true), REOPEN_AFTER)
    }

    pub(super) fn fake_graph_with(
        guard: EmbedGuard,
        reopen_after: Duration,
    ) -> (GraphHandle, Arc<FakeGraph>) {
        let fake = Arc::new(FakeGraph::default());
        let handle = GraphHandle::start(
            FakeOpener(Arc::clone(&fake)),
            Settings {
                guard,
                reopen_after,
            },
        );
        let seen = Arc::clone(&fake);
        handle.on_extractable(Box::new(move |log_number| {
            seen.extracted.lock().unwrap().push(log_number);
        }));
        (handle, fake)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{fake_graph, fake_graph_with};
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
        let buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let sink = Arc::clone(&buf);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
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

    #[tokio::test]
    async fn ingest_is_served_before_a_later_recall() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        assert_eq!(
            graph.ingest(archive(dir.path(), 7), false),
            Enqueued::Queued
        );
        graph.recall_episodes("hello".into(), 3).await.unwrap();

        assert_eq!(fake.calls(), ["ingest conversation-007", "recall hello"]);
        assert!(fake.extracted().is_empty(), "extract=false queues nothing");
    }

    #[tokio::test]
    async fn an_archive_ingested_with_extract_on_is_handed_to_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        graph.ingest_and_wait(archive(dir.path(), 12), true).await;

        assert_eq!(fake.calls(), ["ingest conversation-012"]);
        assert_eq!(fake.extracted(), [12]);
    }

    #[tokio::test]
    async fn an_unreadable_archive_is_skipped_without_opening_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let (graph, fake) = fake_graph();

        graph
            .ingest_and_wait(dir.path().join("conversation-404.md"), true)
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
                assert_eq!(graph.ingest(path.clone(), false), Enqueued::Queued);
            }

            let asked = Instant::now();
            outcome = Some(graph.ingest(path.clone(), false));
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
        assert_eq!(
            warnings.matches("ingest queue full").count(),
            1,
            "{warnings}"
        );
        assert!(
            warnings.contains("conversation-001 not ingested"),
            "{warnings}"
        );
    }

    #[test]
    fn an_unopenable_store_is_logged_once_per_kind() {
        let mut answers = Vec::new();
        let warnings = warnings_of(async {
            let (graph, fake) =
                fake_graph_with(EmbedGuard::new(PathBuf::new(), true), Duration::ZERO);
            fake.fail_opens([
                OpenFailure::Locked,
                OpenFailure::Locked,
                OpenFailure::Config,
                OpenFailure::Config,
            ]);
            for _ in 0..4 {
                answers.push(graph.stats().await);
            }
            answers.push(graph.stats().await);
            assert_eq!(fake.opens(), 5);
        });

        assert_eq!(
            answers,
            [
                Err(GraphServiceError::Unavailable(OpenFailure::Locked)),
                Err(GraphServiceError::Unavailable(OpenFailure::Locked)),
                Err(GraphServiceError::Unavailable(OpenFailure::Config)),
                Err(GraphServiceError::Unavailable(OpenFailure::Config)),
                Ok(GraphCounts::default()),
            ]
        );
        assert_eq!(
            warnings.matches("cannot open the store").count(),
            2,
            "{warnings}"
        );
        assert_eq!(warnings.matches("(locked)").count(), 1, "{warnings}");
        assert_eq!(warnings.matches("(bad config)").count(), 1, "{warnings}");
    }

    #[tokio::test]
    async fn a_failed_open_is_not_retried_before_the_backoff() {
        let (graph, fake) = fake_graph_with(
            EmbedGuard::new(PathBuf::new(), true),
            Duration::from_secs(3600),
        );
        fake.fail_opens([OpenFailure::Locked]);

        for _ in 0..3 {
            assert_eq!(
                graph.stats().await,
                Err(GraphServiceError::Unavailable(OpenFailure::Locked))
            );
        }
        assert_eq!(fake.opens(), 1, "requests in the backoff fail at once");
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
            let (graph, fake) =
                fake_graph_with(EmbedGuard::new(cache.clone(), false), REOPEN_AFTER);
            graph.ingest_and_wait(path, true).await;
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
    }

    #[test]
    fn the_model_cache_is_hf_home_when_set_else_the_store_models_dir() {
        let graph = Path::new("/srv/pulse/memory/graph");
        assert_eq!(
            model_cache_dir(graph, Some("/var/cache/hf".into())),
            PathBuf::from("/var/cache/hf")
        );
        assert_eq!(
            model_cache_dir(graph, None),
            recall_echo::graph::embed::models_dir(graph)
        );
    }

    #[test]
    fn open_failures_are_classified_by_kind() {
        let kind = |err: GraphError| OpenFailure::of(&err);
        assert_eq!(kind(GraphError::Locked("held".into())), OpenFailure::Locked);
        assert_eq!(kind(GraphError::Parse("toml".into())), OpenFailure::Config);
        assert_eq!(
            kind(GraphError::Io(std::io::Error::other("password file"))),
            OpenFailure::Io
        );
        assert_eq!(
            kind(GraphError::Migration("v2".into())),
            OpenFailure::Database
        );
        assert_eq!(kind(GraphError::Embed("model".into())), OpenFailure::Other);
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

    /// The real store end to end. Opens an embedded store in a temp dir and
    /// embeds text, so it needs the model cached at `RECALL_ECHO_MODELS_DIR`.
    #[tokio::test]
    #[ignore = "opens a real store and embeds: set RECALL_ECHO_MODELS_DIR to a seeded models dir"]
    async fn a_real_store_ingests_an_archive_and_recalls_it() {
        let dir = tempfile::tempdir().unwrap();
        let graph = GraphHandle::spawn(dir.path().join("memory").join("graph"), false);
        let conversations = dir.path().join("conversations");
        std::fs::create_dir_all(&conversations).unwrap();
        graph
            .ingest_and_wait(archive(&conversations, 1), false)
            .await;
        assert_eq!(graph.stats().await.unwrap().episodes, 1);
        let recalled = graph.recall_episodes("hello".into(), 3).await.unwrap();
        assert_eq!(recalled.first().and_then(|r| r.log_number), Some(1));
    }
}
