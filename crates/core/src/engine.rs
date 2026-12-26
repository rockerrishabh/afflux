use crate::auth::{AuthBlob, AuthStore};
use crate::checksum::{ExpectedChecksum, verify_file_checksum};
use crate::db::{
    Database, DbDurability, DownloadRecord, DownloadState, NewDownloadRow, ProbeMetadataUpdate,
    RefreshValidatorsUpdate,
};
use crate::error::{CoreError, ErrorCode};
use crate::http_parse::{
    ConflictMode, ContentRange, category_for_filename, filename_from_url,
    parse_content_disposition, parse_content_range, parse_etag, parse_retry_after,
    resolve_safe_output_path, sanitize_filename, select_if_range,
};
use crate::limiter::SpeedLimiter;
use crate::post_action::PostAction;
use crate::redact::{redact_url_for_log, sanitize_url_for_storage};
use crate::scheduler::{DEFAULT_MAX_PER_HOST, SlotScheduler};
use crate::segments::{
    DEFAULT_MIN_SEGMENT_SIZE, IN_SESSION_OVERLAP_BYTES, REFRESH_OVERLAP_BYTES, SegmentRecord,
    all_segments_complete, overlap_range, plan_initial_segments, steal_work, total_downloaded,
};
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, DATE, ETAG, HeaderMap,
    HeaderName, HeaderValue, IF_RANGE, LAST_MODIFIED, RANGE, REFERER, RETRY_AFTER, USER_AGENT,
};
use reqwest::{Client, Proxy, Response, StatusCode};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast, watch};
use url::{Origin, Url};

const MAX_REDIRECTS: usize = 10;
const MAX_RETRIES: u32 = 4;
const CHECKPOINT_INTERVAL: Duration = Duration::from_secs(1);
const CHECKPOINT_BYTES: u64 = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub default_output_dir: PathBuf,
    pub max_concurrent: usize,
    pub max_per_host: usize,
    pub default_connections: u8,
    pub min_segment_size: u64,
    pub global_speed_limit_bps: u64,
    pub proxy_url: Option<String>,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub durability: DbDurability,
    pub default_user_agent: String,
}

