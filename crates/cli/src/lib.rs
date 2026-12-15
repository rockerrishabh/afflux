pub use afflux_core::{DownloadOptions, DownloadOutcome};
use afflux_core::{
    EngineError, SegmentedDownloadRequest, build_http1_client, finalize_intent, probe,
    resolve_authorized_destination, resume_segmented, sanitize_filename,
};
use afflux_domain::{DownloadId, Generation, JobState};
use afflux_ipc::{DataDirLock, LockError};
use afflux_store::{JobSummary, Store, StoreError};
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
    #[error("{0}")]
    Message(String),
}

/// Data directory holding `afflux.db` and the staging `.part` files.
#[must_use]
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AFFLUX_DATA_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA")
            && !local.trim().is_empty()
        {
            return PathBuf::from(local).join("afflux");
        }
    }
    #[cfg(not(windows))]
    {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("afflux");
        }
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("afflux");
    }
    PathBuf::from(".afflux")
}

/// Default destination directory for new downloads.
#[must_use]
pub fn download_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AFFLUX_DOWNLOAD_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME"))
        && !home.trim().is_empty()
    {
        let downloads = PathBuf::from(home).join("Downloads");
        if downloads.is_dir() {
            return downloads;
        }
    }
    data_dir().join("downloads")
}

/// Opens the store without taking the single-owner lock (read-only commands such as `list`).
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    pub finalized: usize,
    pub stale_paused: usize,
}

/// Startup recovery: finish pending finalization intents and mark jobs left in
/// `Downloading` by a dead process as `Paused` (standalone mode has no live daemon).
/// A failing intent is quarantined (warned, left `Finalizing` for a later retry)
/// so one poisoned intent cannot brick every other command.
pub fn reconcile(store: &mut Store) -> Result<ReconcileReport, CliError> {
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

/// Resolves a sanitized filename inside `dir`, renaming (`name (1).ext`) on collision.
pub fn resolve_unique_destination(dir: &Path, filename: &str) -> Result<PathBuf, CliError> {
    std::fs::create_dir_all(dir)?;
    let candidate = resolve_authorized_destination(dir, filename)
        .map_err(|e| CliError::Message(e.to_string()))?;
    if !candidate.exists() {
        return Ok(candidate);
    }
    let stem = candidate
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    let ext = candidate
        .extension()
        .map(|s| s.to_string_lossy().into_owned());
    for n in 1..10000u32 {
        let name = match &ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let next = dir.join(&name);
        if !next.exists() {
            return Ok(next);
        }
    }
    Err(CliError::Message(
        "no available destination filename".to_owned(),
    ))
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
}

pub async fn add_download(
    store: &mut Store,
    data_dir: &Path,
    req: &AddRequest,
    opts: &mut DownloadOptions,
) -> Result<(JobView, DownloadOutcome), CliError> {
    let download_id = store.allocate_download_id()?;
    let client = build_http1_client()?;
    let probed = probe(&client, &req.url).await?;
    let raw_name = req
        .name
        .clone()
        .or_else(|| probed.filename_hint.clone())
        .unwrap_or_else(|| format!("afflux-{}.bin", download_id.0));
    let filename =
        sanitize_filename(&raw_name).unwrap_or_else(|_| format!("afflux-{}.bin", download_id.0));
    let dir = req.dir.clone().unwrap_or_else(download_dir);
    let destination_path = resolve_unique_destination(&dir, &filename)?;
    let staging_path = data_dir
        .join("staging")
        .join(format!("{}.part", download_id.0));
    if let Some(parent) = staging_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    install_progress(opts, download_id);
    let outcome = afflux_core::download_segmented(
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
    .await?;
    Ok((job_view(store, download_id)?, outcome))
}

pub async fn resume_download(
    store: &mut Store,
    download_id: DownloadId,
    opts: &mut DownloadOptions,
) -> Result<(JobView, DownloadOutcome), CliError> {
    install_progress(opts, download_id);
    let client = build_http1_client()?;
    let outcome = resume_segmented(&client, store, download_id, opts).await?;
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
