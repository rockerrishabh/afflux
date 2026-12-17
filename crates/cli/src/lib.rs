pub use afflux_core::{DownloadOptions, DownloadOutcome};
use afflux_core::{
    EngineError, SegmentedDownloadRequest, build_http1_client_with, parse_header_pairs_json,
    probe_with, resolve_unique_destination, resume_segmented, sanitize_filename,
};
use afflux_domain::{
    DownloadId, Generation, JobState, RepresentationIdentity, SegmentId, SegmentLease,
};
use afflux_ipc::{DataDirLock, LockError};
pub use afflux_ipc::{daemon_endpoint, data_dir, download_dir};
pub use afflux_service::{ReconcileReport, reconcile};
use afflux_store::{JobSummary, NewHttpJob, Store, StoreError, origin_of_url};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CliError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Lock(#[from] LockError),
    #[error("service error: {0}")]
    Service(#[from] afflux_service::ServiceError),
    #[error("{0}")]
    Message(String),
}

pub fn open_store() -> Result<(Store, PathBuf), CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let store = Store::open(&dir.join("afflux.db"))?;
    Ok((store, dir))
}

/// Opens the store holding the exclusive data-dir lock (all mutating commands and `affluxd`).
/// The lock is non-blocking: a second owner fails immediately with `LockError::AlreadyOwned`.
pub fn open_store_exclusive() -> Result<(Store, PathBuf, DataDirLock), CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let lock = DataDirLock::try_acquire(&dir)?;
    let store = Store::open(&dir.join("afflux.db"))?;
    Ok((store, dir, lock))
}