impl EngineConfig {
    pub fn new(data_dir: PathBuf, default_output_dir: PathBuf) -> Self {
        Self {
            data_dir,
            default_output_dir,
            max_concurrent: 3,
            max_per_host: DEFAULT_MAX_PER_HOST,
            default_connections: 4,
            min_segment_size: DEFAULT_MIN_SEGMENT_SIZE,
            global_speed_limit_bps: 0,
            proxy_url: None,
            connect_timeout: Duration::from_secs(20),
            read_timeout: Duration::from_secs(30),
            durability: DbDurability::Normal,
            default_user_agent: "Afflux/0.1".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AddDownloadOptions {
    pub url: String,
    pub output_dir: Option<PathBuf>,
    pub filename: Option<String>,
    pub connections: Option<u8>,
    pub conflict_mode: ConflictMode,
    pub priority: i32,
    pub category: Option<String>,
    pub expected_checksum: Option<ExpectedChecksum>,
    pub speed_limit_bps: u64,
    pub queue_id: u64,
    pub post_action: Option<PostAction>,
    pub headers: BTreeMap<String, String>,
    pub cookies: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
}

impl AddDownloadOptions {
    pub fn simple(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            output_dir: None,
            filename: None,
            connections: None,
            conflict_mode: ConflictMode::AutoRename,
            priority: 0,
            category: None,
            expected_checksum: None,
            speed_limit_bps: 0,
            queue_id: 1,
            post_action: None,
            headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RefreshLinkRequest {
    pub id: u64,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub cookies: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    Added {
        id: u64,
        host: String,
        filename: String,
    },
    Progress {
        id: u64,
        state: DownloadState,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: u64,
    },
    StateChanged {
        id: u64,
        state: DownloadState,
        error_code: Option<ErrorCode>,
        error: Option<String>,
    },
    Warning {
        id: u64,
        message: String,
    },
    Completed {
        id: u64,
        total_bytes: u64,
        final_path: String,
    },
    Removed {
        id: u64,
    },
}

#[derive(Debug, Clone)]
struct ProbeInfo {
    effective_url: Url,
    total_bytes: Option<u64>,
    supports_range: bool,
    etag: Option<String>,
    last_modified: Option<String>,
    server_date: Option<String>,
    suggested_filename: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlSignal {
    Run,
    Pause,
    Cancel,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptivePauseOutcome {
    Paused,
    Canceled,
    ResumePending,
}

#[derive(Debug)]
pub enum AdaptiveResumeStart {
    Started(Box<DownloadRecord>, watch::Receiver<ControlSignal>),
    /// The existing worker is still pausing; it will relaunch on pause completion.
    Deferred,
    NotEligible,
}

#[derive(Clone)]
pub struct DownloadEngine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    config: EngineConfig,
    db: Database,
    auth: AuthStore,
    client: Client,
    global_limiter: SpeedLimiter,
    queue_limiters: StdMutex<HashMap<u64, SpeedLimiter>>,
    queue_base_limits: StdMutex<HashMap<u64, u64>>,
    scheduler: SlotScheduler,
    events: broadcast::Sender<EngineEvent>,
    active: Mutex<HashMap<u64, watch::Sender<ControlSignal>>>,
    /// Tracks downloads where `resume` was requested while a previous task was still exiting.
    resume_requested: StdMutex<HashSet<u64>>,
}

impl DownloadEngine {
    pub fn open(config: EngineConfig) -> Result<Self, CoreError> {
        Self::open_with_auth(config, AuthStore::from_os_keyring())
    }

    pub fn open_with_auth(config: EngineConfig, auth: AuthStore) -> Result<Self, CoreError> {
        let db = Database::open(&config.data_dir, config.durability)?;
        let client = build_http_client(&config)?;
        let global_limiter = SpeedLimiter::new(config.global_speed_limit_bps);
        let scheduler =
            SlotScheduler::new(config.max_concurrent.max(1), config.max_per_host.max(1));
        let (events, _) = broadcast::channel(512);

        Ok(Self {
            inner: Arc::new(EngineInner {
                config,
                db,
                auth,
                client,
                global_limiter,
                queue_limiters: StdMutex::new(HashMap::new()),
                queue_base_limits: StdMutex::new(HashMap::new()),
                scheduler,
                events,
                active: Mutex::new(HashMap::new()),
                resume_requested: StdMutex::new(HashSet::new()),
            }),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.inner.events.subscribe()
    }

    pub fn is_session_only_auth(&self) -> bool {
        self.inner.auth.is_session_only()
    }

    pub fn is_key_corrupt(&self) -> bool {
        self.inner.auth.is_key_corrupt()
    }

    pub fn session_only_notice(&self) -> Option<&str> {
        self.inner.auth.session_only_notice()
    }

    pub fn set_global_speed_limit(&self, bytes_per_sec: u64) {
        self.inner.global_limiter.set_limit(bytes_per_sec);
    }

    /// Returns a handle to the shared global speed limiter (also used by media downloads).
    pub fn global_limiter(&self) -> SpeedLimiter {
        self.inner.global_limiter.clone()
    }

    pub fn db(&self) -> &Database {
        &self.inner.db
    }

    /// Returns the shared priority-aware concurrency scheduler so HTTP and adaptive jobs
    /// honor a single global, per-host, and per-queue concurrency budget.
    pub fn scheduler(&self) -> SlotScheduler {
        self.inner.scheduler.clone()
    }

    /// Refreshes per-queue concurrency, enabled state, and speed limits from SQLite.
    pub async fn sync_queues(&self) -> Result<(), CoreError> {
        let queues = self.inner.db.list_queues().await?;
        for q in queues {
            self.inner
                .scheduler
                .set_queue_limit(q.id, q.max_concurrent as usize, q.enabled);
            if let Ok(mut base) = self.inner.queue_base_limits.lock() {
                base.insert(q.id, q.speed_limit_bps);
            }
            self.set_queue_speed_limit(q.id, q.speed_limit_bps);
        }
        Ok(())
    }

    /// Returns the base (non-scheduled) speed limit stored for `queue_id`.
    pub fn queue_base_speed_limit(&self, queue_id: u64) -> u64 {
        self.inner
            .queue_base_limits
            .lock()
            .ok()
            .and_then(|m| m.get(&queue_id).copied())
            .unwrap_or(0)
    }

    /// Updates the live shared speed limiter for `queue_id`.
    pub fn set_queue_speed_limit(&self, queue_id: u64, bytes_per_sec: u64) {
        if let Ok(mut map) = self.inner.queue_limiters.lock() {
            map.entry(queue_id)
                .or_insert_with(|| SpeedLimiter::new(bytes_per_sec))
                .set_limit(bytes_per_sec);
        }
    }

    fn queue_limiter(&self, queue_id: u64) -> SpeedLimiter {
        if let Ok(mut map) = self.inner.queue_limiters.lock() {
            return map
                .entry(queue_id)
                .or_insert_with(|| SpeedLimiter::new(0))
                .clone();
        }
        SpeedLimiter::new(0)
    }

    /// Moves a download record to another queue and immediately unblocks waiting slots.
    pub async fn move_to_queue(&self, id: u64, queue_id: u64) -> Result<(), CoreError> {
        self.inner.db.set_download_queue(id, queue_id).await?;
        let _ = self.sync_queues().await;
        self.inner.scheduler.requeue(id, queue_id);
        Ok(())
    }

    /// Pauses all queued/probing/downloading items belonging to a queue.
    pub async fn pause_queue(&self, queue_id: u64) -> Result<u64, CoreError> {
        let ids = self
            .inner
            .db
            .list_queue_download_ids(
                queue_id,
                vec![
                    DownloadState::Queued,
                    DownloadState::Probing,
                    DownloadState::Downloading,
                ],
            )
            .await?;
        let mut count = 0u64;
        for id in ids {
            if self.pause(id).await.is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }

    /// Resumes all paused items belonging to a queue (if the queue is enabled).
    pub async fn resume_queue(&self, queue_id: u64) -> Result<u64, CoreError> {
        let ids = self
            .inner
            .db
            .list_queue_download_ids(queue_id, vec![DownloadState::Paused])
            .await?;
        let mut count = 0u64;
        for id in ids {
            if self.resume(id).await.is_ok() {
                count += 1;
            }
        }
        Ok(count)
    }

    pub async fn get(&self, id: u64) -> Result<Option<DownloadRecord>, CoreError> {
        self.inner.db.get_download(id).await
    }

    pub async fn list(
        &self,
        cursor: Option<u64>,
        limit: u32,
        filter: Option<DownloadState>,
    ) -> Result<(Vec<DownloadRecord>, Option<u64>), CoreError> {
        self.inner.db.list_downloads(cursor, limit, filter).await
    }

    pub async fn list_filtered(
        &self,
        cursor: Option<u64>,
        limit: u32,
        filter: Option<DownloadState>,
        category: Option<String>,
        queue_id: Option<u64>,
        search: Option<String>,
    ) -> Result<(Vec<DownloadRecord>, Option<u64>), CoreError> {
        self.inner
            .db
            .list_downloads_filtered(cursor, limit, filter, category, queue_id, search)
            .await
    }

    /// Removes a non-active download record from SQLite. When `delete_file` is true,
    /// deletes the downloaded file only if it is a regular non-symlink strictly inside `output_dir`.
    pub async fn remove_download(&self, id: u64, delete_file: bool) -> Result<(), CoreError> {
        // Hold `active` across lookup, state check, file deletion, and DB delete so a
        // concurrent `resume` cannot start working on a record being removed.
        let active = self.inner.active.lock().await;
        if active.contains_key(&id) {
            return Err(CoreError::InvalidRequest(
                "cannot remove an active download; pause or cancel it first".into(),
            ));
        }
        let rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        if matches!(
            rec.state,
            DownloadState::Queued | DownloadState::Probing | DownloadState::Downloading
        ) {
            return Err(CoreError::InvalidRequest(
                "cannot remove a queued or active download; pause or cancel it first".into(),
            ));
        }
        if let Some(ref part) = rec.part_path {
            cleanup_recovery_files(Path::new(part));
            let _ = std::fs::remove_file(part);
        }
        if delete_file && let Some(ref final_p) = rec.final_path {
            safe_unlink_in_dir(Path::new(&rec.output_dir), Path::new(final_p))?;
        }
        if rec.source_kind == "adaptive" {
            let stage = Path::new(&rec.output_dir).join(format!(".afflux-stage-{id}"));
            let _ = std::fs::remove_dir_all(stage);
        }
        self.inner.auth.evict(id);
        let _ = self.inner.db.delete_download(id).await?;
        drop(active);
        let _ = self.inner.events.send(EngineEvent::Removed { id });
        Ok(())
    }

    /// Adds a new download and immediately schedules it on the engine runtime.
    pub async fn add_download(&self, opts: AddDownloadOptions) -> Result<u64, CoreError> {
        let parsed = Url::parse(opts.url.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid download URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::InvalidRequest(
                "only http:// and https:// URLs are supported by the HTTP engine".into(),
            ));
        }

        let host = parsed.host_str().unwrap_or("").to_string();
        let clean_url = sanitize_url_for_storage(opts.url.trim());
        let explicit_filename = opts.filename.as_deref().and_then(sanitize_filename);
        let filename_locked = explicit_filename.is_some();
        let initial_filename = explicit_filename
            .or_else(|| filename_from_url(&parsed))
            .unwrap_or_else(|| "download".into());
        let categories = self.inner.db.list_categories().await.unwrap_or_default();
        let file_ext = initial_filename
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase());
        let matched_cat = if let Some(ref explicit_cat) = opts.category {
            categories
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(explicit_cat.trim()))
        } else if let Some(ref ext) = file_ext {
            categories.iter().find(|c| {
                c.extensions
                    .split(',')
                    .any(|e| e.trim().eq_ignore_ascii_case(ext))
            })
        } else {
            None
        };
        let output_dir = opts
            .output_dir
            .or_else(|| {
                matched_cat
                    .and_then(|c| c.output_dir.as_deref())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| self.inner.config.default_output_dir.clone());
        let category = opts
            .category
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 64)
            .map(str::to_string)
            .or_else(|| matched_cat.map(|c| c.name.clone()))
            .unwrap_or_else(|| category_for_filename(&initial_filename).to_string());
        let connections = opts
            .connections
            .unwrap_or(self.inner.config.default_connections)
            .clamp(1, 16);

        if let Some(ref action) = opts.post_action {
            action.validate()?;
        }
        let queue_id = if opts.queue_id > 1 {
            opts.queue_id
        } else {
            matched_cat.and_then(|c| c.queue_id).unwrap_or(1).max(1)
        };
        if queue_id != 1 {
            let queues = self.inner.db.list_queues().await?;
            if !queues.iter().any(|q| q.id == queue_id) {
                return Err(CoreError::InvalidRequest(format!(
                    "queue {queue_id} does not exist"
                )));
            }
        }

        let dup = self
            .inner
            .db
            .find_duplicate_by_url(clean_url.clone())
            .await?;

        let blob = AuthBlob {
            url: parsed.to_string(),
            headers: opts.headers,
            cookies: opts.cookies,
            referer: opts.referer,
            user_agent: opts.user_agent,
            adaptive: None,
        };
        let has_auth_data = blob.has_sensitive_data();

        let id = self
            .inner
            .db
            .insert_download(NewDownloadRow {
                sanitized_url: clean_url,
                host: host.clone(),
                filename: initial_filename.clone(),
                filename_locked,
                output_dir: output_dir.to_string_lossy().into_owned(),
                category,
                conflict_mode: opts.conflict_mode,
                connections,
                priority: opts.priority,
                expected_checksum: opts.expected_checksum,
                speed_limit_bps: opts.speed_limit_bps,
                has_auth_data,
                source_kind: "http".into(),
                queue_id,
                post_action: opts.post_action,
            })
            .await?;

        let encrypted = self
            .inner
            .auth
            .protect(id, &blob)
            .map_err(CoreError::Internal)?;
        self.inner.db.set_auth_blob(id, encrypted).await?;

        let _ = self.inner.events.send(EngineEvent::Added {
            id,
            host,
            filename: initial_filename,
        });
        if let Some(existing) = dup {
            let _ = self.inner.events.send(EngineEvent::Warning {
                id,
                message: format!(
                    "Duplicate URL of download #{} ({})",
                    existing.id,
                    existing.state.as_str()
                ),
            });
        }

        self.spawn_download_task(id, false);
        Ok(id)
    }

    /// Immediately registers a tracked `Probing` ("Extracting…") job for async browser
    /// media extraction so the popup returns in milliseconds and tracks the **same `#id`**
    /// through `Probing → Downloading → Completed` (or `Failed` / `Canceled`).
    pub async fn register_extracting_job(
        &self,
        source_url: &str,
        output_dir: &Path,
    ) -> Result<(u64, watch::Receiver<ControlSignal>), CoreError> {
        let parsed = Url::parse(source_url.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid media source URL".into()))?;
        let host = parsed.host_str().unwrap_or("unknown").to_string();
        let clean_url = sanitize_url_for_storage(source_url);
        let placeholder = "Extracting media…".to_string();

        let mut active = self.inner.active.lock().await;
        let id = self
            .inner
            .db
            .insert_download(NewDownloadRow {
                sanitized_url: clean_url,
                host: host.clone(),
                filename: placeholder.clone(),
                filename_locked: false,
                output_dir: output_dir.to_string_lossy().into_owned(),
                category: "Video".into(),
                conflict_mode: ConflictMode::AutoRename,
                connections: 1,
                priority: 0,
                expected_checksum: None,
                speed_limit_bps: 0,
                has_auth_data: false,
                source_kind: "adaptive".into(),
                queue_id: 1,
                post_action: None,
            })
            .await?;

        self.inner
            .db
            .set_state(id, DownloadState::Probing, None, None)
            .await?;
        let (tx, rx) = watch::channel(ControlSignal::Run);
        active.insert(id, tx);
        drop(active);

        let _ = self.inner.events.send(EngineEvent::Added {
            id,
            host,
            filename: placeholder,
        });
        self.emit_state(id, DownloadState::Probing, None, None);
        Ok((id, rx))
    }

    /// Transitions an async `"Extracting…"` job **in place** once metadata resolves.
    pub async fn transition_extracting_to_downloading(
        &self,
        id: u64,
        filename: &str,
        audio_only: bool,
    ) -> Result<(), CoreError> {
        let safe_name = sanitize_filename(filename).unwrap_or_else(|| {
            if audio_only {
                "afflux-media.m4a".into()
            } else {
                "afflux-media.mp4".into()
            }
        });
        let category = if audio_only { "Audio" } else { "Video" }.to_string();
        self.inner
            .db
            .update_filename_and_category(id, safe_name, category)
            .await?;
        self.inner
            .db
            .set_state(id, DownloadState::Downloading, None, None)
            .await?;
        self.emit_state(id, DownloadState::Downloading, None, None);
        Ok(())
    }

    /// Converts an async `"Extracting…"` `Probing` job **in place** into a normal
    /// resumable HTTP download (preserving `#id` and avoiding any `ffmpeg` requirement
    /// for progressive muxed or direct audio tracks).
    #[allow(clippy::too_many_arguments)]
    pub async fn promote_extracting_to_http(
        &self,
        id: u64,
        track_url: &str,
        filename: &str,
        audio_only: bool,
        headers: BTreeMap<String, String>,
        cookies: Option<String>,
        referer: Option<String>,
        user_agent: Option<String>,
    ) -> Result<(), CoreError> {
        let parsed = Url::parse(track_url.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid media track URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::InvalidRequest(
                "only http:// and https:// URLs are supported".into(),
            ));
        }
        let host = parsed.host_str().unwrap_or("unknown").to_string();
        let clean_url = sanitize_url_for_storage(parsed.as_str());
        let safe_name = sanitize_filename(filename).unwrap_or_else(|| {
            if audio_only {
                "afflux-media.m4a".into()
            } else {
                "afflux-media.mp4".into()
            }
        });
        let category = if audio_only { "Audio" } else { "Video" }.to_string();
        let blob = AuthBlob {
            url: parsed.to_string(),
            headers,
            cookies,
            referer,
            user_agent,
            adaptive: None,
        };
        let has_auth_data = blob.has_sensitive_data();
        let encrypted = self
            .inner
            .auth
            .protect(id, &blob)
            .map_err(CoreError::Internal)?;

        // Release the placeholder extractor registration so `spawn_download_task` owns the slot.
        self.inner.active.lock().await.remove(&id);
        self.inner
            .db
            .promote_to_http(
                id,
                clean_url,
                host,
                safe_name,
                category,
                has_auth_data,
                encrypted,
            )
            .await?;
        self.emit_state(id, DownloadState::Queued, None, None);
        self.spawn_download_task(id, false);
        Ok(())
    }

    /// Registers a tracked adaptive HLS/DASH mux job in SQLite and `active` so
    /// Desktop/CLI see live progress and can cancel it cleanly.
    pub async fn register_adaptive_job(
        &self,
        source_url: &str,
        filename: &str,
        output_dir: &Path,
        audio_only: bool,
    ) -> Result<(u64, watch::Receiver<ControlSignal>), CoreError> {
        let parsed = Url::parse(source_url.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid media source URL".into()))?;
        let host = parsed.host_str().unwrap_or("unknown").to_string();
        let clean_url = sanitize_url_for_storage(source_url);
        let safe_name = sanitize_filename(filename).unwrap_or_else(|| {
            if audio_only {
                "afflux-media.m4a".into()
            } else {
                "afflux-media.mp4".into()
            }
        });
        let category = if audio_only { "Audio" } else { "Video" }.to_string();
        // Hold `active` across insert + state transition + registration so a concurrent
        // `cancel(id)` can never observe the row without its cancellation sender.
        let mut active = self.inner.active.lock().await;
        let id = self
            .inner
            .db
            .insert_download(NewDownloadRow {
                sanitized_url: clean_url,
                host: host.clone(),
                filename: safe_name.clone(),
                filename_locked: true,
                output_dir: output_dir.to_string_lossy().into_owned(),
                category,
                conflict_mode: ConflictMode::AutoRename,
                connections: 1,
                priority: 0,
                expected_checksum: None,
                speed_limit_bps: 0,
                has_auth_data: false,
                source_kind: "adaptive".into(),
                queue_id: 1,
                post_action: None,
            })
            .await?;

        self.inner
            .db
            .set_state(id, DownloadState::Downloading, None, None)
            .await?;
        let (tx, rx) = watch::channel(ControlSignal::Run);
        active.insert(id, tx);
        drop(active);
        let _ = self.inner.events.send(EngineEvent::Added {
            id,
            host,
            filename: safe_name,
        });
        self.emit_state(id, DownloadState::Downloading, None, None);
        Ok((id, rx))
    }

    /// Updates persisted + broadcast progress for an active adaptive mux job.
    pub async fn report_adaptive_progress(
        &self,
        id: u64,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bps: u64,
    ) {
        let _ = self
            .inner
            .db
            .update_progress(id, downloaded_bytes, total_bytes)
            .await;
        let _ = self.inner.events.send(EngineEvent::Progress {
            id,
            state: DownloadState::Downloading,
            downloaded_bytes,
            total_bytes,
            speed_bps,
        });
    }

    /// Encrypts and persists adaptive HLS/DASH resume state inside `auth_blob`
    /// (or keeps it in RAM when running session-only without an OS keyring).
    pub async fn save_adaptive_auth(&self, id: u64, blob: AuthBlob) -> Result<(), CoreError> {
        let encrypted = self
            .inner
            .auth
            .protect(id, &blob)
            .map_err(CoreError::Internal)?;
        self.inner.db.set_auth_blob(id, encrypted).await?;
        Ok(())
    }

    /// Encrypts a full LinkGrabber URL using a namespace distinct from `downloads.id`.
    pub async fn save_grabber_url(&self, id: u64, full_url: &str) -> Result<(), CoreError> {
        let key_id = id ^ 0x4C47_0000_0000_0000;
        let blob = AuthBlob {
            url: full_url.to_string(),
            headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
            adaptive: None,
        };
        let encrypted = self
            .inner
            .auth
            .protect(key_id, &blob)
            .map_err(CoreError::Internal)?;
        self.inner
            .db
            .set_link_grabber_url_blob(id, encrypted)
            .await?;
        Ok(())
    }

    /// Loads the decrypted full URL for a LinkGrabber item (falls back to `sanitized_url` only if absent).
    pub fn load_grabber_url(&self, id: u64, url_blob: Option<&[u8]>) -> Option<String> {
        let key_id = id ^ 0x4C47_0000_0000_0000;
        self.inner.auth.load(key_id, url_blob).map(|b| b.url)
    }

    pub fn evict_grabber_url(&self, id: u64) {
        self.inner.auth.evict(id ^ 0x4C47_0000_0000_0000);
    }

    /// Loads encrypted/RAM adaptive resume state for `id`.
    pub async fn load_adaptive_auth(&self, id: u64) -> Result<Option<AuthBlob>, CoreError> {
        let rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        Ok(self.inner.auth.load(id, rec.auth_blob.as_deref()))
    }

    /// Lists adaptive job IDs eligible for startup resume (or staging retention when `include_paused`).
    pub async fn list_adaptive_ids(&self, include_paused: bool) -> Result<Vec<u64>, CoreError> {
        self.inner.db.list_adaptive_ids(include_paused).await
    }

    /// Marks an adaptive job `Paused` after its task stops cleanly, retaining `.afflux-stage-{id}`.
    /// Holds `active` across the check so a racing `Cancel` or immediate `Resume` is never lost.
    pub async fn pause_adaptive_finished(&self, id: u64) -> AdaptivePauseOutcome {
        let mut active = self.inner.active.lock().await;
        let last_sig = active.remove(&id).map(|tx| *tx.borrow());
        let resume_pending = self
            .inner
            .resume_requested
            .lock()
            .map(|mut s| s.remove(&id))
            .unwrap_or(false);
        if last_sig == Some(ControlSignal::Cancel) {
            if let Ok(Some(rec)) = self.inner.db.get_download(id).await {
                let stage = Path::new(&rec.output_dir).join(format!(".afflux-stage-{id}"));
                let _ = std::fs::remove_dir_all(stage);
            }
            self.inner.auth.evict(id);
            let _ = self
                .inner
                .db
                .set_state(id, DownloadState::Canceled, None, None)
                .await;
            drop(active);
            self.emit_state(id, DownloadState::Canceled, None, None);
            return AdaptivePauseOutcome::Canceled;
        }
        if resume_pending {
            drop(active);
            return AdaptivePauseOutcome::ResumePending;
        }
        let _ = self
            .inner
            .db
            .set_state(id, DownloadState::Paused, None, None)
            .await;
        drop(active);
        self.emit_state(id, DownloadState::Paused, None, None);
        AdaptivePauseOutcome::Paused
    }

    /// Transitions a paused or failed/interrupted adaptive job back into active execution,
    /// returning its DB record and a fresh control channel. If the existing worker is still
    /// pausing, records a deferred resume request instead of silently dropping it.
    pub async fn begin_adaptive_resume(&self, id: u64) -> Result<AdaptiveResumeStart, CoreError> {
        let mut active = self.inner.active.lock().await;
        if let Some(tx) = active.get(&id) {
            if *tx.borrow() == ControlSignal::Pause {
                if let Ok(mut pending) = self.inner.resume_requested.lock() {
                    pending.insert(id);
                }
                return Ok(AdaptiveResumeStart::Deferred);
            }
            return Ok(AdaptiveResumeStart::NotEligible);
        }
        let rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        if rec.source_kind != "adaptive"
            || matches!(
                rec.state,
                DownloadState::Completed | DownloadState::Canceled
            )
        {
            return Ok(AdaptiveResumeStart::NotEligible);
        }
        self.inner
            .db
            .set_state(id, DownloadState::Downloading, None, None)
            .await?;
        let (tx, rx) = watch::channel(ControlSignal::Run);
        active.insert(id, tx);
        drop(active);
        self.emit_state(id, DownloadState::Downloading, None, None);
        Ok(AdaptiveResumeStart::Started(Box::new(rec), rx))
    }

    /// Finalizes a tracked adaptive job (`Completed`, `Canceled`, or `Failed`).
    /// Holds `active` when checking the terminal signal so a racing `Cancel` always wins.
    pub async fn finish_adaptive_job(
        &self,
        id: u64,
        result: Result<PathBuf, CoreError>,
        canceled: bool,
    ) {
        let mut active = self.inner.active.lock().await;
        let last_sig = active.remove(&id).map(|tx| *tx.borrow());
        if let Ok(mut pending) = self.inner.resume_requested.lock() {
            pending.remove(&id);
        }
        let effective_canceled = canceled || last_sig == Some(ControlSignal::Cancel);
        if effective_canceled {
            if let Ok(ref path) = result {
                let _ = std::fs::remove_file(path);
            }
            if let Ok(Some(rec)) = self.inner.db.get_download(id).await {
                let stage = Path::new(&rec.output_dir).join(format!(".afflux-stage-{id}"));
                let _ = std::fs::remove_dir_all(stage);
            }
            self.inner.auth.evict(id);
            let _ = self
                .inner
                .db
                .set_state(id, DownloadState::Canceled, None, None)
                .await;
            drop(active);
            self.emit_state(id, DownloadState::Canceled, None, None);
            return;
        }
        match result {
            Ok(path) => {
                if let Ok(Some(rec)) = self.inner.db.get_download(id).await {
                    let stage = Path::new(&rec.output_dir).join(format!(".afflux-stage-{id}"));
                    let _ = std::fs::remove_dir_all(stage);
                }
                self.inner.auth.evict(id);
                let total = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                let final_str = path.to_string_lossy().into_owned();
                let _ = self
                    .inner
                    .db
                    .mark_completed(id, final_str.clone(), total)
                    .await;
                drop(active);
                let _ = self.inner.events.send(EngineEvent::Completed {
                    id,
                    total_bytes: total,
                    final_path: final_str,
                });
            }
            Err(err) => {
                let code = err.code();
                let msg = crate::redact::redact_urls_in_text(&err.to_string());
                let _ = self
                    .inner
                    .db
                    .set_state(id, DownloadState::Failed, Some(code), Some(msg.clone()))
                    .await;
                drop(active);
                self.emit_state(id, DownloadState::Failed, Some(code), Some(msg));
            }
        }
    }

    /// Automatically resumes `queued`, `probing`, and `downloading` HTTP items at daemon startup.
    /// Interrupted adaptive jobs are left intact for `affluxd` to resume via encrypted `auth_blob`.
    pub async fn resume_pending_on_startup(&self) -> Result<usize, CoreError> {
        let ids = self.inner.db.list_resumable_ids().await?;
        let count = ids.len();
        for id in ids {
            self.spawn_download_task(id, true);
        }
        Ok(count)
    }

    pub async fn pause(&self, id: u64) -> Result<(), CoreError> {
        let rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        let active = self.inner.active.lock().await;
        if let Some(tx) = active.get(&id) {
            let _ = tx.send(ControlSignal::Pause);
            return Ok(());
        }
        drop(active);

        if matches!(
            rec.state,
            DownloadState::Queued | DownloadState::Probing | DownloadState::Downloading
        ) {
            self.inner
                .db
                .set_state(id, DownloadState::Paused, None, None)
                .await?;
            self.emit_state(id, DownloadState::Paused, None, None);
        }
        Ok(())
    }

    pub async fn resume(&self, id: u64) -> Result<(), CoreError> {
        let rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        if rec.source_kind == "adaptive" {
            return Err(CoreError::InvalidRequest(
                "resume is not supported for adaptive HLS/DASH mux jobs; re-add the stream".into(),
            ));
        }
        if matches!(
            rec.state,
            DownloadState::Completed | DownloadState::Canceled
        ) {
            return Ok(());
        }
        {
            let active = self.inner.active.lock().await;
            if let Some(tx) = active.get(&id) {
                if *tx.borrow() != ControlSignal::Run
                    && let Ok(mut pending) = self.inner.resume_requested.lock()
                {
                    pending.insert(id);
                }
                return Ok(());
            }
        }
        self.inner
            .db
            .set_state(id, DownloadState::Queued, None, None)
            .await?;
        self.emit_state(id, DownloadState::Queued, None, None);
        self.spawn_download_task(id, true);
        Ok(())
    }

    pub async fn cancel(&self, id: u64) -> Result<(), CoreError> {
        let active = self.inner.active.lock().await;
        if let Some(tx) = active.get(&id) {
            let _ = tx.send(ControlSignal::Cancel);
            return Ok(());
        }
        drop(active);

        let rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;
        // Cancelling a completed download must not rewrite its terminal
        // state. Failed is NOT terminal here: it is resumable and keeps a
        // .part file + credentials, so cancelling it must still discard them.
        if matches!(
            rec.state,
            DownloadState::Completed | DownloadState::Canceled
        ) {
            return Ok(());
        }
        if let Some(part) = rec.part_path {
            cleanup_recovery_files(Path::new(&part));
            let _ = std::fs::remove_file(part);
        }
        if rec.source_kind == "adaptive" {
            let stage = Path::new(&rec.output_dir).join(format!(".afflux-stage-{id}"));
            let _ = std::fs::remove_dir_all(stage);
        }
        self.inner.auth.evict(id);
        self.inner
            .db
            .set_state(id, DownloadState::Canceled, None, None)
            .await?;
        self.emit_state(id, DownloadState::Canceled, None, None);
        Ok(())
    }

    pub async fn pause_all(&self) -> Result<(), CoreError> {
        let ids: Vec<u64> = self.inner.active.lock().await.keys().copied().collect();
        for id in ids {
            let _ = self.pause(id).await;
        }
        Ok(())
    }

    pub async fn resume_all(&self) -> Result<(), CoreError> {
        let mut ids = Vec::new();
        let mut cursor = None;
        loop {
            let (rows, next_cursor) = self
                .inner
                .db
                .list_downloads(cursor, 200, Some(DownloadState::Paused))
                .await?;
            ids.extend(rows.into_iter().map(|r| r.id));
            match next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        for id in ids {
            let _ = self.resume(id).await;
        }
        Ok(())
    }

    /// Replaces the URL/credentials of an expired paused or failed download.
    ///
    /// Verifies total size AND re-downloads up to `64 KiB` overlap of each segment tail
    /// against bytes on disk. Only after all checks pass are the new URL, auth blob, and
    /// **new validators** saved. A passed overlap check takes precedence over the
    /// no-validator restart-from-0 rule when resuming.
    pub async fn refresh_link(&self, req: RefreshLinkRequest) -> Result<(), CoreError> {
        if self.inner.active.lock().await.contains_key(&req.id) {
            return Err(CoreError::InvalidRequest(
                "pause the download before refreshing its link".into(),
            ));
        }

        let rec = self
            .inner
            .db
            .get_download(req.id)
            .await?
            .ok_or(CoreError::NotFound(req.id))?;
        if rec.source_kind == "adaptive" {
            return Err(CoreError::InvalidRequest(
                "link refresh is not supported for adaptive HLS/DASH mux jobs".into(),
            ));
        }
        if matches!(
            rec.state,
            DownloadState::Completed | DownloadState::Canceled
        ) {
            return Err(CoreError::InvalidRequest(
                "cannot refresh a completed or canceled download".into(),
            ));
        }

        let parsed = Url::parse(req.url.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid refreshed URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(CoreError::InvalidRequest(
                "refreshed URL must use http:// or https://".into(),
            ));
        }

        let new_blob = AuthBlob {
            url: parsed.to_string(),
            headers: req.headers,
            cookies: req.cookies,
            referer: req.referer,
            user_agent: req.user_agent,
            adaptive: None,
        };

        let probe = self.probe_url(&new_blob).await?;
        if let Some(old_total) = rec.total_bytes
            && probe.total_bytes != Some(old_total)
        {
            let got = probe
                .total_bytes
                .map_or_else(|| "unknown".into(), |n| format!("{n} bytes"));
            return Err(CoreError::RemoteChanged(format!(
                "refreshed link size mismatch (expected {old_total} bytes, got {got})"
            )));
        }

        // Verify byte-for-byte overlap for every segment with existing bytes on disk.
        if let Some(ref part_path_str) = rec.part_path {
            let part_path = PathBuf::from(part_path_str);
            if part_path.exists() {
                for seg in &rec.segments {
                    if let Some((ov_start, ov_len)) =
                        overlap_range(seg.start, seg.downloaded, REFRESH_OVERLAP_BYTES)
                    {
                        self.verify_remote_overlap(
                            &parsed, &new_blob, &part_path, ov_start, ov_len,
                        )
                        .await?;
                    }
                }
            }
        }

        // Size + overlap checks passed! Save new URL, auth_blob, AND new validators.
        let encrypted = self
            .inner
            .auth
            .protect(req.id, &new_blob)
            .map_err(CoreError::Internal)?;
        let clean_url = sanitize_url_for_storage(req.url.trim());
        let host = probe.effective_url.host_str().unwrap_or("").to_string();

        let has_auth_data = new_blob.has_sensitive_data();
        self.inner
            .db
            .update_refreshed_link(RefreshValidatorsUpdate {
                id: req.id,
                sanitized_url: clean_url,
                host,
                auth_blob: encrypted,
                has_auth_data,
                etag: probe.etag,
                last_modified: probe.last_modified,
                server_date: probe.server_date,
            })
            .await?;

        // Overlap verification takes precedence over no-validator restart-from-0;
        // persist it in SQLite so a crash before completion cannot lose the proof.
        self.inner.db.set_overlap_verified(req.id, true).await?;

        self.inner
            .db
            .set_state(req.id, DownloadState::Queued, None, None)
            .await?;
        self.emit_state(req.id, DownloadState::Queued, None, None);
        self.spawn_download_task(req.id, true);
        Ok(())
    }

    /// Signals active downloads to pause, waits briefly for them to flush and exit,
    /// then stops the dedicated SQLite thread.
    pub async fn shutdown(&self) {
        let ids: Vec<u64> = self.inner.active.lock().await.keys().copied().collect();
        for id in ids {
            if let Err(CoreError::InvalidRequest(_)) = self.pause(id).await
                && let Some(tx) = self.inner.active.lock().await.get(&id)
            {
                let _ = tx.send(ControlSignal::Shutdown);
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if self.inner.active.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.inner.db.shutdown();
    }

    fn emit_state(
        &self,
        id: u64,
        state: DownloadState,
        error_code: Option<ErrorCode>,
        error: Option<String>,
    ) {
        let _ = self.inner.events.send(EngineEvent::StateChanged {
            id,
            state,
            error_code,
            error,
        });
    }

    fn spawn_download_task(&self, id: u64, is_resume: bool) {
        let engine = self.clone();
        tokio::spawn(async move {
            let (ctrl_tx, ctrl_rx) = watch::channel(ControlSignal::Run);
            {
                let mut active = engine.inner.active.lock().await;
                if active.contains_key(&id) {
                    return;
                }
                active.insert(id, ctrl_tx);
            }

            let result = engine.run_download_lifecycle(id, is_resume, ctrl_rx).await;

            let should_restart = {
                let mut active = engine.inner.active.lock().await;
                active.remove(&id);
                engine
                    .inner
                    .resume_requested
                    .lock()
                    .map(|mut s| s.remove(&id))
                    .unwrap_or(false)
            };

            if let Err(err) = result {
                let code = err.code();
                let state = if code == ErrorCode::RemoteChanged {
                    DownloadState::RemoteChanged
                } else {
                    DownloadState::Failed
                };
                let msg = err.to_string();
                tracing::warn!(download_id = id, ?code, "Download failed: {msg}");
                let _ = engine
                    .inner
                    .db
                    .set_state(id, state, Some(code), Some(msg.clone()))
                    .await;
                engine.emit_state(id, state, Some(code), Some(msg));
            } else if should_restart {
                let _ = engine
                    .inner
                    .db
                    .set_state(id, DownloadState::Queued, None, None)
                    .await;
                engine.emit_state(id, DownloadState::Queued, None, None);
                engine.spawn_download_task(id, true);
            }
        });
    }

    async fn run_download_lifecycle(
        &self,
        id: u64,
        is_resume: bool,
        mut ctrl_rx: watch::Receiver<ControlSignal>,
    ) -> Result<(), CoreError> {
        // Wait for the priority-aware concurrency slot AND the control signal together:
        // a queued download only reads Pause/Cancel after acquiring the slot, so without
        // this race a pause issued while queued exists only in the watch channel -- a
        // daemon restart would resume it anyway.
        let (slot_host, slot_queue_id, slot_priority) = {
            let rec = self
                .inner
                .db
                .get_download(id)
                .await?
                .ok_or(CoreError::NotFound(id))?;
            (rec.host, rec.queue_id, rec.priority)
        };
        let _permit = {
            let acquire = self.inner.scheduler.acquire_for(
                Some(id),
                &slot_host,
                slot_queue_id,
                slot_priority,
            );
            tokio::pin!(acquire);
            loop {
                tokio::select! {
                    permit = acquire.as_mut() => {
                        break permit;
                    }
                    changed = ctrl_rx.changed() => {
                        if changed.is_err() {
                            // Sender dropped (engine shutting down): exit cleanly without
                            // risking deadlock on a disabled queue.
                            return Ok(());
                        }
                        let signal = *ctrl_rx.borrow();
                        match signal {
                            // Shutdown mirrors Pause for HTTP jobs: land Paused
                            // (adaptive jobs get Shutdown via the daemon instead).
                            ControlSignal::Pause | ControlSignal::Shutdown => {
                                self.inner
                                    .db
                                    .set_state(id, DownloadState::Paused, None, None)
                                    .await?;
                                self.emit_state(id, DownloadState::Paused, None, None);
                                return Ok(());
                            }
                            ControlSignal::Cancel => {
                                return self.handle_cancel(id).await;
                            }
                            ControlSignal::Run => continue,
                        }
                    }
                }
            }
        };

        if matches!(
            *ctrl_rx.borrow(),
            ControlSignal::Pause | ControlSignal::Shutdown
        ) {
            self.inner
                .db
                .set_state(id, DownloadState::Paused, None, None)
                .await?;
            self.emit_state(id, DownloadState::Paused, None, None);
            return Ok(());
        }
        if *ctrl_rx.borrow() == ControlSignal::Cancel {
            return self.handle_cancel(id).await;
        }

        let mut rec = self
            .inner
            .db
            .get_download(id)
            .await?
            .ok_or(CoreError::NotFound(id))?;

        // A pause() or cancel() called in the gap between DB insert and task
        // registration in `active` persists Paused/Canceled directly to the DB.
        // Respect that state instead of starting the download anyway.
        if matches!(rec.state, DownloadState::Paused | DownloadState::Canceled) {
            return Ok(());
        }

        // Crash-between-rename-and-DB recovery: only when an in-progress download has
        // known total size matching the final file and its `.part` file is already gone.
        if rec.state == DownloadState::Downloading
            && let (Some(part_s), Some(final_s), Some(expected_total)) =
                (&rec.part_path, &rec.final_path, rec.total_bytes)
        {
            let part_p = Path::new(part_s);
            let final_p = Path::new(final_s);
            if !part_p.exists()
                && final_p.exists()
                && let Ok(meta) = std::fs::metadata(final_p)
                && meta.len() == expected_total
            {
                if let Some(ref expected) = rec.expected_checksum {
                    verify_file_checksum(final_p, expected)?;
                }
                self.inner
                    .db
                    .mark_completed(id, final_s.clone(), meta.len())
                    .await?;
                let _ = self.inner.events.send(EngineEvent::Completed {
                    id,
                    total_bytes: meta.len(),
                    final_path: final_s.clone(),
                });
                return Ok(());
            }
        }

        let auth = match self.inner.auth.load(id, rec.auth_blob.as_deref()) {
            Some(blob) => blob,
            None if !rec.has_auth_data && rec.auth_blob.is_none() => AuthBlob {
                url: rec.sanitized_url.clone(),
                headers: BTreeMap::new(),
                cookies: None,
                referer: None,
                user_agent: None,
                adaptive: None,
            },
            None => {
                return Err(CoreError::ExpiredLink {
                    status: 401,
                    message: "credentials unavailable; refresh the download link".into(),
                });
            }
        };

        let had_progress = rec.downloaded_bytes > 0
            && rec
                .part_path
                .as_deref()
                .is_some_and(|p| Path::new(p).exists());

        let overlap_verified = rec.overlap_verified;
        if overlap_verified {
            // Consume on resume so future pauses/crashes re-engage the no-validator guard.
            let _ = self.inner.db.set_overlap_verified(id, false).await;
        }

        if !had_progress || rec.segments.is_empty() {
            // Fresh probe.
            self.inner
                .db
                .set_state(id, DownloadState::Probing, None, None)
                .await?;
            self.emit_state(id, DownloadState::Probing, None, None);

            let probe = self.probe_url(&auth).await?;
            let filename = if rec.filename_locked {
                sanitize_filename(&rec.filename).unwrap_or_else(|| "download".into())
            } else {
                probe
                    .suggested_filename
                    .clone()
                    .or_else(|| sanitize_filename(&rec.filename))
                    .unwrap_or_else(|| "download".into())
            };
            let out_dir = PathBuf::from(&rec.output_dir);
            let final_path = match resolve_safe_output_path(&out_dir, &filename, rec.conflict_mode)?
            {
                Some(p) => p,
                None => {
                    // ConflictMode::Skip and file already exists — succeed without checking disk space.
                    self.inner
                        .db
                        .set_state(
                            id,
                            DownloadState::Completed,
                            None,
                            Some("skipped existing file".into()),
                        )
                        .await?;
                    self.emit_state(id, DownloadState::Completed, None, None);
                    return Ok(());
                }
            };
            if let Some(total) = probe.total_bytes {
                crate::disk::ensure_disk_space(&out_dir, total)?;
            }

            // Zero-byte file fast path (no-follow / exclusive create).
            if probe.total_bytes == Some(0) {
                let mut f = open_part_file_safe(
                    &final_path,
                    rec.conflict_mode != ConflictMode::Overwrite,
                    true,
                )?;
                f.flush()?;
                f.sync_data()?;
                sync_parent_dir(&final_path)?;
                let final_s = final_path.to_string_lossy().into_owned();
                let category = if rec.category != category_for_filename(&rec.filename) {
                    rec.category.clone()
                } else {
                    category_for_filename(&filename).to_string()
                };
                let segs = plan_initial_segments(0, 1, self.inner.config.min_segment_size);
                self.inner
                    .db
                    .save_probe_and_segments(ProbeMetadataUpdate {
                        id,
                        filename,
                        final_path: Some(final_s.clone()),
                        part_path: None,
                        category,
                        total_bytes: Some(0),
                        supports_range: probe.supports_range,
                        etag: probe.etag,
                        last_modified: probe.last_modified,
                        server_date: probe.server_date,
                        segments: segs,
                    })
                    .await?;
                self.inner.db.mark_completed(id, final_s.clone(), 0).await?;
                let _ = self.inner.events.send(EngineEvent::Completed {
                    id,
                    total_bytes: 0,
                    final_path: final_s,
                });
                return Ok(());
            }

            // A leftover .part from an earlier attempt with 0 checkpointed
            // bytes is stale: reserve_part_file creates exclusively, so left
            // in place it would fail Overwrite/Skip outright and be orphaned
            // forever by AutoRename. Remove it (the link itself, if it is a
            // symlink, not its target) before reserving.
            if rec.downloaded_bytes == 0
                && let Some(stale_part) = &rec.part_path
            {
                // 0 checkpointed bytes does not prove the file is empty:
                // bytes written before an uncheckpointed crash live here.
                // Remove only a genuinely empty file (or a symlink, whose
                // target we must not touch); preserve a nonempty file under
                // a recovery name instead of destroying resumable data.
                if let Ok(meta) = std::fs::symlink_metadata(stale_part) {
                    if meta.file_type().is_symlink() || meta.len() == 0 {
                        let _ = std::fs::remove_file(stale_part);
                    } else {
                        // Preserve under an UNUSED recovery name (never delete a
                        // previous recovery artifact) and fail the reserve if
                        // the rename does not succeed.
                        let mut recovered = PathBuf::from(format!("{stale_part}.recovered"));
                        let mut n = 1u32;
                        while std::fs::symlink_metadata(&recovered).is_ok() {
                            n += 1;
                            recovered = PathBuf::from(format!("{stale_part}.recovered-{n}"));
                            if n > 100 {
                                return Err(CoreError::Internal(
                                    "could not find a free recovery filename for stale .part file"
                                        .into(),
                                ));
                            }
                        }
                        std::fs::rename(stale_part, &recovered).map_err(CoreError::from_io)?;
                    }
                }
            }

            let (final_path, part_path, _created) =
                reserve_part_file(&out_dir, &final_path, &filename, rec.conflict_mode)?;
            let segments = if probe.supports_range
                && let Some(total) = probe.total_bytes
            {
                plan_initial_segments(total, rec.connections, self.inner.config.min_segment_size)
            } else {
                vec![SegmentRecord {
                    index: 0,
                    start: 0,
                    end: probe.total_bytes.map(|t| t.saturating_sub(1)),
                    downloaded: 0,
                    completed: false,
                }]
            };

            let category = if rec.category != category_for_filename(&rec.filename) {
                rec.category.clone()
            } else {
                category_for_filename(&filename).to_string()
            };
            let final_s = final_path.to_string_lossy().into_owned();
            let part_s = part_path.to_string_lossy().into_owned();

            self.inner
                .db
                .save_probe_and_segments(ProbeMetadataUpdate {
                    id,
                    filename: filename.clone(),
                    final_path: Some(final_s.clone()),
                    part_path: Some(part_s.clone()),
                    category: category.clone(),
                    total_bytes: probe.total_bytes,
                    supports_range: probe.supports_range,
                    etag: probe.etag.clone(),
                    last_modified: probe.last_modified.clone(),
                    server_date: probe.server_date.clone(),
                    segments: segments.clone(),
                })
                .await?;

            rec.filename = filename;
            rec.final_path = Some(final_s);
            rec.part_path = Some(part_s);
            rec.category = category;
            rec.total_bytes = probe.total_bytes;
            rec.supports_range = probe.supports_range;
            rec.etag = probe.etag;
            rec.last_modified = probe.last_modified;
            rec.server_date = probe.server_date;
            rec.segments = segments;
            rec.downloaded_bytes = 0;
        } else if is_resume
            && !overlap_verified
            && select_if_range(
                rec.etag.as_deref(),
                rec.last_modified.as_deref(),
                rec.server_date.as_deref(),
            )
            .is_none()
        {
            // No strong ETag/Last-Modified validator available (weak ETags are rejected!)
            // and not a passed link-refresh overlap check: restart cleanly from byte 0.
            let msg = "No strong ETag or Last-Modified validator available; restarting from byte 0 after pause/crash to prevent corruption".to_string();
            tracing::warn!(download_id = id, "{msg}");
            let _ = self
                .inner
                .events
                .send(EngineEvent::Warning { id, message: msg });

            if let Some(ref part_s) = rec.part_path {
                let _ = open_part_file_safe(Path::new(part_s), false, true)?;
            }
            for seg in &mut rec.segments {
                seg.downloaded = 0;
                seg.completed = false;
            }
            rec.downloaded_bytes = 0;
            self.inner
                .db
                .checkpoint_segments(id, 0, rec.segments.clone())
                .await?;
        }

        self.inner
            .db
            .set_state(id, DownloadState::Downloading, None, None)
            .await?;
        self.emit_state(id, DownloadState::Downloading, None, None);

        let part_path = PathBuf::from(
            rec.part_path
                .clone()
                .ok_or_else(|| CoreError::Internal("missing part_path".into()))?,
        );
        let final_path = PathBuf::from(
            rec.final_path
                .clone()
                .ok_or_else(|| CoreError::Internal("missing final_path".into()))?,
        );

        let shared_segs = Arc::new(Mutex::new(rec.segments.clone()));
        let per_dl_limiter = SpeedLimiter::new(rec.speed_limit_bps);
        let queue_limiter = self.queue_limiter(rec.queue_id);
        let base_url = Url::parse(&auth.url)
            .map_err(|_| CoreError::InvalidRequest("invalid stored URL".into()))?;
        let checkpoint_gate = Arc::new(Mutex::new(CheckpointState {
            last_flush: Instant::now(),
            dirty_bytes: 0,
        }));
        let checkpoint_lock = Arc::new(Mutex::new(()));

        let worker_count = if rec.supports_range {
            rec.connections.clamp(1, 16) as usize
        } else {
            1
        };

        let next_seg_index = Arc::new(StdMutex::new(
            rec.segments.iter().map(|s| s.index).max().unwrap_or(0) + 1,
        ));
        let in_flight = Arc::new(Mutex::new(HashMap::new()));
        let next_lease_gen = Arc::new(AtomicU64::new(1));
        let progress_bytes = Arc::new(AtomicU64::new(0));
        let progress_clock = Arc::new(Mutex::new(Instant::now()));

        let mut join_set = tokio::task::JoinSet::new();
        for _ in 0..worker_count {
            let ctx = WorkerContext {
                engine: self.clone(),
                id,
                base_url: base_url.clone(),
                auth: auth.clone(),
                part_path: part_path.clone(),
                supports_range: rec.supports_range,
                total_bytes: rec.total_bytes,
                etag: rec.etag.clone(),
                last_modified: rec.last_modified.clone(),
                server_date: rec.server_date.clone(),
                shared_segs: shared_segs.clone(),
                in_flight: in_flight.clone(),
                next_lease_gen: next_lease_gen.clone(),
                next_seg_index: next_seg_index.clone(),
                queue_limiter: queue_limiter.clone(),
                per_dl_limiter: per_dl_limiter.clone(),
                checkpoint_gate: checkpoint_gate.clone(),
                checkpoint_lock: checkpoint_lock.clone(),
                progress_bytes: progress_bytes.clone(),
                progress_clock: progress_clock.clone(),
                ctrl_rx: ctrl_rx.clone(),
                min_segment_size: self.inner.config.min_segment_size,
            };
            join_set.spawn(run_worker(ctx));
        }

        // Wait for all workers; abort siblings immediately on the first error.
        let mut first_err: Option<CoreError> = None;
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                        join_set.abort_all();
                    }
                }
                Err(join_err) if !join_err.is_cancelled() => {
                    if first_err.is_none() {
                        first_err = Some(CoreError::Internal(join_err.to_string()));
                        join_set.abort_all();
                    }
                }
                Err(_) => {}
            }
        }

        // Aborted sibling workers may have written bytes after their last checkpoint sync;
        // sync the `.part` file before committing the final SQLite snapshot so crash recovery
        // never records unsynced offsets.
        if first_err.is_some()
            && let Ok(f) = std::fs::OpenOptions::new().write(true).open(&part_path)
        {
            f.sync_data()?;
        }

        // Always do a final durable checkpoint.
        let final_segs = shared_segs.lock().await.clone();
        let downloaded = total_downloaded(&final_segs);
        self.inner
            .db
            .checkpoint_segments(id, downloaded, final_segs.clone())
            .await?;

        let sig = *ctrl_rx.borrow_and_update();
        if sig == ControlSignal::Cancel {
            return self.handle_cancel(id).await;
        }
        if sig == ControlSignal::Pause || sig == ControlSignal::Shutdown {
            self.inner
                .db
                .set_state(id, DownloadState::Paused, None, None)
                .await?;
            self.emit_state(id, DownloadState::Paused, None, None);
            return Ok(());
        }

        if let Some(err) = first_err {
            return Err(err);
        }

        if !all_segments_complete(&final_segs, rec.total_bytes) {
            return Err(CoreError::Internal(
                "download finished with incomplete segments".into(),
            ));
        }

        // Optional checksum verification before renaming .part -> final.
        if let Some(ref expected) = rec.expected_checksum {
            verify_file_checksum(&part_path, expected)?;
        }

        // Final fsync of .part, atomic rename, and Linux parent-dir fsync!
        {
            let f = std::fs::OpenOptions::new().write(true).open(&part_path)?;
            f.sync_data()?;
        }
        std::fs::rename(&part_path, &final_path)?;
        sync_parent_dir(&final_path)?;
        cleanup_recovery_files(&part_path);

        let final_s = final_path.to_string_lossy().into_owned();
        let final_total = rec.total_bytes.unwrap_or(downloaded);
        self.inner
            .db
            .mark_completed(id, final_s.clone(), final_total)
            .await?;
        let _ = self.inner.db.set_overlap_verified(id, false).await;
        let _ = self.inner.events.send(EngineEvent::Completed {
            id,
            total_bytes: final_total,
            final_path: final_s,
        });
        Ok(())
    }

    async fn handle_cancel(&self, id: u64) -> Result<(), CoreError> {
        if let Some(rec) = self.inner.db.get_download(id).await?
            && let Some(part) = rec.part_path
        {
            cleanup_recovery_files(Path::new(&part));
            let _ = std::fs::remove_file(part);
        }
        self.inner.auth.evict(id);
        self.inner
            .db
            .set_state(id, DownloadState::Canceled, None, None)
            .await?;
        self.emit_state(id, DownloadState::Canceled, None, None);
        Ok(())
    }

    async fn probe_url(&self, auth: &AuthBlob) -> Result<ProbeInfo, CoreError> {
        let initial_url = Url::parse(auth.url.trim())
            .map_err(|_| CoreError::InvalidRequest("invalid URL".into()))?;
        let mut extra = HeaderMap::new();
        extra.insert(RANGE, HeaderValue::from_static("bytes=0-0"));

        let (resp, effective_url) = self.send_with_redirects(&initial_url, auth, &extra).await?;
        let status = resp.status();

        if matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE
        ) {
            return Err(CoreError::ExpiredLink {
                status: status.as_u16(),
                message: "server rejected probe request".into(),
            });
        }

        let headers = resp.headers();
        let etag = headers
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let last_modified = headers
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let server_date = headers
            .get(DATE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let suggested_filename = headers
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition)
            .or_else(|| filename_from_url(&effective_url));

        if status == StatusCode::PARTIAL_CONTENT {
            let cr_raw = headers
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| CoreError::Internal("206 response missing Content-Range".into()))?;
            let cr = parse_content_range(cr_raw)
                .ok_or_else(|| CoreError::Internal("invalid Content-Range header".into()))?;
            return match cr {
                ContentRange::Range {
                    start: 0, total, ..
                } => Ok(ProbeInfo {
                    effective_url,
                    total_bytes: total,
                    supports_range: total.is_some(),
                    etag,
                    last_modified,
                    server_date,
                    suggested_filename,
                }),
                _ => Err(CoreError::Internal(
                    "unexpected Content-Range in probe response".into(),
                )),
            };
        }

        if status == StatusCode::RANGE_NOT_SATISFIABLE {
            if let Some(cr_raw) = headers.get(CONTENT_RANGE).and_then(|v| v.to_str().ok())
                && let Some(ContentRange::Unsatisfied { total: 0 }) = parse_content_range(cr_raw)
            {
                return Ok(ProbeInfo {
                    effective_url,
                    total_bytes: Some(0),
                    supports_range: false,
                    etag,
                    last_modified,
                    server_date,
                    suggested_filename,
                });
            }
            return Err(CoreError::Internal("server returned 416 on probe".into()));
        }

        if status.is_success() {
            let total_bytes = headers
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok());
            return Ok(ProbeInfo {
                effective_url,
                total_bytes,
                supports_range: false,
                etag,
                last_modified,
                server_date,
                suggested_filename,
            });
        }

        Err(CoreError::Internal(format!(
            "unexpected HTTP status {} probing {}",
            status.as_u16(),
            redact_url_for_log(effective_url.as_str())
        )))
    }

    /// Re-downloads `[ov_start, ov_start + ov_len)` from the server and verifies every byte
    /// matches what is already stored in `part_path`.
    async fn verify_remote_overlap(
        &self,
        url: &Url,
        auth: &AuthBlob,
        part_path: &Path,
        ov_start: u64,
        ov_len: u64,
    ) -> Result<(), CoreError> {
        let ov_end = ov_start + ov_len - 1;
        let mut extra = HeaderMap::new();
        extra.insert(
            RANGE,
            HeaderValue::from_str(&format!("bytes={ov_start}-{ov_end}"))
                .map_err(|e| CoreError::Internal(e.to_string()))?,
        );
        let (resp, _) = self.send_with_redirects(url, auth, &extra).await?;
        if resp.status() != StatusCode::PARTIAL_CONTENT {
            return Err(CoreError::RemoteChanged(format!(
                "expected 206 during overlap verification, got {}",
                resp.status().as_u16()
            )));
        }
        let cr_raw = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                CoreError::RemoteChanged("overlap response missing Content-Range".into())
            })?;
        match parse_content_range(cr_raw) {
            Some(ContentRange::Range { start, end, .. }) if start == ov_start && end == ov_end => {}
            _ => {
                return Err(CoreError::RemoteChanged(
                    "overlap response Content-Range mismatch".into(),
                ));
            }
        }
        let remote_bytes = resp
            .bytes()
            .await
            .map_err(|e| CoreError::from_reqwest(&e))?;
        if remote_bytes.len() as u64 != ov_len {
            return Err(CoreError::RemoteChanged(
                "overlap response length mismatch".into(),
            ));
        }

        let mut local = vec![0u8; ov_len as usize];
        let mut file = std::fs::File::open(part_path)?;
        file.seek(SeekFrom::Start(ov_start))?;
        file.read_exact(&mut local)?;

        if remote_bytes.as_ref() != local.as_slice() {
            return Err(CoreError::RemoteChanged(
                "overlap bytes do not match local .part file".into(),
            ));
        }
        Ok(())
    }

    /// Sends a GET request with manual redirect following so sensitive headers
    /// (`Authorization`, `Cookie`, `Proxy-Authorization`) are **stripped on cross-origin redirects**.
    async fn send_with_redirects(
        &self,
        initial_url: &Url,
        auth: &AuthBlob,
        extra_headers: &HeaderMap,
    ) -> Result<(Response, Url), CoreError> {
        let mut current = initial_url.clone();
        let initial_origin: Origin = initial_url.origin();
        let mut stripped_auth = false;

        for _ in 0..=MAX_REDIRECTS {
            let mut req = self.inner.client.get(current.clone());
            req = req.header(ACCEPT_ENCODING, "identity");

            let ua = auth
                .user_agent
                .as_deref()
                .unwrap_or(&self.inner.config.default_user_agent);
            if let Ok(v) = HeaderValue::from_str(ua) {
                req = req.header(USER_AGENT, v);
            }
            if !stripped_auth {
                if let Some(ref referer) = auth.referer
                    && let Ok(v) = HeaderValue::from_str(referer)
                {
                    req = req.header(REFERER, v);
                }
                if let Some(ref cookie) = auth.cookies
                    && let Ok(v) = HeaderValue::from_str(cookie)
                {
                    req = req.header(reqwest::header::COOKIE, v);
                }
                for (k, v) in &auth.headers {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(v),
                    ) {
                        req = req.header(hn, hv);
                    }
                }
            }
            for (hn, hv) in extra_headers {
                req = req.header(hn, hv);
            }

            let resp = req.send().await.map_err(|e| CoreError::from_reqwest(&e))?;
            if resp.status().is_redirection()
                && let Some(loc) = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
            {
                let next = current
                    .join(loc)
                    .map_err(|_| CoreError::InvalidRequest("invalid redirect location".into()))?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(CoreError::InvalidRequest(
                        "redirect target uses unsupported scheme".into(),
                    ));
                }
                if next.origin() != initial_origin {
                    stripped_auth = true;
                }
                current = next;
                continue;
            }
            return Ok((resp, current));
        }

