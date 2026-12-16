use afflux_core::{
    CursorSink, DownloadOptions, DownloadOutcome, EngineError, SegmentedDownloadRequest,
    TokenBucket, build_http1_client, download_segmented, finalize_intent, probe,
    resolve_unique_destination, resume_segmented, sanitize_filename,
};
use afflux_domain::{DownloadId, Generation, JobState};
use afflux_ipc::{DataDirLock, IpcJobView};
use afflux_store::{JobSummary, Store, StoreError};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

/// Events emitted to subscribers (in-process UI hosts and daemon IPC
/// bridges). `JobProgress` is lossy/coalesced under backpressure;
/// `JobUpdated`/`JobRemoved` are lifecycle-reliable (a lagging subscriber
/// may still miss frames after a broadcast overflow — `List` is the
/// source of truth for resync).
#[derive(Debug, Clone)]
pub enum ServiceEvent {
    JobUpdated {
        view: IpcJobView,
    },
    JobProgress {
        id: u64,
        bytes_committed: u64,
        total_len: Option<u64>,
    },
    JobRemoved {
        id: u64,
    },
}

/// Lossy progress channel from a download task to its forwarder
/// (`(bytes_committed, total_len)` ticks; core `try_send`s, drops on full).
type ProgressSink = mpsc::Sender<(u64, Option<u64>)>;

pub const MAX_ACTIVE_DOWNLOADS: usize = 3;
pub const DEFAULT_SEGMENTS: u32 = 8;

/// Retry policy for transient download failures (stalls, connection drops,
/// premature EOF, HTTP 429/5xx). Attempts resume from durable SQLite
/// checkpoints; fatal errors (representation invalidation, 4xx, checksum,
/// store/writer failures) are never retried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub stall_timeout: Duration,
    /// Daemon-wide body-read limit shared by all downloads (bytes/second).
    pub global_rate_bps: Option<u64>,
    /// Per-connection (per-segment) body-read limit (bytes/second).
    pub connection_rate_bps: Option<u64>,
    /// Force the ALPN-negotiated HTTP/2 client (HTTP/1.1 remains default;
    /// servers rejecting it with 505 auto-fallback per probe).
    pub force_http2: bool,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(30),
            global_rate_bps: None,
            connection_rate_bps: None,
            force_http2: false,
        }
    }
}

fn is_retryable(err: &EngineError) -> bool {
    match err {
        EngineError::Stalled(_) | EngineError::Http(_) | EngineError::Io(_) => true,
        EngineError::UnexpectedStatus(status) => *status == 429 || *status >= 500,
        _ => false,
    }
}

struct FreshSpec {
    url: String,
    staging_path: PathBuf,
    destination_path: PathBuf,
    segments: u32,
}

fn parse_hash(
    expected: &Option<(String, String)>,
) -> Result<Option<(afflux_core::HashKind, String)>, String> {
    match expected {
        Some((kind, hex)) => Ok(Some((
            afflux_core::HashKind::from_name(kind)
                .ok_or_else(|| format!("unsupported hash kind: {kind}"))?,
            hex.clone(),
        ))),
        None => Ok(None),
    }
}

async fn backoff_sleep(delay: Duration, cancel: &AtomicBool) {
    let mut remaining = delay;
    while remaining > Duration::ZERO {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let slice = remaining.min(Duration::from_millis(50));
        tokio::time::sleep(slice).await;
        remaining = remaining.saturating_sub(slice);
    }
}

struct RunParams {
    db_path: PathBuf,
    id: u64,
    fresh: Option<FreshSpec>,
    cancel: Arc<AtomicBool>,
    policy: RetryPolicy,
    global_limiter: Option<Arc<TokenBucket>>,
    rate_limit_bps: Option<u64>,
    expected_hash: Option<(afflux_core::HashKind, String)>,
    cursor_sink: Option<CursorSink>,
    progress_tx: Option<ProgressSink>,
}