#[must_use]
pub fn state_str(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "Queued",
        JobState::Probing => "Probing",
        JobState::Downloading => "Downloading",
        JobState::Verifying => "Verifying",
        JobState::Finalizing => "Finalizing",
        JobState::Complete => "Complete",
        JobState::Pausing => "Pausing",
        JobState::Paused => "Paused",
        JobState::RetryScheduled => "RetryScheduled",
        JobState::WaitingForNetwork => "WaitingForNetwork",
        JobState::WaitingForCredentials => "WaitingForCredentials",
        JobState::WaitingForAndroidOs(_) => "WaitingForAndroidOs",
        JobState::DestinationConflict => "DestinationConflict",
        JobState::Failed => "Failed",
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct JobView {
    pub id: u64,
    pub state: String,
    pub generation: u64,
    pub url: String,
    pub total_len: Option<u64>,
    pub bytes_committed: u64,
    pub staging_path: String,
    pub destination_path: String,
}

impl From<&JobSummary> for JobView {
    fn from(s: &JobSummary) -> Self {
        Self {
            id: s.download_id.0,
            state: state_str(s.state).to_owned(),
            generation: s.generation.0,
            url: s.url.clone(),
            total_len: s.total_len,
            bytes_committed: s.bytes_committed,
            staging_path: s.staging_path.clone(),
            destination_path: s.destination_path.clone(),
        }
    }
}

pub fn job_view(store: &Store, download_id: DownloadId) -> Result<JobView, CliError> {
    store
        .list_jobs()?
        .iter()
        .find(|s| s.download_id == download_id)
        .map(JobView::from)
        .ok_or_else(|| CliError::Message(format!("job {download_id:?} not found")))
}

/// Fills transport options from `AFFLUX_PROXY_URL` /
/// `AFFLUX_REQUEST_HEADERS` when the caller did not set them explicitly
/// (direct CLI mode; daemon/desktop use `RetryPolicy::from_env`).
fn apply_env_transport(opts: &mut DownloadOptions) {
    if opts.proxy_url.is_none()
        && let Ok(proxy) = std::env::var("AFFLUX_PROXY_URL")
        && !proxy.trim().is_empty()
    {
        opts.proxy_url = Some(proxy.trim().to_owned());
    }
    if opts.ip_family == afflux_core::IpFamily::Any
        && let Ok(raw) = std::env::var("AFFLUX_IP_FAMILY")
    {
        opts.ip_family = afflux_core::IpFamily::parse(&raw);
    }
    if opts.request_headers.is_empty()
        && let Ok(raw) = std::env::var("AFFLUX_REQUEST_HEADERS")
        && !raw.trim().is_empty()
    {
        match parse_header_pairs_json(&raw) {
            Ok(pairs) => opts.request_headers = pairs,
            Err(e) => eprintln!("warning: ignoring AFFLUX_REQUEST_HEADERS: {e}"),
        }
    }
}

fn install_progress(opts: &mut DownloadOptions, download_id: DownloadId) {
    if opts.on_progress.is_some() {
        return;
    }
    opts.on_progress = Some(Arc::new(move |bytes, total| match total {
        Some(total) if total > 0 => {
            eprintln!("#{download_id} {}%", bytes.saturating_mul(100) / total)
        }
        _ => eprintln!("#{download_id} {bytes} bytes"),
    }));
}

pub struct AddRequest {
    pub url: String,
    pub dir: Option<PathBuf>,
    pub name: Option<String>,
    pub rate_limit_bps: Option<u64>,
    pub expected_hash: Option<(afflux_core::HashKind, String)>,
    /// Per-download request headers; sealed at rest before transfer and
    /// purged on completion (see service vault). Explicit CLI `--header`
    /// values win over `AFFLUX_REQUEST_HEADERS` env headers.
    pub headers: Vec<(String, String)>,
}

pub async fn add_download(
    store: &mut Store,
    data_dir: &Path,
    req: &AddRequest,
    opts: &mut DownloadOptions,
) -> Result<(JobView, DownloadOutcome), CliError> {
    let download_id = store.allocate_download_id()?;
    if !req.headers.is_empty() {
        // Explicit --header values win over env headers.
        opts.request_headers = req.headers.clone();
    }
    apply_env_transport(opts);
    let client = build_http1_client_with(opts.proxy_url.as_deref(), opts.ip_family)?;
    let probed = probe_with(
        &client,
        &req.url,
        &opts.request_headers,
        opts.proxy_url.as_deref(),
        opts.ip_family,
    )
    .await?;
    let raw_name = req
        .name
        .clone()
        .or_else(|| probed.filename_hint.clone())
        .unwrap_or_else(|| format!("afflux-{}.bin", download_id.0));
    let filename =
        sanitize_filename(&raw_name).unwrap_or_else(|_| format!("afflux-{}.bin", download_id.0));
    let dir = req.dir.clone().unwrap_or_else(download_dir);
    let destination_path = resolve_unique_destination(&dir, &filename)
        .map_err(|e| CliError::Message(e.to_string()))?;
    let staging_path = data_dir
        .join("staging")
        .join(format!("{}.part", download_id.0));
    if let Some(parent) = staging_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    install_progress(opts, download_id);
    if opts.rate_limiter.is_none() {
        opts.rate_limiter = req
            .rate_limit_bps
            .filter(|rate| *rate > 0)
            .map(|rate| Arc::new(afflux_core::TokenBucket::new(rate)));
    }
    if opts.expected_hash.is_none() {
        opts.expected_hash = req.expected_hash.clone();
    }
    let outcome = if opts.request_headers.is_empty() {
        afflux_core::download_segmented(
            &client,
            store,
            &SegmentedDownloadRequest {
                download_id,
                generation: Generation(1),
                url: &req.url,
                staging_path: &staging_path,
                destination_path: &destination_path,
                segments_count: opts.segments_count,
                per_origin_limit: opts.per_origin_limit,
            },
            opts,
        )
        .await?
    } else {
        // Seal headers before transfer: placeholder row first (FK), then
        // resume repartitions it from the probe and loads the secret.
        let (key, key_id) =
            afflux_service::load_or_init_master_key(store, data_dir).map_err(CliError::Message)?;
        let identity = RepresentationIdentity {
            etag: None,
            last_modified: None,
            total_len: None,
        };
        let segments = [SegmentLease {
            download_id,
            segment_id: SegmentId(0),
            generation: Generation(1),
            start: 0,
            end_exclusive: afflux_core::UNBOUNDED_END,
            committed_cursor: 0,
        }];
        store.create_http_job(&NewHttpJob {
            download_id,
            generation: Generation(1),
            url: &req.url,
            identity: &identity,
            expected_hash: opts
                .expected_hash
                .as_ref()
                .map(|(kind, hex)| (kind.as_str(), hex.as_str())),
            staging_path: &staging_path.to_string_lossy(),
            destination_path: &destination_path.to_string_lossy(),
            segments: &segments,
        })?;
        store.put_download_headers(
            &key,
            key_id,
            download_id,
            &origin_of_url(&req.url),
            &opts.request_headers,
        )?;
        afflux_core::resume_segmented(&client, store, download_id, opts).await?
    };
    if matches!(outcome, DownloadOutcome::Completed(_)) {
        let _ = store.delete_download_headers(download_id);
    }
    Ok((job_view(store, download_id)?, outcome))
}

pub async fn resume_download(
    store: &mut Store,
    data_dir: &Path,
    download_id: DownloadId,
    url_override: Option<&str>,
    opts: &mut DownloadOptions,
) -> Result<(JobView, DownloadOutcome), CliError> {
    if let Some(url) = url_override {
        store.set_http_url(download_id, url)?;
    }
    if let Some(stored) = store.load_job(download_id)? {
        store.set_auto_resume(download_id, stored.generation, true)?;
    }
    install_progress(opts, download_id);
    apply_env_transport(opts);
    // Sealed per-download headers win over env headers; fail closed when
    // present but unopenable.
    if store.has_download_headers(download_id)? {
        let (key, key_id) =
            afflux_service::load_or_init_master_key(store, data_dir).map_err(CliError::Message)?;
        opts.request_headers = store
            .load_download_headers(&key, key_id, download_id)?
            .unwrap_or_default();
    }
    let client = build_http1_client_with(opts.proxy_url.as_deref(), opts.ip_family)?;
    let outcome = resume_segmented(&client, store, download_id, opts).await?;
    if matches!(outcome, DownloadOutcome::Completed(_)) {
        let _ = store.delete_download_headers(download_id);
    }
    Ok((job_view(store, download_id)?, outcome))
}

pub fn pause_job(store: &mut Store, download_id: DownloadId) -> Result<JobView, CliError> {
    let stored = store
        .load_job(download_id)?
        .ok_or_else(|| CliError::Message(format!("job {download_id:?} not found")))?;
    if stored.state == JobState::Complete {
        return Err(CliError::Message(format!(
            "job {} is already complete",
            download_id.0
        )));
    }
    store.set_job_state(download_id, stored.generation, JobState::Paused)?;
    store.set_auto_resume(download_id, stored.generation, false)?;
    job_view(store, download_id)
}

pub fn remove_job(store: &mut Store, download_id: DownloadId) -> Result<JobView, CliError> {
    let stored = store
        .load_job(download_id)?
        .ok_or_else(|| CliError::Message(format!("job {download_id:?} not found")))?;
    let view = job_view(store, download_id)?;
    store.delete_job(download_id)?;
    let _ = std::fs::remove_file(&stored.staging_path);
    Ok(view)
}

pub fn list_jobs(store: &Store) -> Result<Vec<JobView>, CliError> {
    Ok(store.list_jobs()?.iter().map(JobView::from).collect())
}