        Err(CoreError::Internal("too many redirects".into()))
    }
}

struct CheckpointState {
    last_flush: Instant,
    dirty_bytes: u64,
}

struct WorkerContext {
    engine: DownloadEngine,
    id: u64,
    base_url: Url,
    auth: AuthBlob,
    part_path: PathBuf,
    supports_range: bool,
    total_bytes: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    server_date: Option<String>,
    shared_segs: Arc<Mutex<Vec<SegmentRecord>>>,
    in_flight: Arc<Mutex<HashMap<u32, u64>>>,
    next_lease_gen: Arc<AtomicU64>,
    next_seg_index: Arc<StdMutex<u32>>,
    queue_limiter: SpeedLimiter,
    per_dl_limiter: SpeedLimiter,
    checkpoint_gate: Arc<Mutex<CheckpointState>>,
    /// Serializes the whole snapshot -> sync -> DB-commit checkpoint sequence
    /// across workers so a slower older checkpoint can never commit after (and
    /// regress) a newer one.
    checkpoint_lock: Arc<Mutex<()>>,
    progress_bytes: Arc<AtomicU64>,
    progress_clock: Arc<Mutex<Instant>>,
    ctrl_rx: watch::Receiver<ControlSignal>,
    min_segment_size: u64,
}

async fn run_worker(ctx: WorkerContext) -> Result<(), CoreError> {
    loop {
        if *ctx.ctrl_rx.borrow() != ControlSignal::Run {
            return Ok(());
        }

        let Some((mut seg, lease_gen)) = claim_segment(&ctx).await else {
            return Ok(());
        };
        let seg_idx = seg.index;

        let mut attempt = 0u32;
        let mut is_retry = false;
        let res = loop {
            if *ctx.ctrl_rx.borrow() != ControlSignal::Run {
                break Ok(());
            }
            match download_segment(&ctx, &mut seg, lease_gen, is_retry).await {
                Ok(()) => break Ok(()),
                Err(err) => {
                    if !is_retryable(&err) || attempt >= MAX_RETRIES {
                        break Err(err);
                    }
                    attempt += 1;
                    is_retry = true;
                    let backoff = retry_backoff(attempt, None);
                    sleep_unless_controlled(&ctx.ctrl_rx, backoff).await;
                }
            }
        };

        {
            let mut in_flight = ctx.in_flight.lock().await;
            if in_flight.get(&seg_idx) == Some(&lease_gen) {
                in_flight.remove(&seg_idx);
            }
        }
        res?;
    }
}