async fn run_with_retries(params: RunParams) -> Result<DownloadOutcome, String> {
    let RunParams {
        db_path,
        id,
        fresh,
        cancel,
        policy,
        global_limiter,
        rate_limit_bps,
        expected_hash,
        cursor_sink,
        progress_tx,
    } = params;
    let mut store = Store::open(&db_path).map_err(|e| e.to_string())?;
    let client = build_http1_client().map_err(|e| e.to_string())?;
    let max_attempts = policy.max_attempts.max(1);
    let mut attempt: u32 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let bytes = store
                .list_jobs()
                .map(|jobs| {
                    jobs.iter()
                        .find(|j| j.download_id.0 == id)
                        .map_or(0, |j| j.bytes_committed)
                })
                .unwrap_or(0);
            return Ok(DownloadOutcome::Paused(bytes));
        }
        let exists = store
            .load_job(DownloadId(id))
            .map(|job| job.is_some())
            .unwrap_or(false);
        let opts = DownloadOptions {
            segments_count: fresh
                .as_ref()
                .map_or(DEFAULT_SEGMENTS, |s| s.segments.max(1)),
            checkpoint_interval: Duration::from_millis(250),
            stall_timeout: policy.stall_timeout,
            rate_limiter: rate_limit_bps
                .filter(|rate| *rate > 0)
                .map(|rate| Arc::new(TokenBucket::new(rate))),
            global_limiter: global_limiter.clone(),
            connection_rate_bps: policy.connection_rate_bps.filter(|rate| *rate > 0),
            force_http2: policy.force_http2,
            cursor_sink: cursor_sink.clone(),
            progress_tx: progress_tx.clone(),
            expected_hash: expected_hash.clone(),
            cancel: Arc::clone(&cancel),
            ..DownloadOptions::default()
        };
        let result = if exists {
            resume_segmented(&client, &mut store, DownloadId(id), &opts).await
        } else {
            match &fresh {
                Some(spec) => {
                    download_segmented(
                        &client,
                        &mut store,
                        &SegmentedDownloadRequest {
                            download_id: DownloadId(id),
                            generation: Generation(1),
                            url: &spec.url,
                            staging_path: &spec.staging_path,
                            destination_path: &spec.destination_path,
                            segments_count: spec.segments,
                            per_origin_limit: 8,
                        },
                        &opts,
                    )
                    .await
                }
                None => Err(EngineError::JobNotFound(DownloadId(id))),
            }
        };
        match result {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                if !is_retryable(&err) || attempt + 1 >= max_attempts {
                    return Err(err.to_string());
                }
                let delay = policy
                    .base_delay
                    .checked_mul(1u32 << attempt.min(10))
                    .unwrap_or(policy.max_delay)
                    .min(policy.max_delay);
                attempt += 1;
                backoff_sleep(delay, &cancel).await;
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("{0}")]
    Message(String),
}

type Reply<T> = oneshot::Sender<Result<T, String>>;

#[derive(Debug, Clone)]
pub struct AddSpec {
    pub url: String,
    pub dir: Option<PathBuf>,
    pub name: Option<String>,
    pub segments: u32,
    /// Per-download body-read limit (bytes/second).
    pub rate_limit_bps: Option<u64>,
    /// Expected content hash as `(kind, hex)` e.g. `("sha256", "ab…")`.
    pub expected_hash: Option<(String, String)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    pub finalized: usize,
    pub stale_paused: usize,
}

/// Startup recovery: finish pending finalization intents (quarantining failures
/// so one poisoned intent cannot brick every other command) and mark jobs left
/// in `Downloading` by a dead process as `Paused`.
pub fn reconcile(store: &mut Store) -> Result<ReconcileReport, ServiceError> {
    let mut report = ReconcileReport::default();
    for intent in store.pending_finalization_intents()? {
        match finalize_intent(store, &intent) {
            Ok(()) => report.finalized += 1,
            Err(err) => {
                eprintln!(
                    "warning: finalization intent for job {} quarantined: {err}",
                    intent.download_id.0
                );
            }
        }
    }
    for summary in store.list_jobs()? {
        if summary.state == JobState::Downloading {
            store.set_job_state(summary.download_id, summary.generation, JobState::Paused)?;
            report.stale_paused += 1;
        }
    }
    Ok(report)
}

#[must_use]
pub fn view_from_summary(s: &JobSummary) -> IpcJobView {
    IpcJobView {
        id: s.download_id.0,
        state: format!("{:?}", s.state),
        generation: s.generation.0,
        url: s.url.clone(),
        total_len: s.total_len,
        bytes_committed: s.bytes_committed,
        staging_path: s.staging_path.clone(),
        destination_path: s.destination_path.clone(),
    }
}

