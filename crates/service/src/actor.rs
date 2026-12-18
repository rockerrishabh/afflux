use crate::channels;
use crate::events::ServiceEvent;
use crate::policy::{AddSpec, MAX_ACTIVE_DOWNLOADS, Reply, RetryPolicy};
use crate::runner::{
    FreshSpec, RunParams, create_sealed_placeholder, parse_hash, run_with_retries,
    view_from_summary,
};
use afflux_core::{
    DownloadOutcome, EngineError, TokenBucket, build_http1_client_with, probe_with,
    resolve_unique_destination, sanitize_filename,
};
use afflux_domain::{DownloadId, Generation, JobState, SegmentId};
use afflux_ipc::IpcJobView;
use afflux_store::{KeyId, Store};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

pub(crate) enum Command {
    Add {
        req: AddSpec,
        reply: Reply<IpcJobView>,
    },
    /// Like `Add`, but the reply resolves as soon as the job is created
    /// and queued (with the download id), surfacing probe/creation errors
    /// to the caller instead of holding the reply until completion.
    Queue {
        req: AddSpec,
        reply: oneshot::Sender<Result<u64, String>>,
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
        updates: Vec<(SegmentId, u64)>,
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

pub(crate) struct Running {
    cancel: Arc<AtomicBool>,
    waiters: Vec<Reply<IpcJobView>>,
}

pub(crate) enum PendingWork {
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

pub(crate) struct Actor {
    pub(crate) store: Store,
    pub(crate) data_dir: PathBuf,
    pub(crate) db_path: PathBuf,
    pub(crate) default_download_dir: PathBuf,
    pub(crate) retry_policy: RetryPolicy,
    pub(crate) global_limiter: Option<Arc<TokenBucket>>,
    pub(crate) tx: mpsc::Sender<Command>,
    pub(crate) shutdown_tx: watch::Sender<bool>,
    pub(crate) running: HashMap<u64, Running>,
    pub(crate) pending: VecDeque<PendingWork>,
    pub(crate) remove_on_finish: HashSet<u64>,
    pub(crate) events_tx: broadcast::Sender<ServiceEvent>,
    pub(crate) last_progress_emit: HashMap<u64, std::time::Instant>,
    /// Lazily-loaded vault key (keychain access must never stall startup).
    pub(crate) vault: Option<Option<([u8; 32], KeyId)>>,
}

impl Actor {
    pub(crate) fn view(&self, id: u64) -> Result<IpcJobView, String> {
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

    pub(crate) fn emit_updated(&self, id: u64) {
        if let Ok(view) = self.view(id) {
            let _ = self.events_tx.send(ServiceEvent::JobUpdated { view });
        }
    }

    fn pause_stored_job(&mut self, id: u64) -> Result<IpcJobView, String> {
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
    }

    fn purge_job(&mut self, id: u64) {
        if let Ok(Some(stored)) = self.store.load_job(DownloadId(id)) {
            let _ = std::fs::remove_file(&stored.staging_path);
        }
        let _ = self.store.delete_download_headers(DownloadId(id));
        let _ = self.store.delete_job(DownloadId(id));
    }

    fn spawn_job(
        &mut self,
        id: u64,
        fresh: Option<FreshSpec>,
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
        // Load the vault key only on resume when a sealed record exists.
        let master_key = if fresh.is_none()
            && self
                .store
                .has_download_headers(DownloadId(id))
                .unwrap_or(false)
        {
            self.master_key()
        } else {
            None
        };
        let tx = self.tx.clone();
        let db_path = self.db_path.clone();
        let policy = self.retry_policy.clone();
        let global_limiter = self.global_limiter.clone();
        let parsed_hash = parse_hash(&expected_hash).ok().flatten();
        let (cursor_sink, progress_tx) = channels::task_channels(self.tx.clone(), id);
        tokio::spawn(async move {
            let outcome = run_with_retries(RunParams {
                db_path,
                id,
                fresh,
                cancel,
                policy,
                global_limiter,
                rate_limit_bps,
                expected_hash: parsed_hash,
                cursor_sink,
                progress_tx,
                master_key,
            })
            .await;
            let _ = tx.send(Command::Finished { id, outcome }).await;
        });
    }

    pub(crate) fn try_start_pending(&mut self) {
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
                } => self.spawn_job(
                    id,
                    Some(FreshSpec {
                        url,
                        staging_path,
                        destination_path,
                        segments,
                    }),
                    rate_limit_bps,
                    expected_hash,
                    waiters,
                ),
                PendingWork::Resume {
                    id,
                    rate_limit_bps,
                    expected_hash,
                    waiters,
                } => match self.view(id) {
                    Ok(view) if view.state == "Complete" => {
                        Self::resolve_waiters(waiters, Ok(view));
                    }
                    Ok(_) => self.spawn_job(id, None, rate_limit_bps, expected_hash, waiters),
                    Err(e) => Self::resolve_waiters(waiters, Err(e)),
                },
            }
        }
    }

    async fn prepare_fresh(&mut self, req: &AddSpec) -> Result<PendingWork, String> {
        parse_hash(&req.expected_hash)?;
        let download_id = self
            .store
            .allocate_download_id()
            .map_err(|e| e.to_string())?;
        let client = build_http1_client_with(
            self.retry_policy.proxy_url.as_deref(),
            self.retry_policy.ip_family,
        )
        .map_err(|e| e.to_string())?;
        let probe_headers: &[(String, String)] = if req.request_headers.is_empty() {
            &self.retry_policy.request_headers
        } else {
            &req.request_headers
        };
        let probed = probe_with(
            &client,
            &req.url,
            probe_headers,
            self.retry_policy.proxy_url.as_deref(),
            self.retry_policy.ip_family,
        )
        .await
        .map_err(|e| e.to_string())?;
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
        if !req.request_headers.is_empty() {
            let Some((key, key_id)) = self.master_key() else {
                return Err(
                    "per-download headers require a credential vault master key \
                     (unavailable on this host; fail-closed)"
                        .to_owned(),
                );
            };
            create_sealed_placeholder(
                &mut self.store,
                &key,
                key_id,
                download_id,
                &req.url,
                &req.expected_hash,
                &staging_path,
                &destination_path,
                &req.request_headers,
            )?;
            return Ok(PendingWork::Resume {
                id: download_id.0,
                rate_limit_bps: req.rate_limit_bps,
                expected_hash: req.expected_hash.clone(),
                waiters: vec![],
            });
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

    fn handle_finished(&mut self, id: u64, outcome: Result<DownloadOutcome, String>) {
        let Some(running) = self.running.remove(&id) else {
            return;
        };
        if self.remove_on_finish.remove(&id) {
            self.purge_job(id);
            Self::resolve_waiters(running.waiters, Err("download removed".to_owned()));
        } else {
            if matches!(outcome, Ok(DownloadOutcome::Completed(_))) {
                let _ = self.store.delete_download_headers(DownloadId(id));
            }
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

    pub(crate) async fn run(mut self, mut rx: mpsc::Receiver<Command>) {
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
                Command::Add { req, reply } => match self.prepare_fresh(&req).await {
                    Ok(mut work) => {
                        let id = work.id();
                        work.waiters_mut().push(reply);
                        self.pending.push_back(work);
                        self.try_start_pending();
                        self.emit_updated(id);
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                },
                Command::Queue { req, reply } => match self.prepare_fresh(&req).await {
                    Ok(work) => {
                        let id = work.id();
                        self.pending.push_back(work);
                        self.try_start_pending();
                        self.emit_updated(id);
                        let _ = reply.send(Ok(id));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                },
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
                    } else {
                        let waiters = self
                            .pending
                            .iter()
                            .position(|w| w.id() == id)
                            .and_then(|pos| self.pending.remove(pos))
                            .map(PendingWork::take_waiters)
                            .unwrap_or_default();
                        let result = self.pause_stored_job(id);
                        Self::resolve_waiters(waiters, result.clone());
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
                    } else {
                        if let Some(pos) = self.pending.iter().position(|w| w.id() == id) {
                            let work = self.pending.remove(pos).expect("position checked");
                            Self::resolve_waiters(
                                work.take_waiters(),
                                Err("download removed".to_owned()),
                            );
                        }
                        let view = self.view(id);
                        self.purge_job(id);
                        let _ = self.events_tx.send(ServiceEvent::JobRemoved { id });
                        let _ = reply.send(view);
                    }
                }
                Command::Capture {
                    url,
                    filename,
                    reply,
                } => self.handle_capture(url, filename, reply),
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
                    let _ = reply.send(());
                    let _ = self.shutdown_tx.send(true);
                    break;
                }
                Command::Finished { id, outcome } => self.handle_finished(id, outcome),
            }
        }
    }
}