async fn claim_segment(ctx: &WorkerContext) -> Option<(SegmentRecord, u64)> {
    // Lock order must match the worker write path (in_flight -> shared_segs):
    // the opposite order here could deadlock two workers against each other.
    let mut in_flight = ctx.in_flight.lock().await;
    let mut segs = ctx.shared_segs.lock().await;
    if let Some(seg) = segs
        .iter()
        .find(|s| !s.is_done() && !in_flight.contains_key(&s.index))
        .cloned()
    {
        let lease_gen = ctx.next_lease_gen.fetch_add(1, Ordering::SeqCst);
        in_flight.insert(seg.index, lease_gen);
        return Some((seg, lease_gen));
    }
    let next_idx = {
        let mut g = ctx.next_seg_index.lock().ok()?;
        let v = *g;
        *g += 1;
        v
    };
    let stolen = steal_work(&mut segs, next_idx, ctx.min_segment_size)?;
    let lease_gen = ctx.next_lease_gen.fetch_add(1, Ordering::SeqCst);
    in_flight.insert(stolen.index, lease_gen);
    segs.push(stolen.clone());
    Some((stolen, lease_gen))
}

async fn download_segment(
    ctx: &WorkerContext,
    seg: &mut SegmentRecord,
    lease_gen: u64,
    is_in_session_retry: bool,
) -> Result<(), CoreError> {
    // Re-read current segment end in case another worker stole from it.
    let current_end = {
        let segs = ctx.shared_segs.lock().await;
        segs.iter()
            .find(|s| s.index == seg.index)
            .and_then(|s| s.end)
    };
    seg.end = current_end;
    if seg.is_done() {
        return Ok(());
    }

    // Without Range support, always restart cleanly from byte 0 rather than appending.
    if !ctx.supports_range && seg.downloaded > 0 {
        seg.downloaded = 0;
        let mut segs = ctx.shared_segs.lock().await;
        if let Some(live) = segs.iter_mut().find(|s| s.index == seg.index) {
            live.downloaded = 0;
            live.completed = false;
        }
    }

    // The validator we can actually condition a resumed request on. A weak
    // ETag selects nothing (RFC 9110: weak validators must not be used for
    // If-Range), so "has an ETag header" is NOT sufficient protection: when
    // select_if_range returns None we have no conditional-request safety net
    // and must fall back to the byte-overlap check on in-session retries.
    let if_range_value = select_if_range(
        ctx.etag.as_deref(),
        ctx.last_modified.as_deref(),
        ctx.server_date.as_deref(),
    );
    let mut overlap_to_verify: u64 = 0;
    let req_start = if !ctx.supports_range {
        0
    } else if is_in_session_retry && if_range_value.is_none() {
        if let Some((ov_start, ov_len)) =
            overlap_range(seg.start, seg.downloaded, IN_SESSION_OVERLAP_BYTES)
        {
            overlap_to_verify = ov_len;
            ov_start
        } else {
            seg.current_offset()
        }
    } else {
        seg.current_offset()
    };

    let mut extra = HeaderMap::new();
    let requesting_range = ctx.supports_range && (req_start > 0 || seg.end.is_some());
    if requesting_range {
        let range_val = match seg.end {
            Some(e) => format!("bytes={req_start}-{e}"),
            None => format!("bytes={req_start}-"),
        };
        extra.insert(
            RANGE,
            HeaderValue::from_str(&range_val).map_err(|e| CoreError::Internal(e.to_string()))?,
        );
        // Strict RFC 9110 §13.1.5 If-Range.
        if let Some(if_range) = &if_range_value
            && let Ok(hv) = HeaderValue::from_str(if_range)
        {
            extra.insert(IF_RANGE, hv);
        }
    }

    let (resp, _) = ctx
        .engine
        .send_with_redirects(&ctx.base_url, &ctx.auth, &extra)
        .await?;
    let status = resp.status();

    if status == StatusCode::TOO_MANY_REQUESTS {
        let wait = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| parse_retry_after(s, Duration::from_secs(60)));
        if let Some(d) = wait {
            sleep_unless_controlled(&ctx.ctrl_rx, d).await;
        }
        return Err(CoreError::NetworkTimeout("HTTP 429 rate limited".into()));
    }
    if matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE
    ) {
        return Err(CoreError::ExpiredLink {
            status: status.as_u16(),
            message: "link expired during download".into(),
        });
    }
    if !status.is_success() {
        return Err(CoreError::Internal(format!(
            "unexpected HTTP status {}",
            status.as_u16()
        )));
    }

    // Validate validator consistency on EVERY segment response (not just probe!).
    // Strong ETag or fallback Last-Modified MUST remain present and identical.
    if let Some(expected_etag) = ctx.etag.as_deref()
        && parse_etag(expected_etag).is_some_and(|e| !e.is_weak)
    {
        match resp.headers().get(ETAG).and_then(|v| v.to_str().ok()) {
            Some(resp_etag) if expected_etag.trim() == resp_etag.trim() => {}
            _ => {
                return Err(CoreError::RemoteChanged(
                    "strong ETag missing or changed during segment download".into(),
                ));
            }
        }
    } else if ctx.etag.is_none()
        && let Some(expected_lm) = ctx.last_modified.as_deref()
    {
        match resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
        {
            Some(resp_lm) if expected_lm.trim() == resp_lm.trim() => {}
            _ => {
                return Err(CoreError::RemoteChanged(
                    "Last-Modified missing or changed during segment download".into(),
                ));
            }
        }
    }

    // Validate Content-Range on every 206 response.
    if requesting_range {
        if status == StatusCode::PARTIAL_CONTENT {
            let cr_raw = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    CoreError::RemoteChanged("206 response missing Content-Range".into())
                })?;
            match parse_content_range(cr_raw) {
                Some(ContentRange::Range { start, total, .. }) => {
                    if start != req_start {
                        return Err(CoreError::RemoteChanged(format!(
                            "Content-Range start mismatch (expected {req_start}, got {start})"
                        )));
                    }
                    if let (Some(exp), Some(got)) = (ctx.total_bytes, total)
                        && exp != got
                    {
                        return Err(CoreError::RemoteChanged(format!(
                            "Content-Range total mismatch (expected {exp}, got {got})"
                        )));
                    }
                }
                _ => {
                    return Err(CoreError::RemoteChanged(
                        "invalid Content-Range in segment response".into(),
                    ));
                }
            }
        } else if status == StatusCode::OK && req_start > 0 {
            return Err(CoreError::RemoteChanged(
                "server ignored Range header on resumed segment".into(),
            ));
        }
    }

    let mut file = open_part_file_safe(&ctx.part_path, false, !ctx.supports_range)?;
    file.seek(SeekFrom::Start(req_start))?;

    let mut expected_overlap = if overlap_to_verify > 0 {
        let mut buf = vec![0u8; overlap_to_verify as usize];
        file.read_exact(&mut buf)?;
        // Seek back to where new bytes begin after the verified overlap.
        file.seek(SeekFrom::Start(req_start + overlap_to_verify))?;
        buf
    } else {
        Vec::new()
    };
    let mut overlap_pos = 0usize;

    let mut stream = resp.bytes_stream();

    while let Some(chunk_res) = stream.next().await {
        if *ctx.ctrl_rx.borrow() != ControlSignal::Run {
            file.flush()?;
            flush_checkpoint(ctx, true, &file).await?;
            return Ok(());
        }

        let chunk = chunk_res.map_err(|e| CoreError::from_reqwest(&e))?;
        if chunk.is_empty() {
            continue;
        }

        let mut slice: &[u8] = &chunk;
        if overlap_pos < expected_overlap.len() {
            let need = (expected_overlap.len() - overlap_pos).min(slice.len());
            if slice[..need] != expected_overlap[overlap_pos..overlap_pos + need] {
                return Err(CoreError::RemoteChanged(
                    "in-session retry overlap bytes mismatched local .part file".into(),
                ));
            }
            overlap_pos += need;
            slice = &slice[need..];
            if overlap_pos == expected_overlap.len() {
                expected_overlap.clear();
            }
            if slice.is_empty() {
                continue;
            }
        }

        // Validate active lease generation and dynamic segment bounds before writing.
        let (max_write, write_offset) = {
            let in_flight = ctx.in_flight.lock().await;
            if in_flight.get(&seg.index) != Some(&lease_gen) {
                return Err(CoreError::Internal(
                    "segment lease superseded before write".into(),
                ));
            }
            let segs = ctx.shared_segs.lock().await;
            let Some(live) = segs.iter().find(|s| s.index == seg.index) else {
                return Err(CoreError::Internal("segment missing before write".into()));
            };
            seg.end = live.end;
            let offset = seg.current_offset();
            if offset < live.start {
                return Err(CoreError::Internal(
                    "segment write offset before lease start".into(),
                ));
            }
            let rem = live.end.map(|e| (e + 1).saturating_sub(offset));
            (rem, offset)
        };

        let to_write = match max_write {
            Some(0) => {
                seg.completed = true;
                break;
            }
            Some(rem) => slice.len().min(rem as usize),
            None => slice.len(),
        };
        if let Some(end) = seg.end
            && write_offset + to_write as u64 > end + 1
        {
            return Err(CoreError::Internal(
                "segment write would exceed exclusive end".into(),
            ));
        }

        ctx.engine.inner.global_limiter.acquire(to_write).await;
        ctx.queue_limiter.acquire(to_write).await;
        ctx.per_dl_limiter.acquire(to_write).await;

        file.write_all(&slice[..to_write])?;
        seg.downloaded += to_write as u64;
        ctx.progress_bytes
            .fetch_add(to_write as u64, Ordering::Relaxed);

        let seg_done = {
            let mut segs = ctx.shared_segs.lock().await;
            if let Some(live) = segs.iter_mut().find(|s| s.index == seg.index) {
                live.downloaded = seg.downloaded;
                let done = live.is_done();
                if done {
                    live.completed = true;
                }
                done
            } else {
                true
            }
        };

        let should_checkpoint = {
            let mut gate = ctx.checkpoint_gate.lock().await;
            gate.dirty_bytes += to_write as u64;
            gate.dirty_bytes >= CHECKPOINT_BYTES || gate.last_flush.elapsed() >= CHECKPOINT_INTERVAL
        };
        if should_checkpoint {
            // Durability (snapshot -> sync -> commit) is enforced inside
            // flush_checkpoint; the caller-side sync here was a redundant
            // second fsync per checkpoint.
            file.flush()?;
            flush_checkpoint(ctx, false, &file).await?;
        }

        let maybe_emit = {
            let mut clock = ctx.progress_clock.lock().await;
            if clock.elapsed() >= PROGRESS_INTERVAL {
                let secs = clock.elapsed().as_secs_f64().max(0.001);
                let agg_bytes = ctx.progress_bytes.swap(0, Ordering::Relaxed);
                *clock = Instant::now();
                Some((agg_bytes as f64 / secs) as u64)
            } else {
                None
            }
        };
        if let Some(speed_bps) = maybe_emit {
            let total_dl = {
                let segs = ctx.shared_segs.lock().await;
                total_downloaded(&segs)
            };
            let _ = ctx.engine.inner.events.send(EngineEvent::Progress {
                id: ctx.id,
                state: DownloadState::Downloading,
                downloaded_bytes: total_dl,
                total_bytes: ctx.total_bytes,
                speed_bps,
            });
        }

        if seg_done {
            seg.completed = true;
            break;
        }
    }

    // Check unknown-length stream finished cleanly.
    if seg.end.is_none() {
        seg.completed = true;
        let mut segs = ctx.shared_segs.lock().await;
        if let Some(live) = segs.iter_mut().find(|s| s.index == seg.index) {
            live.completed = true;
        }
    }

    file.flush()?;
    flush_checkpoint(ctx, true, &file).await?;

    // A stream that ends cleanly (no reqwest error) before the segment range
    // is complete must not be reported as success: run_worker would reclaim
    // the same incomplete segment immediately, forever, with attempt reset
    // and no delay (and a full restart from 0 without Range support). Surface
    // a retryable error so the bounded retry/backoff path applies. The flush
    // above already checkpointed the progress made.
    if !seg.completed
        && let Some(end) = seg.end
        && seg.current_offset() <= end
    {
        return Err(CoreError::NetworkTimeout(
            "server closed the stream before the segment range was complete".into(),
        ));
    }
    Ok(())
}

