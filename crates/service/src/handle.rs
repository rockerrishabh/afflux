use crate::actor::{Actor, Command};
use crate::events::ServiceEvent;
use crate::policy::{AddSpec, RetryPolicy, ServiceError};
use crate::runner::reconcile;
use afflux_core::TokenBucket;
use afflux_ipc::{DataDirLock, IpcJobView};
use afflux_store::Store;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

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

    /// Starts the actor: reconciles the store, then auto-resumes incomplete jobs.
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
            vault: None,
        };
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
    /// backpressure; lifecycle transitions are reliable — resync via `list()` after lag).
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

    /// Queues a download and returns its id as soon as the job has been
    /// created and started, without waiting for completion. Probe and
    /// creation errors are returned to the caller (unlike `add`, whose
    /// waiter resolves only at completion); progress is observed via
    /// `list` / the event stream.
    pub async fn queue(&self, req: AddSpec) -> Result<u64, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(Command::Queue {
                req,
                reply: reply_tx,
            })
            .await
            .map_err(|_| "service actor stopped".to_owned())?;
        reply_rx
            .await
            .map_err(|_| "service actor dropped reply".to_owned())?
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

    /// Durably records a browser capture as a new download job and returns its view once persisted.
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
