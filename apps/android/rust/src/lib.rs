//! UniFFI Rust bridge exposing `afflux-core` to the Afflux Android app.
//!
//! Design notes (Chapter 6 device spike):
//! - The core engine stays completely free of Android/UniFFI dependencies;
//!   this crate is the only Android-aware layer.
//! - The exclusive `<data_dir>/afflux.lock` is taken by `afflux-core`'s
//!   `Database::open` for the engine's lifetime, so two engines can never
//!   open the same SQLite database.
//! - Engine events are forwarded from the engine's broadcast channel onto a
//!   dedicated non-Tokio OS thread (`afflux-cb`) through a bounded queue, so
//!   Kotlin callbacks run off-runtime and may safely call back into
//!   synchronous engine methods without nested `block_on` panics. Lag or
//!   queue overflow sets a resync flag; the callback thread then reconciles
//!   against the authoritative paginated download list instead of silently
//!   dropping terminal states.

use afflux_core::{
    AddDownloadOptions, AuthStore, CoreError, DownloadEngine, DownloadRecord, DownloadState,
    EngineConfig, EngineEvent, ErrorCode as CoreErrorCode, RefreshLinkRequest,
    UnavailableKeyProvider,
};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use tokio::sync::broadcast::error::RecvError;

uniffi::setup_scaffolding!();

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum AffluxError {
    #[error("io error: {msg}")]
    Io { msg: String },
    #[error("invalid request: {msg}")]
    InvalidRequest { msg: String },
    #[error("engine error: {msg}")]
    Engine { msg: String },
    #[error("another Afflux engine already owns this data directory")]
    LockHeld,
    #[error("TLS initialization failed: {msg}")]
    TlsInit { msg: String },
}