/// Sleeps unless the download's control signal leaves `Run` (pause/cancel),
/// so long waits (429 Retry-After, retry backoff) stay responsive.
async fn sleep_unless_controlled(ctrl_rx: &watch::Receiver<ControlSignal>, duration: Duration) {
    let mut rx = ctrl_rx.clone();
    if *rx.borrow() != ControlSignal::Run {
        return;
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => {}
        _ = rx.changed() => {}
    }
}

async fn flush_checkpoint(
    ctx: &WorkerContext,
    force: bool,
    file: &std::fs::File,
) -> Result<(), CoreError> {
    // Serialize snapshot -> sync -> commit across workers: without this, a
    // worker whose sync is slow could commit an older snapshot after a newer
    // one, regressing checkpointed progress in the DB.
    let _checkpoint_guard = ctx.checkpoint_lock.lock().await;
    {
        // Claim the checkpoint slot up front (resetting the gate) so concurrent
        // workers do not all stampede into redundant sync+commit cycles. The
        // durability ordering below (snapshot -> sync -> DB commit) is
        // unaffected by when the gate is claimed.
        let mut gate = ctx.checkpoint_gate.lock().await;
        if !force
            && gate.dirty_bytes < CHECKPOINT_BYTES
            && gate.last_flush.elapsed() < CHECKPOINT_INTERVAL
        {
            return Ok(());
        }
        gate.dirty_bytes = 0;
        gate.last_flush = Instant::now();
    }
    // Durability ordering: snapshot FIRST, then sync the .part file, then
    // commit the snapshot to SQLite. Syncing before the snapshot (the old
    // order) lets other workers' post-sync writes/updates be snapshotted and
    // checkpointed before their bytes are durable -- after a power cut the
    // DB would claim bytes the file does not have. Snapshot-first is the
    // safe direction: writes landing during the sync are durable but simply
    // absent from the snapshot, and resume re-fetches from the DB offset.
    let snapshot = ctx.shared_segs.lock().await.clone();
    // Sync via the worker's own open handle (the actual inode being written),
    // never by reopening the pathname: a missing/replaced .part must fail the
    // checkpoint instead of committing progress for bytes not on disk.
    // sync_data flushes the inode's dirty pages regardless of which worker
    // handle wrote them, so one sync covers every worker's writes.
    file.sync_data()?;
    let dl = total_downloaded(&snapshot);
    ctx.engine
        .inner
        .db
        .checkpoint_segments(ctx.id, dl, snapshot)
        .await
}