enum Command {
    Add {
        req: AddSpec,
        reply: Reply<IpcJobView>,
    },
    List {
        reply: oneshot::Sender<Result<Vec<IpcJobView>, String>>,
    },
    Pause {
        id: u64,
        reply: Reply<IpcJobView>,
    },
    Resume {
        id: u64,
        rate_limit_bps: Option<u64>,
        expected_hash: Option<(String, String)>,
        url: Option<String>,
        reply: Reply<IpcJobView>,
    },
    Remove {
        id: u64,
        reply: Reply<IpcJobView>,
    },
    Capture {
        url: String,
        filename: Option<String>,
        reply: Reply<IpcJobView>,
    },
    CommitCursors {
        download_id: DownloadId,
        generation: Generation,
        updates: Vec<(afflux_domain::SegmentId, u64)>,
        reply: oneshot::Sender<Result<(), EngineError>>,
    },
    Progress {
        id: u64,
        bytes: u64,
        total: Option<u64>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    Finished {
        id: u64,
        outcome: Result<DownloadOutcome, String>,
    },
}

struct Running {
    cancel: Arc<AtomicBool>,
    waiters: Vec<Reply<IpcJobView>>,
}

enum PendingWork {
    Fresh {
        id: u64,
        url: String,
        staging_path: PathBuf,
        destination_path: PathBuf,
        segments: u32,
        rate_limit_bps: Option<u64>,
        expected_hash: Option<(String, String)>,
        waiters: Vec<Reply<IpcJobView>>,
    },
    Resume {
        id: u64,
        rate_limit_bps: Option<u64>,
        expected_hash: Option<(String, String)>,
        waiters: Vec<Reply<IpcJobView>>,
    },
}

impl PendingWork {
    fn id(&self) -> u64 {
        match self {
            Self::Fresh { id, .. } | Self::Resume { id, .. } => *id,
        }
    }
    fn waiters_mut(&mut self) -> &mut Vec<Reply<IpcJobView>> {
        match self {
            Self::Fresh { waiters, .. } | Self::Resume { waiters, .. } => waiters,
        }
    }
    fn take_waiters(self) -> Vec<Reply<IpcJobView>> {
        match self {
            Self::Fresh { waiters, .. } | Self::Resume { waiters, .. } => waiters,
        }
    }
}

struct Actor {
    store: Store,
    data_dir: PathBuf,
    db_path: PathBuf,
    default_download_dir: PathBuf,
    retry_policy: RetryPolicy,
    global_limiter: Option<Arc<TokenBucket>>,
    tx: mpsc::Sender<Command>,
    shutdown_tx: watch::Sender<bool>,
    running: HashMap<u64, Running>,
    pending: VecDeque<PendingWork>,
    remove_on_finish: HashSet<u64>,
    events_tx: broadcast::Sender<ServiceEvent>,
    last_progress_emit: HashMap<u64, std::time::Instant>,
}

impl Actor {
    fn view(&self, id: u64) -> Result<IpcJobView, String> {
        self.store
            .list_jobs()
            .map_err(|e| e.to_string())?
            .iter()
            .find(|s| s.download_id.0 == id)
            .map(view_from_summary)
            .ok_or_else(|| format!("job {id} not found"))
    }

    fn resolve_waiters(waiters: Vec<Reply<IpcJobView>>, result: Result<IpcJobView, String>) {
        for waiter in waiters {
            let _ = waiter.send(result.clone());
        }
    }

    fn emit_updated(&self, id: u64) {
        if let Ok(view) = self.view(id) {
            let _ = self.events_tx.send(ServiceEvent::JobUpdated { view });
        }
    }