impl From<CoreError> for AffluxError {
    fn from(err: CoreError) -> Self {
        match err {
            CoreError::InvalidRequest(msg) => AffluxError::InvalidRequest { msg },
            CoreError::EngineLocked(_) => AffluxError::LockHeld,
            CoreError::NotFound(id) => AffluxError::Engine {
                msg: format!("download {id} not found"),
            },
            other => AffluxError::Engine {
                msg: other.to_string(),
            },
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct DownloadInfo {
    pub id: u64,
    pub url: String,
    pub host: String,
    pub filename: String,
    pub state: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub speed_bps: u64,
    pub error_code: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct DownloadPage {
    pub downloads: Vec<DownloadInfo>,
    pub next_cursor: Option<u64>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ProgressEvent {
    /// One of: added, progress, state_changed, completed, warning,
    /// resync_required, removed.
    pub kind: String,
    pub id: u64,
    pub state: String,
    pub host: String,
    pub filename: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub error_code: Option<String>,
    pub error: Option<String>,
}

#[uniffi::export(callback_interface)]
pub trait ProgressCallback: Send + Sync {
    fn on_event(&self, event: ProgressEvent);
}

fn state_str(state: DownloadState) -> String {
    match state {
        DownloadState::Queued => "queued",
        DownloadState::Probing => "probing",
        DownloadState::Downloading => "downloading",
        DownloadState::Paused => "paused",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Canceled => "canceled",
        DownloadState::RemoteChanged => "remote_changed",
    }
    .to_string()
}

fn error_code_str(code: CoreErrorCode) -> String {
    match code {
        CoreErrorCode::ExpiredLink => "expired_link",
        CoreErrorCode::DiskFull => "disk_full",
        CoreErrorCode::PermissionDenied => "permission_denied",
        CoreErrorCode::TlsError => "tls_error",
        CoreErrorCode::RemoteChanged => "remote_changed",
        CoreErrorCode::NetworkTimeout => "network_timeout",
        CoreErrorCode::NotFound => "not_found",
        CoreErrorCode::InvalidRequest => "invalid_request",
        CoreErrorCode::DatabaseError => "database_error",
        CoreErrorCode::SchemaTooNew => "schema_too_new",
        CoreErrorCode::EngineLocked => "engine_locked",
        CoreErrorCode::ChecksumMismatch => "checksum_mismatch",
        CoreErrorCode::DrmUnsupported => "drm_unsupported",
        CoreErrorCode::ExtractorUnavailable => "extractor_unavailable",
        CoreErrorCode::Internal => "internal",
    }
    .to_string()
}

impl From<&DownloadRecord> for DownloadInfo {
    fn from(rec: &DownloadRecord) -> Self {
        Self {
            id: rec.id,
            url: rec.sanitized_url.clone(),
            host: rec.host.clone(),
            filename: rec.filename.clone(),
            state: state_str(rec.state),
            total_bytes: rec.total_bytes,
            downloaded_bytes: rec.downloaded_bytes,
            speed_bps: 0,
            error_code: rec.error_code.map(error_code_str),
            error: rec.error_message.clone(),
        }
    }
}

fn event_from_engine(ev: &EngineEvent) -> ProgressEvent {
    let base = ProgressEvent {
        kind: String::new(),
        id: 0,
        state: String::new(),
        host: String::new(),
        filename: String::new(),
        downloaded_bytes: 0,
        total_bytes: None,
        speed_bps: 0,
        error_code: None,
        error: None,
    };
    match ev {
        EngineEvent::Added { id, host, filename } => ProgressEvent {
            kind: "added".into(),
            id: *id,
            state: "queued".into(),
            host: host.clone(),
            filename: filename.clone(),
            ..base
        },
        EngineEvent::Progress {
            id,
            state,
            downloaded_bytes,
            total_bytes,
            speed_bps,
        } => ProgressEvent {
            kind: "progress".into(),
            id: *id,
            state: state_str(*state),
            downloaded_bytes: *downloaded_bytes,
            total_bytes: *total_bytes,
            speed_bps: *speed_bps,
            ..base
        },
        EngineEvent::StateChanged {
            id,
            state,
            error_code,
            error,
        } => ProgressEvent {
            kind: "state_changed".into(),
            id: *id,
            state: state_str(*state),
            error_code: error_code.map(error_code_str),
            error: error.clone(),
            ..base
        },
        EngineEvent::Warning { id, message } => ProgressEvent {
            kind: "warning".into(),
            id: *id,
            error: Some(message.clone()),
            ..base
        },
        EngineEvent::Completed {
            id,
            total_bytes,
            final_path: _,
        } => ProgressEvent {
            kind: "completed".into(),
            id: *id,
            state: "completed".into(),
            total_bytes: Some(*total_bytes),
            downloaded_bytes: *total_bytes,
            ..base
        },
        EngineEvent::Removed { id } => ProgressEvent {
            kind: "removed".into(),
            id: *id,
            ..base
        },
    }
}

#[derive(uniffi::Object)]
pub struct AffluxEngine {
    engine: DownloadEngine,
    runtime: tokio::runtime::Runtime,
    cb_tx: Option<mpsc::SyncSender<(u64, ProgressEvent)>>,
    cb_thread: Option<std::thread::JoinHandle<()>>,
    event_task: Option<tokio::task::JoinHandle<()>>,
    callback: Arc<Mutex<Option<Box<dyn ProgressCallback>>>>,
    callback_generation: Arc<AtomicU64>,
    need_resync: Arc<AtomicBool>,
}

type LastSent = HashMap<u64, (String, u64, Option<u64>, u64, Option<String>)>;

#[uniffi::export]
impl AffluxEngine {
    #[uniffi::constructor]
    pub fn new(data_dir: String, download_dir: String) -> Result<Arc<Self>, AffluxError> {
        let data_dir = PathBuf::from(data_dir);
        let download_dir = PathBuf::from(download_dir);
        std::fs::create_dir_all(&data_dir).map_err(|e| AffluxError::Io { msg: e.to_string() })?;
        std::fs::create_dir_all(&download_dir)
            .map_err(|e| AffluxError::Io { msg: e.to_string() })?;

        // The exclusive afflux.lock is taken by afflux-core's Database::open
        // itself (held for the DB thread's lifetime), so no adapter-level
        // lock is needed -- taking one here would self-conflict.

        let config = EngineConfig::new(data_dir, download_dir);
        // Session-only (RAM) credentials for the spike: the Android Keystore
        // backed provider lands with the full Android app (Chapter 8).
        let engine = DownloadEngine::open_with_auth(
            config,
            AuthStore::from_provider(&UnavailableKeyProvider),
        )?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| AffluxError::Engine { msg: e.to_string() })?;

        // Propagate startup-resume failures: constructing an engine whose
        // persisted downloads were not scheduled must not look successful.
        runtime.block_on(engine.resume_pending_on_startup())?;

        let callback: Arc<Mutex<Option<Box<dyn ProgressCallback>>>> = Arc::new(Mutex::new(None));
        let callback_generation = Arc::new(AtomicU64::new(0));
        let need_resync = Arc::new(AtomicBool::new(false));
        let (cb_tx, cb_rx) = mpsc::sync_channel::<(u64, ProgressEvent)>(64);
        let seq_counter = Arc::new(AtomicU64::new(0));

        // Forwarder: engine broadcast -> bounded std channel -> cb thread.
        // Runs on the engine runtime; never calls Kotlin code directly.
        let mut event_rx = engine.subscribe();
        let fwd_tx = cb_tx.clone();
        let fwd_resync = need_resync.clone();
        let fwd_seq = seq_counter.clone();
        let engine_for_fwd = engine.clone();
        let event_task = runtime.spawn(async move {
            loop {
                match event_rx.recv().await {
                    Ok(ev) => {
                        let mut progress = event_from_engine(&ev);
                        // StateChanged carries no progress fields of its own;
                        // fill them from the DB record so clients don't render
                        // the zero defaults as authoritative progress.
                        if progress.kind == "state_changed"
                            && let Ok(Some(rec)) = engine_for_fwd.get(progress.id).await
                        {
                            progress.downloaded_bytes = rec.downloaded_bytes;
                            progress.total_bytes = rec.total_bytes;
                            progress.host = rec.host;
                            progress.filename = rec.filename;
                        }
                        let seq = fwd_seq.fetch_add(1, Ordering::SeqCst) + 1;
                        match fwd_tx.try_send((seq, progress)) {
                            Ok(()) => {}
                            Err(mpsc::TrySendError::Full(_)) => {
                                fwd_resync.store(true, Ordering::SeqCst);
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        fwd_resync.store(true, Ordering::SeqCst);
                    }
                    Err(RecvError::Closed) => break,
                }
            }
        });

        // Callback thread: the only thread that invokes Kotlin ProgressCallback.
        let cb_thread = {
            let callback = callback.clone();
            let callback_generation = callback_generation.clone();
            let seq_counter = seq_counter.clone();
            let need_resync = need_resync.clone();
            let engine_for_cb = engine.clone();
            let runtime_handle = runtime.handle().clone();
            std::thread::Builder::new()
                .name("afflux-cb".into())
                .spawn(move || {
                    let mut last_sent: LastSent = HashMap::new();
                    let mut seen_generation: u64 = 0;
                    let mut watermark: u64 = 0;
                    let mut watermark_end: u64 = 0;
                    while let Ok((seq, event)) = cb_rx.recv() {
                        // A replacement callback gets a fresh snapshot: drop
                        // dedupe history from the previous callback.
                        let generation = callback_generation.load(Ordering::SeqCst);
                        if generation != seen_generation {
                            seen_generation = generation;
                            last_sent.clear();
                        }
                        if need_resync.swap(false, Ordering::SeqCst) {
                            // Watermark BEFORE the snapshot fetch: events with
                            // seq <= this are superseded by the authoritative
                            // list; events arriving during the fetch keep
                            // seq > watermark and are delivered afterwards.
                            let pre_reconcile_seq = seq_counter.load(Ordering::SeqCst);
                            let reconciled = reconcile_engine(
                                &engine_for_cb,
                                &runtime_handle,
                                &callback,
                                &callback_generation,
                                seen_generation,
                                &mut last_sent,
                            );
                            if reconciled {
                                watermark = pre_reconcile_seq;
                                watermark_end = seq_counter.load(Ordering::SeqCst);
                            } else {
                                // Snapshot failed: do NOT advance the watermark
                                // (queued updates are not superseded by anything)
                                // and retry on the next event.
                                need_resync.store(true, Ordering::SeqCst);
                            }
                            continue;
                        }
                        if seq <= watermark {
                            continue;
                        }
                        // A download inserted during reconciliation is reported
                        // by both the snapshot and its queued "added" event:
                        // deliver only the first.
                        if event.kind == "added" && last_sent.contains_key(&event.id) {
                            continue;
                        }
                        // Non-terminal events (and duplicate completed events)
                        // that were already queued when a snapshot landed must
                        // not regress or double-report a terminal state the
                        // snapshot just delivered.
                        if seq <= watermark_end
                            && last_sent.get(&event.id).is_some_and(|prev| {
                                matches!(
                                    prev.0.as_str(),
                                    "completed" | "canceled" | "failed" | "remote_changed"
                                )
                            })
                        {
                            continue;
                        }
                        if is_duplicate_event(&last_sent, &event) {
                            continue;
                        }
                        // Progress that regresses below the last delivered
                        // offset is stale and dropped. (Terminal-state
                        // suppression is deliberately NOT blanket: a legit
                        // retry after `failed` must be able to leave the
                        // terminal state; pre-resync stale events are handled
                        // by the seq watermark above instead.)
                        if event.kind == "progress"
                            && let Some(prev) = last_sent.get(&event.id)
                            && event.downloaded_bytes < prev.1
                        {
                            continue;
                        }
                        last_sent.insert(
                            event.id,
                            (
                                event.state.clone(),
                                event.downloaded_bytes,
                                event.total_bytes,
                                event.speed_bps,
                                event.error_code.clone(),
                            ),
                        );
                        deliver_callback(&callback, &callback_generation, seen_generation, event);
                    }
                })
                .map_err(|e| AffluxError::Io { msg: e.to_string() })?
        };

        Ok(Arc::new(Self {
            engine,
            runtime,
            cb_tx: Some(cb_tx),
            cb_thread: Some(cb_thread),
            event_task: Some(event_task),
            callback,
            callback_generation,
            need_resync,
        }))
    }

    pub fn set_callback(&self, callback: Box<dyn ProgressCallback>) {
        if let Ok(mut guard) = self.callback.lock() {
            *guard = Some(callback);
        }
        self.callback_generation.fetch_add(1, Ordering::SeqCst);
        self.need_resync.store(true, Ordering::SeqCst);
        if let Some(tx) = &self.cb_tx {
            let _ = tx.try_send((
                0,
                ProgressEvent {
                    kind: "resync_required".into(),
                    id: 0,
                    state: String::new(),
                    host: String::new(),
                    filename: String::new(),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed_bps: 0,
                    error_code: None,
                    error: None,
                },
            ));
        }
    }

    pub fn clear_callback(&self) {
        if let Ok(mut guard) = self.callback.lock() {
            *guard = None;
        }
        self.callback_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub fn add_download(
        &self,
        url: String,
        filename: Option<String>,
        cookies: Option<String>,
        referer: Option<String>,
        user_agent: Option<String>,
    ) -> Result<u64, AffluxError> {
        let mut opts = AddDownloadOptions::simple(url);
        opts.filename = filename;
        opts.cookies = cookies;
        opts.referer = referer;
        opts.user_agent = user_agent;
        Ok(self.runtime.block_on(self.engine.add_download(opts))?)
    }

    pub fn get_download(&self, id: u64) -> Result<Option<DownloadInfo>, AffluxError> {
        Ok(self
            .runtime
            .block_on(self.engine.get(id))?
            .as_ref()
            .map(DownloadInfo::from))
    }

    pub fn list_downloads(
        &self,
        cursor: Option<u64>,
        limit: u32,
    ) -> Result<DownloadPage, AffluxError> {
        let (rows, next_cursor) =
            self.runtime
                .block_on(self.engine.list(cursor, limit.clamp(1, 200), None))?;
        Ok(DownloadPage {
            downloads: rows.iter().map(DownloadInfo::from).collect(),
            next_cursor,
        })
    }

    pub fn pause(&self, id: u64) -> Result<(), AffluxError> {
        Ok(self.runtime.block_on(self.engine.pause(id))?)
    }

    pub fn resume(&self, id: u64) -> Result<(), AffluxError> {
        Ok(self.runtime.block_on(self.engine.resume(id))?)
    }

    pub fn cancel(&self, id: u64) -> Result<(), AffluxError> {
        Ok(self.runtime.block_on(self.engine.cancel(id))?)
    }

    pub fn refresh_link(
        &self,
        id: u64,
        url: String,
        cookies: Option<String>,
        referer: Option<String>,
        user_agent: Option<String>,
    ) -> Result<(), AffluxError> {
        Ok(self
            .runtime
            .block_on(self.engine.refresh_link(RefreshLinkRequest {
                id,
                url,
                headers: BTreeMap::new(),
                cookies,
                referer,
                user_agent,
            }))?)
    }

    pub fn is_session_only_auth(&self) -> bool {
        self.engine.is_session_only_auth()
    }
}

/// Returns `true` when `event` duplicates the most recently delivered event
/// for the same download (covering `progress`, `state_changed`, and
/// `completed` so a live completion after a reconcile snapshot is not
/// delivered twice).
fn is_duplicate_event(last_sent: &LastSent, event: &ProgressEvent) -> bool {
    let Some(prev) = last_sent.get(&event.id) else {
        return false;
    };
    if event.kind == "completed" {
        return prev.0 == "completed"
            && prev.1 == event.downloaded_bytes
            && prev.2 == event.total_bytes;
    }
    if event.kind == "progress" || event.kind == "state_changed" {
        return prev.0 == event.state
            && prev.1 == event.downloaded_bytes
            && prev.2 == event.total_bytes
            && prev.3 == event.speed_bps
            && prev.4 == event.error_code;
    }
    false
}

/// Invokes the callback WITHOUT holding the callback mutex: the Box is taken
/// out of the slot ONLY when `generation` still matches the live counter
/// (checked under the lock before taking), then restored only if the
/// generation is still current and the slot is still empty. A callback that
/// re-enters `set_callback` therefore cannot deadlock on the non-reentrant
/// mutex, and a stale delivery can never take and drop a replacement listener.
fn deliver_callback(
    callback: &Arc<Mutex<Option<Box<dyn ProgressCallback>>>>,
    generation_counter: &AtomicU64,
    generation: u64,
    event: ProgressEvent,
) {
    let taken = callback.lock().ok().and_then(|mut guard| {
        if generation_counter.load(Ordering::SeqCst) != generation {
            return None;
        }
        guard.take()
    });
    if let Some(cb) = taken {
        cb.on_event(event);
        if generation_counter.load(Ordering::SeqCst) == generation
            && let Ok(mut guard) = callback.lock()
            && guard.is_none()
        {
            *guard = Some(cb);
        }
    }
}

fn reconcile_engine(
    engine: &DownloadEngine,
    runtime: &tokio::runtime::Handle,
    callback: &Arc<Mutex<Option<Box<dyn ProgressCallback>>>>,
    generation_counter: &AtomicU64,
    generation: u64,
    last_sent: &mut LastSent,
) -> bool {
    let mut cursor: Option<u64> = None;
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    let pagination_complete: bool;
    loop {
        let page = runtime.block_on(async { engine.list(cursor, 200, None).await });
        let Ok((rows, next_cursor)) = page else {
            return false;
        };
        for rec in &rows {
            if generation_counter.load(Ordering::SeqCst) != generation {
                // A newer callback superseded this reconcile pass; stop immediately
                // so the next loop reconciles cleanly for the replacement listener.
                return false;
            }
            seen.insert(rec.id);
            let key = (
                state_str(rec.state),
                rec.downloaded_bytes,
                rec.total_bytes,
                0u64,
                rec.error_code.map(error_code_str),
            );
            let is_new = !last_sent.contains_key(&rec.id);
            if last_sent.get(&rec.id) == Some(&key) {
                continue;
            }
            last_sent.insert(rec.id, key);
            let event = ProgressEvent {
                // Persisted state wins over novelty: a terminal record first
                // seen here (e.g. recovered after restart) is reported as
                // completed, not as a fresh "added".
                kind: if rec.state == DownloadState::Completed {
                    "completed".into()
                } else if matches!(
                    rec.state,
                    DownloadState::Failed | DownloadState::Canceled | DownloadState::RemoteChanged
                ) {
                    // Terminal records first seen during reconciliation are
                    // state changes, not fresh additions.
                    "state_changed".into()
                } else if is_new {
                    "added".into()
                } else {
                    "state_changed".into()
                },
                id: rec.id,
                state: state_str(rec.state),
                host: rec.host.clone(),
                filename: rec.filename.clone(),
                downloaded_bytes: rec.downloaded_bytes,
                total_bytes: rec.total_bytes,
                speed_bps: 0,
                error_code: rec.error_code.map(error_code_str),
                error: rec.error_message.clone(),
            };
            deliver_callback(callback, generation_counter, generation, event);
        }
        match next_cursor {
            Some(next) => cursor = Some(next),
            None => {
                pagination_complete = true;
                break;
            }
        }
    }
    // Rows that vanished from the authoritative list. Only when pagination
    // ran to completion: a truncated scan must not fabricate removals.
    if !pagination_complete {
        return false;
    }
    let removed: Vec<u64> = last_sent
        .keys()
        .filter(|id| !seen.contains(id))
        .copied()
        .collect();
    for id in removed {
        if generation_counter.load(Ordering::SeqCst) != generation {
            return false;
        }
        last_sent.remove(&id);
        deliver_callback(
            callback,
            generation_counter,
            generation,
            ProgressEvent {
                kind: "removed".into(),
                id,
                state: "canceled".into(),
                host: String::new(),
                filename: String::new(),
                downloaded_bytes: 0,
                total_bytes: None,
                speed_bps: 0,
                error_code: None,
                error: None,
            },
        );
    }
    true
}

impl Drop for AffluxEngine {
    fn drop(&mut self) {
        if let Some(task) = self.event_task.take() {
            task.abort();
        }
        drop(self.cb_tx.take());
        if let Some(thread) = self.cb_thread.take() {
            // Bounded join: a callback stuck in client code must not block
            // engine shutdown forever. On timeout the thread is detached
            // (it exits once the callback returns and the channel is gone).
            let (done_tx, done_rx) = mpsc::channel::<()>();
            std::thread::spawn(move || {
                let _ = thread.join();
                let _ = done_tx.send(());
            });
            let _ = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        }
        let engine = self.engine.clone();
        self.runtime.block_on(async move {
            engine.shutdown().await;
        });
    }
}

/// Android TLS bootstrap. The Kotlin side (`AffluxTls.initNative(context)`)
/// calls this JNI entry before any HTTPS download so the platform verifier
/// is registered with rustls.
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_afflux_android_AffluxTls_nativeInit(
    mut env: jni::EnvUnowned,
    _class: jni::objects::JClass,
    context: jni::objects::JObject,
) {
    // SAFETY: env/context are provided by the JVM for this call; with_env
    // upgrades the unowned env to a full Env for the verifier init. Failures
    // surface as a Java RuntimeException via the error policy.
    let outcome = env.with_env(|e| rustls_platform_verifier::android::init_with_env(e, context));
    let _ = outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>();
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingCallback {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl ProgressCallback for RecordingCallback {
        fn on_event(&self, event: ProgressEvent) {
            if let Ok(mut guard) = self.events.lock() {
                guard.push(event.kind);
            }
        }
    }

    #[test]
    fn stale_generation_does_not_take_or_drop_replacement_callback() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let slot: Arc<Mutex<Option<Box<dyn ProgressCallback>>>> =
            Arc::new(Mutex::new(Some(Box::new(RecordingCallback {
                events: events.clone(),
            }))));
        let gen_counter = AtomicU64::new(2);
        let ev = ProgressEvent {
            kind: "progress".into(),
            id: 1,
            state: "downloading".into(),
            host: String::new(),
            filename: String::new(),
            downloaded_bytes: 10,
            total_bytes: Some(100),
            speed_bps: 0,
            error_code: None,
            error: None,
        };

        // Call with stale generation 1: must NOT invoke or remove the gen-2 callback.
        deliver_callback(&slot, &gen_counter, 1, ev.clone());
        assert!(events.lock().unwrap().is_empty());
        assert!(slot.lock().unwrap().is_some());

        // Call with matching generation 2: invokes and restores callback.
        deliver_callback(&slot, &gen_counter, 2, ev);
        assert_eq!(*events.lock().unwrap(), vec!["progress".to_string()]);
        assert!(slot.lock().unwrap().is_some());
    }

    #[test]
    fn duplicate_completed_event_is_suppressed() {
        let mut last_sent: LastSent = HashMap::new();
        last_sent.insert(7, ("completed".into(), 1024, Some(1024), 0, None));
        let dup = ProgressEvent {
            kind: "completed".into(),
            id: 7,
            state: "completed".into(),
            host: String::new(),
            filename: String::new(),
            downloaded_bytes: 1024,
            total_bytes: Some(1024),
            speed_bps: 0,
            error_code: None,
            error: None,
        };
        assert!(is_duplicate_event(&last_sent, &dup));

        // A legitimate retry leaving `failed` is never suppressed.
        last_sent.insert(
            8,
            (
                "failed".into(),
                512,
                Some(1024),
                0,
                Some("expired_link".into()),
            ),
        );
        let retry = ProgressEvent {
            kind: "state_changed".into(),
            id: 8,
            state: "queued".into(),
            host: String::new(),
            filename: String::new(),
            downloaded_bytes: 512,
            total_bytes: Some(1024),
            speed_bps: 0,
            error_code: None,
            error: None,
        };
        assert!(!is_duplicate_event(&last_sent, &retry));
    }
}