fn is_retryable(err: &CoreError) -> bool {
    matches!(err, CoreError::NetworkTimeout(_) | CoreError::Internal(_))
}

fn retry_backoff(attempt: u32, _hint: Option<Duration>) -> Duration {
    let base_ms = 250u64.saturating_mul(1u64 << attempt.min(6));
    let mut rnd = [0u8; 2];
    let _ = getrandom::fill(&mut rnd);
    let jitter_ms = u64::from(u16::from_le_bytes(rnd)) % 250;
    Duration::from_millis((base_ms + jitter_ms).min(15_000))
}

/// Removes `{part}.recovered*` preservation artifacts for a download whose
/// .part file is going away (cancel) or has completed (rename to final). A
/// recovered file is only preserved while the download may still resume
/// from it; terminal states must not leave orphaned copies behind.
fn cleanup_recovery_files(part_path: &Path) {
    let (Some(parent), Some(file_name)) = (part_path.parent(), part_path.file_name()) else {
        return;
    };
    let prefix = format!("{}.recovered", file_name.to_string_lossy());
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Exact recovery names only: ".recovered" or ".recovered-<digits>".
            // A looser prefix match could delete unrelated user files that
            // merely share the prefix.
            let is_recovery = match name.strip_prefix(&prefix) {
                Some("") => true,
                Some(rest) => rest.strip_prefix('-').is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                }),
                None => false,
            };
            if is_recovery {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn make_part_path(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

fn open_part_file_safe(
    path: &Path,
    create_new: bool,
    truncate: bool,
) -> Result<std::fs::File, CoreError> {
    if !create_new
        && let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(CoreError::PermissionDenied(
            "refusing to open symlink .part path".into(),
        ));
    }

    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true);
    if create_new {
        opts.create_new(true);
    } else if truncate {
        opts.truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path).map_err(CoreError::from_io)
}