    /// Per-job async channels to the actor:
    ///
    /// - cursor sink: core checkpoint tasks `send().await` a
    ///   `CursorCommit` and await the actor's oneshot reply. Every
    ///   commit therefore runs on the actor, serialized through its
    ///   single `Store` connection (the dedicated-writer design).
    ///   Never block a runtime thread on this reply: on a
    ///   current-thread runtime that starves the actor itself.
    /// - progress: lossy. Core `try_send`s ticks; this forwarder
    ///   forwards them to the actor, which coalesces before emitting
    ///   to subscribers. A frozen UI never stalls a download.
    fn task_channels(&self, job_id: u64) -> (Option<CursorSink>, Option<ProgressSink>) {
        let (commit_tx, mut commit_rx) = mpsc::channel::<afflux_core::CursorCommit>(64);
        let actor_tx = self.tx.clone();
        tokio::spawn(async move {
            while let Some(commit) = commit_rx.recv().await {
                let afflux_core::CursorCommit {
                    download_id,
                    generation,
                    updates,
                    reply,
                } = commit;
                if actor_tx
                    .send(Command::CommitCursors {
                        download_id,
                        generation,
                        updates,
                        reply,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let (progress_tx, mut progress_rx) = mpsc::channel::<(u64, Option<u64>)>(64);
        let actor_tx = self.tx.clone();
        tokio::spawn(async move {
            while let Some((bytes, total)) = progress_rx.recv().await {
                if actor_tx
                    .send(Command::Progress {
                        id: job_id,
                        bytes,
                        total,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        (Some(commit_tx), Some(progress_tx))
    }

    fn spawn_fresh(
        &mut self,
        id: u64,
        spec: FreshSpec,
        rate_limit_bps: Option<u64>,
        expected_hash: Option<(String, String)>,
        waiters: Vec<Reply<IpcJobView>>,
    ) {
        self.last_progress_emit.remove(&id);
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.insert(
            id,
            Running {
                cancel: Arc::clone(&cancel),
                waiters,
            },
        );
        let tx = self.tx.clone();
        let db_path = self.db_path.clone();
        let policy = self.retry_policy;
        let global_limiter = self.global_limiter.clone();
        let parsed_hash = parse_hash(&expected_hash).ok().flatten();
        let (cursor_sink, progress_tx) = self.task_channels(id);
        tokio::spawn(async move {
            let outcome = run_with_retries(RunParams {
                db_path,
                id,
                fresh: Some(spec),
                cancel,
                policy,
                global_limiter,
                rate_limit_bps,
                expected_hash: parsed_hash,
                cursor_sink,
                progress_tx,
            })
            .await;
            let _ = tx.send(Command::Finished { id, outcome }).await;
        });
    }

    fn spawn_resume(
        &mut self,
        id: u64,
        rate_limit_bps: Option<u64>,
        expected_hash: Option<(String, String)>,
        waiters: Vec<Reply<IpcJobView>>,
    ) {
        self.last_progress_emit.remove(&id);
        let cancel = Arc::new(AtomicBool::new(false));
        self.running.insert(
            id,
            Running {
                cancel: Arc::clone(&cancel),
                waiters,
            },
        );
        let tx = self.tx.clone();
        let db_path = self.db_path.clone();
        let policy = self.retry_policy;
        let global_limiter = self.global_limiter.clone();
        let parsed_hash = parse_hash(&expected_hash).ok().flatten();
        let (cursor_sink, progress_tx) = self.task_channels(id);
        tokio::spawn(async move {
            let outcome = run_with_retries(RunParams {
                db_path,
                id,
                fresh: None,
                cancel,
                policy,
                global_limiter,
                rate_limit_bps,
                expected_hash: parsed_hash,
                cursor_sink,
                progress_tx,
            })
            .await;
            let _ = tx.send(Command::Finished { id, outcome }).await;
        });
    }

    fn try_start_pending(&mut self) {
        while self.running.len() < MAX_ACTIVE_DOWNLOADS {
            let Some(work) = self.pending.pop_front() else {
                break;
            };
            match work {
                PendingWork::Fresh {
                    id,
                    url,
                    staging_path,
                    destination_path,
                    segments,
                    rate_limit_bps,
                    expected_hash,
                    waiters,
                } => self.spawn_fresh(
                    id,
                    FreshSpec {
                        url,
                        staging_path,
                        destination_path,
                        segments,
                    },
                    rate_limit_bps,
                    expected_hash,
                    waiters,
                ),
                PendingWork::Resume {
                    id,
                    rate_limit_bps,
                    expected_hash,
                    waiters,
                } => {
                    // Skip if the job vanished or completed while queued.
                    match self.view(id) {
                        Ok(view) if view.state == "Complete" => {
                            Self::resolve_waiters(waiters, Ok(view));
                        }
                        Ok(_) => self.spawn_resume(id, rate_limit_bps, expected_hash, waiters),
                        Err(e) => Self::resolve_waiters(waiters, Err(e)),
                    }
                }
            }
        }
    }

    async fn prepare_fresh(&mut self, req: &AddSpec) -> Result<PendingWork, String> {
        parse_hash(&req.expected_hash)?;
        let download_id = self
            .store
            .allocate_download_id()
            .map_err(|e| e.to_string())?;
        let client = build_http1_client().map_err(|e| e.to_string())?;
        let probed = probe(&client, &req.url).await.map_err(|e| e.to_string())?;
        let raw_name = req
            .name
            .clone()
            .or_else(|| probed.filename_hint.clone())
            .unwrap_or_else(|| format!("afflux-{}.bin", download_id.0));
        let filename = sanitize_filename(&raw_name)
            .unwrap_or_else(|_| format!("afflux-{}.bin", download_id.0));
        let dir = req
            .dir
            .clone()
            .unwrap_or_else(|| self.default_download_dir.clone());
        let destination_path =
            resolve_unique_destination(&dir, &filename).map_err(|e| e.to_string())?;
        let staging_path = self
            .data_dir
            .join("staging")
            .join(format!("{}.part", download_id.0));
        if let Some(parent) = staging_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        Ok(PendingWork::Fresh {
            id: download_id.0,
            url: req.url.clone(),
            staging_path,
            destination_path,
            segments: req.segments.max(1),
            rate_limit_bps: req.rate_limit_bps,
            expected_hash: req.expected_hash.clone(),
            waiters: vec![],
        })
    }

    /// Creates a durable placeholder job for a browser capture and queues its
    /// download. Replies only after the job row is persisted, so a browser may
    /// safely cancel its own download once acknowledged.
    fn handle_capture(&mut self, url: String, filename: Option<String>, reply: Reply<IpcJobView>) {
        let result = (|| -> Result<DownloadId, String> {
            let download_id = self
                .store
                .allocate_download_id()
                .map_err(|e| e.to_string())?;
            let raw_name = filename
                .clone()
                .filter(|f| !f.trim().is_empty())
                .or_else(|| {
                    url.split(['?', '#'])
                        .next()
                        .and_then(|u| u.rsplit('/').next())
                        .map(str::to_owned)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| format!("afflux-{}.bin", download_id.0));
            let filename = sanitize_filename(&raw_name)
                .unwrap_or_else(|_| format!("afflux-{}.bin", download_id.0));
            let destination_path =
                resolve_unique_destination(&self.default_download_dir, &filename)
                    .map_err(|e| e.to_string())?;
            let staging_path = self
                .data_dir
                .join("staging")
                .join(format!("{}.part", download_id.0));
            if let Some(parent) = staging_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let identity = afflux_domain::RepresentationIdentity {
                etag: None,
                last_modified: None,
                total_len: None,
            };
            let segments = [afflux_domain::SegmentLease {
                download_id,
                segment_id: afflux_domain::SegmentId(0),
                generation: Generation(1),
                start: 0,
                end_exclusive: afflux_core::UNBOUNDED_END,
                committed_cursor: 0,
            }];
            self.store
                .create_http_job(&afflux_store::NewHttpJob {
                    download_id,
                    generation: Generation(1),
                    url: &url,
                    identity: &identity,
                    expected_hash: None,
                    staging_path: &staging_path.to_string_lossy(),
                    destination_path: &destination_path.to_string_lossy(),
                    segments: &segments,
                })
                .map_err(|e| e.to_string())?;
            Ok(download_id)
        })();
        match result {
            Ok(download_id) => {
                self.pending.push_back(PendingWork::Resume {
                    id: download_id.0,
                    rate_limit_bps: None,
                    expected_hash: None,
                    waiters: vec![],
                });
                self.try_start_pending();
                self.emit_updated(download_id.0);
                let _ = reply.send(self.view(download_id.0));
            }
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }

    fn handle_finished(&mut self, id: u64, outcome: Result<DownloadOutcome, String>) {
        let Some(running) = self.running.remove(&id) else {
            return;
        };
        if self.remove_on_finish.remove(&id) {
            if let Ok(Some(stored)) = self.store.load_job(DownloadId(id)) {
                let _ = std::fs::remove_file(&stored.staging_path);
            }
            let _ = self.store.delete_job(DownloadId(id));
            Self::resolve_waiters(running.waiters, Err("download removed".to_owned()));
        } else {
            let result = match outcome {
                Ok(_) => self.view(id),
                Err(e) => Err(e),
            };
            if let Ok(view) = &result {
                let _ = self
                    .events_tx
                    .send(ServiceEvent::JobUpdated { view: view.clone() });
            }
            Self::resolve_waiters(running.waiters, result);
        }
        self.try_start_pending();
    }

    async fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        // Auto-resume incomplete jobs left by a previous process.
        if let Ok(jobs) = self.store.list_jobs() {
            for job in jobs {
                if job.auto_resume
                    && matches!(
                        job.state,
                        JobState::Paused
                            | JobState::Failed
                            | JobState::Queued
                            | JobState::Probing
                            | JobState::RetryScheduled
                    )
                {
                    self.pending.push_back(PendingWork::Resume {
                        id: job.download_id.0,
                        rate_limit_bps: None,
                        expected_hash: None,
                        waiters: vec![],
                    });
                }
            }
        }
        self.try_start_pending();

        while let Some(cmd) = rx.recv().await {
            match cmd {
                Command::Add { req, reply } => {
                    // Prepare first so the reply waiter is registered on the work item.
                    match self.prepare_fresh(&req).await {
                        Ok(mut work) => {
                            let id = work.id();
                            work.waiters_mut().push(reply);
                            self.pending.push_back(work);
                            self.try_start_pending();
                            // Fresh rows are created by the download task;
                            // if it has not run yet this is a no-op and the
                            // first progress tick emits the lifecycle update.
                            self.emit_updated(id);
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                Command::List { reply } => {
                    let _ = reply.send(
                        self.store
                            .list_jobs()
                            .map(|jobs| jobs.iter().map(view_from_summary).collect())
                            .map_err(|e| e.to_string()),
                    );
                }
                Command::Pause { id, reply } => {
                    if let Some(running) = self.running.get(&id) {
                        running.cancel.store(true, Ordering::Relaxed);
                        if let Ok(Some(stored)) = self.store.load_job(DownloadId(id)) {
                            let _ = self.store.set_auto_resume(
                                DownloadId(id),
                                stored.generation,
                                false,
                            );
                        }
                        self.emit_updated(id);
                        let _ = reply.send(self.view(id));
                    } else if let Some(pos) = self.pending.iter().position(|w| w.id() == id) {
                        let work = self.pending.remove(pos).expect("position checked");
                        let waiters = work.take_waiters();
                        let result = (|| {
                            let stored = self
                                .store
                                .load_job(DownloadId(id))
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("job {id} not found"))?;
                            if stored.state == JobState::Complete {
                                return Err("job already complete".to_owned());
                            }
                            self.store
                                .set_job_state(DownloadId(id), stored.generation, JobState::Paused)
                                .map_err(|e| e.to_string())?;
                            self.store
                                .set_auto_resume(DownloadId(id), stored.generation, false)
                                .map_err(|e| e.to_string())?;
                            self.view(id)
                        })();
                        Self::resolve_waiters(waiters, result.clone());
                        if let Ok(view) = &result {
                            let _ = self
                                .events_tx
                                .send(ServiceEvent::JobUpdated { view: view.clone() });
                        }
                        let _ = reply.send(result);
                    } else {
                        let result = (|| {
                            let stored = self
                                .store
                                .load_job(DownloadId(id))
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("job {id} not found"))?;
                            if stored.state == JobState::Complete {
                                return Err("job already complete".to_owned());
                            }
                            self.store
                                .set_job_state(DownloadId(id), stored.generation, JobState::Paused)
                                .map_err(|e| e.to_string())?;
                            self.store
                                .set_auto_resume(DownloadId(id), stored.generation, false)
                                .map_err(|e| e.to_string())?;
                            self.view(id)
                        })();
                        if let Ok(view) = &result {
                            let _ = self
                                .events_tx
                                .send(ServiceEvent::JobUpdated { view: view.clone() });
                        }
                        let _ = reply.send(result);
                    }
                }
                Command::Resume {
                    id,
                    rate_limit_bps,
                    expected_hash,
                    url,
                    reply,
                } => {
                    // Apply expired-link refresh + re-enable auto-resume at command time.
                    if let Some(new_url) = &url {
                        if !(new_url.starts_with("http://") || new_url.starts_with("https://")) {
                            let _ = reply.send(Err("unsupported URL scheme".to_owned()));
                            continue;
                        }
                        if let Err(e) = self.store.set_http_url(DownloadId(id), new_url) {
                            let _ = reply.send(Err(e.to_string()));
                            continue;
                        }
                    }
                    if let Ok(Some(stored)) = self.store.load_job(DownloadId(id)) {
                        let _ = self
                            .store
                            .set_auto_resume(DownloadId(id), stored.generation, true);
                    }
                    if let Some(running) = self.running.get_mut(&id) {
                        running.waiters.push(reply);
                    } else if let Some(work) = self.pending.iter_mut().find(|w| w.id() == id) {
                        work.waiters_mut().push(reply);
                    } else {
                        match self.view(id) {
                            Ok(view) if view.state == "Complete" => {
                                let _ = reply.send(Ok(view));
                            }
                            Ok(_) => {
                                self.pending.push_back(PendingWork::Resume {
                                    id,
                                    rate_limit_bps,
                                    expected_hash,
                                    waiters: vec![reply],
                                });
                                self.try_start_pending();
                                self.emit_updated(id);
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                }
                Command::Remove { id, reply } => {
                    if let Some(running) = self.running.get(&id) {
                        running.cancel.store(true, Ordering::Relaxed);
                        self.remove_on_finish.insert(id);
                        let _ = self.events_tx.send(ServiceEvent::JobRemoved { id });
                        let _ = reply.send(self.view(id));
                    } else if let Some(pos) = self.pending.iter().position(|w| w.id() == id) {
                        let work = self.pending.remove(pos).expect("position checked");
                        Self::resolve_waiters(
                            work.take_waiters(),
                            Err("download removed".to_owned()),
                        );
                        let view = self.view(id);
                        if let Ok(Some(stored)) = self.store.load_job(DownloadId(id)) {
                            let _ = std::fs::remove_file(&stored.staging_path);
                        }
                        let _ = self.store.delete_job(DownloadId(id));
                        let _ = self.events_tx.send(ServiceEvent::JobRemoved { id });
                        let _ = reply.send(view);
                    } else {
                        let view = self.view(id);
                        if let Ok(Some(stored)) = self.store.load_job(DownloadId(id)) {
                            let _ = std::fs::remove_file(&stored.staging_path);
                        }
                        let _ = self.store.delete_job(DownloadId(id));
                        let _ = self.events_tx.send(ServiceEvent::JobRemoved { id });
                        let _ = reply.send(view);
                    }
                }
                Command::Capture {
                    url,
                    filename,
                    reply,
                } => {
                    self.handle_capture(url, filename, reply);
                }
                Command::CommitCursors {
                    download_id,
                    generation,
                    updates,
                    reply,
                } => {
                    let result = self
                        .store
                        .commit_segment_cursors(download_id, generation, &updates)
                        .map_err(EngineError::from);
                    let _ = reply.send(result);
                }
                Command::Progress { id, bytes, total } => {
                    let now = std::time::Instant::now();
                    let first_seen = !self.last_progress_emit.contains_key(&id);
                    let should_emit = match self.last_progress_emit.get(&id) {
                        Some(last) => now.duration_since(*last) >= Duration::from_millis(200),
                        None => true,
                    };
                    if should_emit {
                        if first_seen {
                            // Job row definitely exists by the first
                            // checkpoint; give subscribers full metadata
                            // before the bare progress tick.
                            self.emit_updated(id);
                        }
                        self.last_progress_emit.insert(id, now);
                        let _ = self.events_tx.send(ServiceEvent::JobProgress {
                            id,
                            bytes_committed: bytes,
                            total_len: total,
                        });
                    }
                }
                Command::Shutdown { reply } => {
                    for running in self.running.values() {
                        running.cancel.store(true, Ordering::Relaxed);
                    }
                    let mut waiters: Vec<Reply<IpcJobView>> = Vec::new();
                    for (_, running) in self.running.drain() {
                        waiters.extend(running.waiters);
                    }
                    while let Some(work) = self.pending.pop_front() {
                        waiters.extend(work.take_waiters());
                    }
                    Self::resolve_waiters(waiters, Err("service shutting down".to_owned()));
                    // Reply BEFORE signaling watchers so the ShutdownOk frame
                    // can reach the client before the daemon main loop exits.
                    let _ = reply.send(());
                    let _ = self.shutdown_tx.send(true);
                    break;
                }
                Command::Finished { id, outcome } => {
                    self.handle_finished(id, outcome);
                }
            }
        }
    }
}

/// Cloneable handle to the service actor. Owns the command channel only;
/// the `DataDirLock` passed to `start` is held by the actor for its lifetime.
#[derive(Clone)]
pub struct ServiceHandle {
    tx: mpsc::Sender<Command>,
    shutdown_watch: watch::Receiver<bool>,
    events_tx: broadcast::Sender<ServiceEvent>,
}

impl ServiceHandle {
    /// Starts the actor with the default retry policy.
    pub async fn start(
        data_dir: PathBuf,
        default_download_dir: PathBuf,
        lock: DataDirLock,
    ) -> Result<Self, ServiceError> {
        Self::start_with_policy(data_dir, default_download_dir, lock, RetryPolicy::default()).await
    }

    /// Starts the actor: reconciles the store, then auto-resumes incomplete jobs
    /// (up to `MAX_ACTIVE_DOWNLOADS` concurrently).
    pub async fn start_with_policy(
        data_dir: PathBuf,
        default_download_dir: PathBuf,
        lock: DataDirLock,
        retry_policy: RetryPolicy,
    ) -> Result<Self, ServiceError> {
        std::fs::create_dir_all(data_dir.join("staging"))?;
        let db_path = data_dir.join("afflux.db");
        let mut store = Store::open(&db_path)?;
        reconcile(&mut store)?;
        let (tx, rx) = mpsc::channel::<Command>(64);
        let (shutdown_tx, shutdown_watch) = watch::channel(false);
        let global_limiter = retry_policy
            .global_rate_bps
            .filter(|rate| *rate > 0)
            .map(|rate| Arc::new(TokenBucket::new(rate)));
        let (events_tx, _events_rx) = broadcast::channel::<ServiceEvent>(256);
        let actor = Actor {
            store,
            data_dir,
            db_path,
            default_download_dir,
            retry_policy,
            global_limiter,
            tx: tx.clone(),
            shutdown_tx,
            running: HashMap::new(),
            pending: VecDeque::new(),
            remove_on_finish: HashSet::new(),
            events_tx: events_tx.clone(),
            last_progress_emit: HashMap::new(),
        };
        // Keep the lock alive for exactly the actor's lifetime.
        tokio::spawn(async move {
            let _lock = lock;
            actor.run(rx).await;
        });
        Ok(Self {
            tx,
            shutdown_watch,
            events_tx,
        })
    }

    /// Subscribes to coalesced service events (progress is lossy under
    /// backpressure; lifecycle transitions are reliable — resync via
    /// `list()` after any lag).
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ServiceEvent> {
        self.events_tx.subscribe()
    }

    #[must_use]
    pub fn shutdown_watch(&self) -> watch::Receiver<bool> {
        self.shutdown_watch.clone()
    }

    async fn call<T>(
        &self,
        cmd: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Command,
    ) -> Result<T, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(cmd(reply_tx))
            .await
            .map_err(|_| "service actor stopped".to_owned())?;
        reply_rx
            .await
            .map_err(|_| "service actor dropped reply".to_owned())?
    }

    pub async fn add(&self, req: AddSpec) -> Result<IpcJobView, String> {
        self.call(move |reply| Command::Add { req, reply }).await
    }

    pub async fn list(&self) -> Result<Vec<IpcJobView>, String> {
        self.call(|reply| Command::List { reply }).await
    }

    pub async fn pause(&self, id: u64) -> Result<IpcJobView, String> {
        self.call(move |reply| Command::Pause { id, reply }).await
    }

    pub async fn resume(
        &self,
        id: u64,
        rate_limit_bps: Option<u64>,
        expected_hash: Option<(String, String)>,
        url: Option<String>,
    ) -> Result<IpcJobView, String> {
        self.call(move |reply| Command::Resume {
            id,
            rate_limit_bps,
            expected_hash,
            url,
            reply,
        })
        .await
    }

    pub async fn remove(&self, id: u64) -> Result<IpcJobView, String> {
        self.call(move |reply| Command::Remove { id, reply }).await
    }

    /// Durably records a browser capture as a new download job and returns
    /// its view once persisted (the download itself proceeds asynchronously).
    pub async fn capture(
        &self,
        url: String,
        filename: Option<String>,
    ) -> Result<IpcJobView, String> {
        self.call(move |reply| Command::Capture {
            url,
            filename,
            reply,
        })
        .await
    }

    pub async fn shutdown(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(Command::Shutdown { reply: reply_tx })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }
}