fn reserve_part_file(
    out_dir: &Path,
    initial_final: &Path,
    filename: &str,
    conflict_mode: ConflictMode,
) -> Result<(PathBuf, PathBuf, std::fs::File), CoreError> {
    let mut candidate = initial_final.to_path_buf();
    for attempt in 0..=100u32 {
        let part_path = make_part_path(&candidate);
        match open_part_file_safe(&part_path, true, false) {
            Ok(file) => return Ok((candidate, part_path, file)),
            Err(err) if conflict_mode == ConflictMode::AutoRename => {
                if attempt == 100 {
                    return Err(err);
                }
                let next_name = format!(
                    "{} ({})",
                    filename
                        .rsplit_once('.')
                        .map(|(s, _)| s)
                        .unwrap_or(filename),
                    attempt + 1
                );
                let with_ext = match filename.rsplit_once('.') {
                    Some((_, ext)) => format!("{next_name}.{ext}"),
                    None => next_name,
                };
                if let Some(next_path) =
                    resolve_safe_output_path(out_dir, &with_ext, conflict_mode)?
                {
                    candidate = next_path;
                } else {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
    Err(CoreError::Internal("failed to reserve .part file".into()))
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> Result<(), CoreError> {
    if let Some(parent) = path.parent() {
        let dir = std::fs::File::open(parent)?;
        dir.sync_all()?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn sync_parent_dir(_path: &Path) -> Result<(), CoreError> {
    Ok(())
}

/// Safely unlinks a direct regular non-symlink child file inside `out_dir`.
/// On Unix uses `open(O_DIRECTORY | O_NOFOLLOW)` + `unlinkat` to prevent ancestor symlink swaps.
#[cfg(unix)]
#[allow(unsafe_code)]
fn safe_unlink_in_dir(out_dir: &Path, target: &Path) -> Result<(), CoreError> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    if target.parent() != Some(out_dir) {
        return Ok(());
    }
    let Some(name) = target.file_name() else {
        return Ok(());
    };
    let dir_c = CString::new(out_dir.as_os_str().as_bytes())
        .map_err(|_| CoreError::InvalidRequest("invalid output directory path".into()))?;
    let name_c = CString::new(name.as_bytes())
        .map_err(|_| CoreError::InvalidRequest("invalid filename".into()))?;
    // SAFETY: `dir_c` is NUL-terminated; O_DIRECTORY|O_NOFOLLOW|O_RDONLY opens only a real directory.
    let dir_fd = unsafe {
        libc::open(
            dir_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == std::io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(CoreError::from_io(err))
        };
    }
    // SAFETY: `dir_fd` is a valid open directory descriptor and `name_c` is NUL-terminated.
    let rc = unsafe { libc::unlinkat(dir_fd, name_c.as_ptr(), 0) };
    let err = if rc != 0 {
        Some(std::io::Error::last_os_error())
    } else {
        None
    };
    // SAFETY: `dir_fd` is owned solely by this function and closed once.
    unsafe {
        libc::close(dir_fd);
    }
    if let Some(e) = err
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(CoreError::from_io(e));
    }
    Ok(())
}

#[cfg(not(unix))]
fn safe_unlink_in_dir(out_dir: &Path, target: &Path) -> Result<(), CoreError> {
    if let (Ok(canon_dir), Ok(meta)) = (
        std::fs::canonicalize(out_dir),
        std::fs::symlink_metadata(target),
    ) && meta.file_type().is_file()
        && !meta.file_type().is_symlink()
        && let Ok(canon_target) = std::fs::canonicalize(target)
        && canon_target.parent() == Some(canon_dir.as_path())
    {
        std::fs::remove_file(&canon_target)?;
    }
    Ok(())
}

fn build_http_client(config: &EngineConfig) -> Result<Client, CoreError> {
    let mut builder = Client::builder()
        // Explicit .http1_only() prevents Cargo feature unification from turning HTTP/2 back on!
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(config.connect_timeout)
        .read_timeout(config.read_timeout);

    if let Some(ref proxy_url) = config.proxy_url {
        let proxy = Proxy::all(proxy_url).map_err(|e| CoreError::InvalidRequest(e.to_string()))?;
        builder = builder.proxy(proxy);
    }

    builder
        .build()
        .map_err(|e| CoreError::Internal(format!("failed to build HTTP client: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::UnavailableKeyProvider;
    use std::collections::HashMap;

    /// Regression for the checkpoint durability race: flush_checkpoint must
    /// sync the .part file BEFORE committing the snapshot to SQLite. With an
    /// un-syncable part path (a directory), the checkpoint must fail and the
    /// snapshot's segment progress must NOT reach the DB. The old order
    /// (sync, then snapshot+commit) committed first and reported success.
    #[tokio::test]
    async fn flush_checkpoint_fails_without_committing_when_sync_fails() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = EngineConfig::new(dir.path().join("data"), dir.path().join("downloads"));
        let engine =
            DownloadEngine::open_with_auth(cfg, AuthStore::from_provider(&UnavailableKeyProvider))
                .unwrap();
        // A real DB row (probe to a dead port fails fast and leaves it).
        let id = engine
            .add_download(AddDownloadOptions::simple(
                "http://127.0.0.1:1/file.bin".to_string(),
            ))
            .await
            .unwrap();

        let ctx = WorkerContext {
            engine,
            id,
            base_url: Url::parse("http://127.0.0.1:1/file.bin").unwrap(),
            auth: AuthBlob {
                url: "http://127.0.0.1:1/file.bin".to_string(),
                headers: BTreeMap::new(),
                cookies: None,
                referer: None,
                user_agent: None,
                adaptive: None,
            },
            // A directory: opening it read+write for sync must fail.
            part_path: dir.path().to_path_buf(),
            supports_range: true,
            total_bytes: Some(100),
            etag: None,
            last_modified: None,
            server_date: None,
            shared_segs: Arc::new(Mutex::new(vec![SegmentRecord {
                index: 0,
                start: 0,
                end: Some(99),
                downloaded: 50,
                completed: false,
            }])),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            next_lease_gen: Arc::new(AtomicU64::new(1)),
            next_seg_index: Arc::new(StdMutex::new(1)),
            queue_limiter: SpeedLimiter::new(0),
            per_dl_limiter: SpeedLimiter::new(0),
            checkpoint_gate: Arc::new(Mutex::new(CheckpointState {
                last_flush: Instant::now(),
                dirty_bytes: 0,
            })),
            checkpoint_lock: Arc::new(Mutex::new(())),
            progress_bytes: Arc::new(AtomicU64::new(0)),
            progress_clock: Arc::new(Mutex::new(Instant::now())),
            ctrl_rx: watch::channel(ControlSignal::Run).1,
            min_segment_size: 64 * 1024,
        };

        // Failure injection differs by platform: on Windows, syncing a
        // directory handle fails; on Unix fsync(dir) succeeds, so there we
        // assert the success/commit path with a real file handle instead.
        #[cfg(windows)]
        {
            // Opening a directory fails on Windows; the NUL device opens fine
            // but FlushFileBuffers on it fails, injecting the sync error.
            let dir_handle = std::fs::File::open("NUL").unwrap();
            let result = flush_checkpoint(&ctx, true, &dir_handle).await;
            assert!(
                result.is_err(),
                "checkpoint must fail when the .part file cannot be synced, got {result:?}"
            );
            let rec = ctx.engine.get(id).await.unwrap().expect("download row");
            assert!(
                rec.segments.iter().all(|s| s.downloaded != 50),
                "unsynced snapshot must not be committed to the DB, segments: {:?}",
                rec.segments
            );
        }
        #[cfg(not(windows))]
        {
            let part = dir.path().join("x.part");
            std::fs::write(&part, vec![0u8; 100]).unwrap();
            let handle = std::fs::File::open(&part).unwrap();
            let result = flush_checkpoint(&ctx, true, &handle).await;
            assert!(
                result.is_ok(),
                "checkpoint with a syncable handle must succeed, got {result:?}"
            );
            let rec = ctx.engine.get(id).await.unwrap().expect("download row");
            assert!(
                rec.segments.iter().any(|s| s.downloaded == 50),
                "synced snapshot must be committed to the DB, segments: {:?}",
                rec.segments
            );
        }
    }

    #[tokio::test]
    async fn adaptive_cancel_beats_pause_and_resume_defers_while_pausing() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = EngineConfig::new(dir.path().join("data"), dir.path().join("out"));
        let engine = DownloadEngine::open_with_auth(
            cfg,
            AuthStore::from_provider(&crate::auth::MemoryKeyProvider::random().unwrap()),
        )
        .unwrap();

        // Case 1: Pause followed immediately by Cancel -> pause_adaptive_finished yields Canceled.
        let (id1, _rx1) = engine
            .register_adaptive_job(
                "https://example.com/1",
                "one.mp4",
                &dir.path().join("out"),
                false,
            )
            .await
            .unwrap();
        let stage1 = dir.path().join("out").join(format!(".afflux-stage-{id1}"));
        std::fs::create_dir_all(&stage1).unwrap();
        engine.pause(id1).await.unwrap();
        engine.cancel(id1).await.unwrap();
        assert_eq!(
            engine.pause_adaptive_finished(id1).await,
            AdaptivePauseOutcome::Canceled
        );
        assert_eq!(
            engine.get(id1).await.unwrap().unwrap().state,
            DownloadState::Canceled
        );
        assert!(!stage1.exists());

        // Case 2: Pause followed immediately by Resume -> Deferred, then ResumePending.
        let (id2, _rx2) = engine
            .register_adaptive_job(
                "https://example.com/2",
                "two.mp4",
                &dir.path().join("out"),
                false,
            )
            .await
            .unwrap();
        engine.pause(id2).await.unwrap();
        assert!(matches!(
            engine.begin_adaptive_resume(id2).await.unwrap(),
            AdaptiveResumeStart::Deferred
        ));
        assert_eq!(
            engine.pause_adaptive_finished(id2).await,
            AdaptivePauseOutcome::ResumePending
        );
        assert!(matches!(
            engine.begin_adaptive_resume(id2).await.unwrap(),
            AdaptiveResumeStart::Started(_, _)
        ));

        engine.shutdown().await;
    }
}
