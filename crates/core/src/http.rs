pub use crate::finalize::{HashKind, compute_hash_file, finalize_intent};
pub use crate::probe::{
    ProbeResult, build_http1_client, build_http1_client_with, build_http2_client,
    build_http2_client_with, parse_header_pairs_json, probe, probe_with,
};
use crate::probe::{apply_request_headers, effective_client};
use crate::rate_limit::TokenBucket;
use crate::storage::{FencedWriter, OsFileTarget, WriterError};
use afflux_domain::http::{
    HttpRangeResponse, RepresentationIdentity, ResumeDecision, evaluate_ranged_response,
};
use afflux_domain::segment::partition_static;
use afflux_domain::{
    CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState, SegmentLease,
};
use afflux_store::{NewHttpJob, Store, StoreError};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE,
    LAST_MODIFIED, RANGE,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Semaphore;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("writer error: {0}")]
    Writer(#[from] WriterError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("server representation invalidated: {0}")]
    RepresentationInvalidated(String),
    #[error("unexpected response status {0}")]
    UnexpectedStatus(u16),
    #[error("checksum mismatch")]
    ChecksumMismatch,
    #[error("insufficient free space: needed {needed} bytes, available {available} bytes")]
    InsufficientSpace { needed: u64, available: u64 },
    #[error("download paused")]
    Paused,
    #[error("stall timeout after {0:?} without data")]
    Stalled(Duration),
    #[error("job not found: {0:?}")]
    JobNotFound(afflux_domain::DownloadId),
}

/// Sentinel `end_exclusive` for unknown-length single-stream segments.
pub const UNBOUNDED_END: u64 = i64::MAX as u64;

pub type ProgressCallback = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// A cursor-commit request handed to the service actor (see
/// `DownloadOptions::cursor_sink`). The receiver commits through its
/// single writer connection and replies on the included oneshot.
pub struct CursorCommit {
    pub download_id: afflux_domain::DownloadId,
    pub generation: afflux_domain::Generation,
    pub updates: Vec<(afflux_domain::SegmentId, u64)>,
    pub reply: tokio::sync::oneshot::Sender<Result<(), EngineError>>,
}

/// Channel type for cursor commits. When set on `DownloadOptions`,
/// checkpoint snapshots are handed to the sink (awaited asynchronously)
/// instead of committing through the engine's own `Store` connection —
/// the service actor uses this to serialize all cursor commits through
/// its single writer connection.
pub type CursorSink = tokio::sync::mpsc::Sender<CursorCommit>;

#[derive(Clone)]
pub struct DownloadOptions {
    pub segments_count: u32,
    pub per_origin_limit: usize,
    pub checkpoint_interval: Duration,
    pub stall_timeout: Duration,
    /// Per-download body-read rate limit (bytes/second).
    pub rate_limiter: Option<Arc<TokenBucket>>,
    /// Global body-read rate limit shared across downloads (bytes/second).
    pub global_limiter: Option<Arc<TokenBucket>>,
    /// Per-connection (per-segment) rate limit in bytes/second; each segment
    /// task gets its own bucket at this rate.
    pub connection_rate_bps: Option<u64>,
    /// Expected content hash verified (streaming) after download, before finalize.
    pub expected_hash: Option<(HashKind, String)>,
    /// Force the ALPN-negotiated HTTP/2 client instead of HTTP/1.1.
    /// HTTP/1.1 remains the default; servers explicitly rejecting it (505)
    /// automatically switch via `ProbeResult::requires_http2`.
    pub force_http2: bool,
    /// Proxy URL for internally-built clients (HTTP/2 fallback). The
    /// primary client is caller-built; callers should build it with the
    /// same proxy via `build_http*_client_with`. Supports credentials in
    /// URL userinfo (never logged).
    pub proxy_url: Option<String>,
    /// Extra request headers (e.g. Authorization, Cookie) sent on probe
    /// and segment requests. Engine-managed headers are rejected by
    /// `parse_header_pairs_json` at config edges. Values are secrets —
    /// never log them.
    pub request_headers: Vec<(String, String)>,
    /// Optional cursor-commit sink (see `CursorSink`); `None` commits
    /// directly through the engine's own store connection.
    pub cursor_sink: Option<CursorSink>,
    /// Async progress channel (bytes_committed, total_len); lossy try_send.
    pub progress_tx: Option<tokio::sync::mpsc::Sender<(u64, Option<u64>)>>,
    pub cancel: Arc<AtomicBool>,
    pub on_progress: Option<ProgressCallback>,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            segments_count: 8,
            per_origin_limit: 8,
            checkpoint_interval: Duration::from_secs(1),
            stall_timeout: Duration::from_secs(30),
            rate_limiter: None,
            global_limiter: None,
            connection_rate_bps: None,
            expected_hash: None,
            force_http2: false,
            proxy_url: None,
            request_headers: Vec::new(),
            cursor_sink: None,
            progress_tx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            on_progress: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadOutcome {
    Completed(u64),
    Paused(u64),
    DestinationConflict(u64),
}

impl DownloadOutcome {
    #[must_use]
    pub fn bytes(self) -> u64 {
        match self {
            Self::Completed(b) | Self::Paused(b) | Self::DestinationConflict(b) => b,
        }
    }
}

fn failpoint_hit(name: &str) -> bool {
    std::env::var("AFFLUX_FAILPOINT").ok().as_deref() == Some(name)
}

pub(crate) fn parse_content_range(val: &str) -> Option<(u64, u64, u64)> {
    let rest = val.strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    Some((
        start_s.parse().ok()?,
        end_s.parse().ok()?,
        total_part.parse().ok()?,
    ))
}

pub(crate) fn extract_identity(
    headers: &reqwest::header::HeaderMap,
    content_range_total: Option<u64>,
) -> RepresentationIdentity {
    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let total_len = content_range_total.or_else(|| {
        headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
    });
    RepresentationIdentity {
        etag,
        last_modified,
        total_len,
    }
}

pub async fn probe_representation(
    client: &reqwest::Client,
    url: &str,
) -> Result<(RepresentationIdentity, bool), EngineError> {
    let result = probe(client, url).await?;
    Ok((result.identity, result.accepts_ranges))
}

pub struct SegmentedDownloadRequest<'a> {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub url: &'a str,
    pub staging_path: &'a Path,
    pub destination_path: &'a Path,
    pub segments_count: u32,
    pub per_origin_limit: usize,
}

fn leases_for(
    download_id: afflux_domain::DownloadId,
    generation: afflux_domain::Generation,
    identity: &RepresentationIdentity,
    accepts_ranges: bool,
    segments_count: u32,
) -> Vec<SegmentLease> {
    match identity.total_len {
        Some(total) => {
            let parts = if accepts_ranges && identity.has_trustworthy_range_validator() {
                segments_count.max(1)
            } else {
                1
            };
            partition_static(download_id, generation, total, parts)
        }
        None => vec![SegmentLease {
            download_id,
            segment_id: afflux_domain::SegmentId(0),
            generation,
            start: 0,
            end_exclusive: UNBOUNDED_END,
            committed_cursor: 0,
        }],
    }
}

#[derive(Clone)]
struct RunSpec {
    download_id: afflux_domain::DownloadId,
    generation: afflux_domain::Generation,
    url: String,
    prior_identity: RepresentationIdentity,
    leases: Vec<SegmentLease>,
    staging_path: PathBuf,
    destination_path: PathBuf,
    total_len: Option<u64>,
    truncate_staging: bool,
    accepts_ranges: bool,
}

/// Fresh segmented download with periodic SQLite checkpointing and cancellation.
pub async fn download_segmented(
    client: &reqwest::Client,
    store: &mut Store,
    req: &SegmentedDownloadRequest<'_>,
    opts: &DownloadOptions,
) -> Result<DownloadOutcome, EngineError> {
    let probed = probe_with(
        client,
        req.url,
        &opts.request_headers,
        opts.proxy_url.as_deref(),
    )
    .await?;
    let leases = leases_for(
        req.download_id,
        req.generation,
        &probed.identity,
        probed.accepts_ranges,
        opts.segments_count,
    );
    let staging_str = req.staging_path.to_string_lossy();
    let dest_str = req.destination_path.to_string_lossy();
    store.create_http_job(&NewHttpJob {
        download_id: req.download_id,
        generation: req.generation,
        url: req.url,
        identity: &probed.identity,
        expected_hash: opts
            .expected_hash
            .as_ref()
            .map(|(kind, hex)| (kind.as_str(), hex.as_str())),
        staging_path: &staging_str,
        destination_path: &dest_str,
        segments: &leases,
    })?;
    let mut h2_storage = None;
    let client = effective_client(
        client,
        &mut h2_storage,
        &probed,
        opts.force_http2,
        opts.proxy_url.as_deref(),
    )?;
    run_segments(
        client,
        store,
        RunSpec {
            download_id: req.download_id,
            generation: req.generation,
            url: req.url.to_owned(),
            prior_identity: probed.identity.clone(),
            leases,
            staging_path: req.staging_path.to_owned(),
            destination_path: req.destination_path.to_owned(),
            total_len: probed.identity.total_len,
            truncate_staging: probed.identity.total_len.is_none(),
            accepts_ranges: probed.accepts_ranges,
        },
        opts,
    )
    .await
}

/// Resumes a stored download from committed segment cursors (generation bumps on restart).
pub async fn resume_segmented(
    client: &reqwest::Client,
    store: &mut Store,
    download_id: afflux_domain::DownloadId,
    opts: &DownloadOptions,
) -> Result<DownloadOutcome, EngineError> {
    let stored = store
        .load_job(download_id)?
        .ok_or(EngineError::JobNotFound(download_id))?;
    let committed: u64 = stored.segments.iter().map(|s| s.committed_cursor).sum();
    if stored.state == JobState::Complete {
        return Ok(DownloadOutcome::Completed(
            stored.identity.total_len.unwrap_or(committed),
        ));
    }
    if stored.state == JobState::Finalizing
        && let Some(intent) = store
            .pending_finalization_intents()?
            .into_iter()
            .find(|i| i.download_id == download_id)
    {
        let expected = intent.expected_len;
        finalize_intent(store, &intent)?;
        return Ok(match store.job_state(download_id)? {
            Some(JobState::Complete) => DownloadOutcome::Completed(expected),
            Some(JobState::DestinationConflict) => DownloadOutcome::DestinationConflict(expected),
            _ => return Err(EngineError::ChecksumMismatch),
        });
    }

    // Staging must physically support the persisted checkpoint: a deleted or
    // truncated `.part` would otherwise be re-extended with zero-filled holes
    // inside supposedly-committed ranges. Bounded stages are allocated to
    // exactly `total_len` at creation, so any other length means tampering.
    let staging_meta = std::fs::metadata(&stored.staging_path).ok();
    let max_cursor = stored
        .segments
        .iter()
        .map(|s| s.committed_cursor)
        .max()
        .unwrap_or(0);
    let staging_bad = committed > 0
        && match (&stored.identity.total_len, &staging_meta) {
            (Some(total), Some(meta)) => meta.len() != *total,
            (Some(_), None) => true,
            (None, Some(meta)) => meta.len() < max_cursor,
            (None, None) => true,
        };

    let probed = probe_with(
        client,
        &stored.url,
        &opts.request_headers,
        opts.proxy_url.as_deref(),
    )
    .await?;
    let total_changed = stored.identity.total_len != probed.identity.total_len;
    let restart = staging_bad
        || (committed > 0
            && (total_changed
                || !stored.identity.matches_equivalent(&probed.identity)
                || !probed.identity.has_trustworthy_range_validator()));
    let new_gen = afflux_domain::Generation(stored.generation.0 + 1);
    // committed == 0 (e.g. browser-capture placeholder rows) repartitions
    // from the fresh probe instead of keeping placeholder segments.
    let leases = if restart || stored.segments.is_empty() || committed == 0 {
        leases_for(
            download_id,
            new_gen,
            &probed.identity,
            probed.accepts_ranges,
            opts.segments_count,
        )
    } else {
        stored
            .segments
            .iter()
            .map(|s| SegmentLease {
                generation: new_gen,
                ..*s
            })
            .collect()
    };
    // Effective hash: caller-supplied wins, else the persisted expectation.
    let mut effective_opts = opts.clone();
    if effective_opts.expected_hash.is_none() {
        effective_opts.expected_hash = stored
            .expected_hash
            .as_ref()
            .and_then(|(kind, hex)| HashKind::from_name(kind).map(|k| (k, hex.clone())));
    }
    let stored_hash = effective_opts
        .expected_hash
        .as_ref()
        .map(|(kind, hex)| (kind.as_str().to_owned(), hex.clone()));
    store.reset_http_job(
        download_id,
        new_gen,
        &probed.identity,
        stored_hash.as_ref(),
        &leases,
    )?;
    let mut h2_storage = None;
    let client = effective_client(
        client,
        &mut h2_storage,
        &probed,
        effective_opts.force_http2,
        effective_opts.proxy_url.as_deref(),
    )?;
    run_segments(
        client,
        store,
        RunSpec {
            download_id,
            generation: new_gen,
            url: stored.url.clone(),
            prior_identity: probed.identity.clone(),
            leases,
            staging_path: PathBuf::from(&stored.staging_path),
            destination_path: PathBuf::from(&stored.destination_path),
            total_len: probed.identity.total_len,
            truncate_staging: restart,
            accepts_ranges: probed.accepts_ranges,
        },
        &effective_opts,
    )
    .await
}

async fn run_segments(
    client: &reqwest::Client,
    store: &mut Store,
    spec: RunSpec,
    opts: &DownloadOptions,
) -> Result<DownloadOutcome, EngineError> {
    match run_segments_inner(client, store, spec.clone(), opts, true).await {
        Err(err @ EngineError::RepresentationInvalidated(_)) => {
            // One controlled restart: re-probe, reset segments at a new
            // generation, discard the staging file, and run fresh.
            let Ok(probed) = probe_with(
                client,
                &spec.url,
                &opts.request_headers,
                opts.proxy_url.as_deref(),
            )
            .await
            else {
                return Err(err);
            };
            let new_gen = afflux_domain::Generation(spec.generation.0 + 1);
            let leases = leases_for(
                spec.download_id,
                new_gen,
                &probed.identity,
                probed.accepts_ranges,
                opts.segments_count,
            );
            let _ = std::fs::remove_file(&spec.staging_path);
            let stored_hash = opts
                .expected_hash
                .as_ref()
                .map(|(kind, hex)| (kind.as_str().to_owned(), hex.clone()));
            store.reset_http_job(
                spec.download_id,
                new_gen,
                &probed.identity,
                stored_hash.as_ref(),
                &leases,
            )?;
            let mut h2_storage = None;
            let client = effective_client(
                client,
                &mut h2_storage,
                &probed,
                opts.force_http2,
                opts.proxy_url.as_deref(),
            )?;
            run_segments_inner(
                client,
                store,
                RunSpec {
                    generation: new_gen,
                    prior_identity: probed.identity.clone(),
                    leases,
                    total_len: probed.identity.total_len,
                    truncate_staging: probed.identity.total_len.is_none(),
                    accepts_ranges: probed.accepts_ranges,
                    ..spec
                },
                opts,
                false,
            )
            .await
        }
        other => other,
    }
}

/// One checkpoint cycle: sync the writer, then commit the snapshot either
/// directly (own store) or via the actor cursor sink (async round-trip —
/// never block the runtime thread waiting on the actor). Failpoints for
/// the 100-kill suite sit exactly on the sync/commit boundary.
async fn checkpoint_now(
    store: &mut Store,
    writer: &FencedWriter,
    spec: &RunSpec,
    opts: &DownloadOptions,
) -> Result<Vec<(afflux_domain::SegmentId, u64)>, EngineError> {
    let snap = writer.sync_barrier()?;
    if failpoint_hit("after-sync-before-commit") {
        std::process::exit(137);
    }
    match &opts.cursor_sink {
        Some(tx) => {
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            tx.send(CursorCommit {
                download_id: spec.download_id,
                generation: spec.generation,
                updates: snap.clone(),
                reply: reply_tx,
            })
            .await
            .map_err(|_| EngineError::Io(std::io::Error::other("cursor sink channel closed")))?;
            reply_rx.await.map_err(|_| {
                EngineError::Io(std::io::Error::other("cursor sink dropped reply"))
            })??;
        }
        None => store.commit_segment_cursors(spec.download_id, spec.generation, &snap)?,
    }
    if failpoint_hit("after-commit") {
        std::process::exit(137);
    }
    let starts: HashMap<afflux_domain::SegmentId, u64> = spec
        .leases
        .iter()
        .map(|l| (l.segment_id, l.start))
        .collect();
    let bytes: u64 = snap
        .iter()
        .map(|(id, c)| c.saturating_sub(starts.get(id).copied().unwrap_or(0)))
        .sum();
    if let Some(cb) = &opts.on_progress {
        cb(bytes, spec.total_len);
    }
    if let Some(tx) = &opts.progress_tx {
        let _ = tx.try_send((bytes, spec.total_len));
    }
    Ok(snap)
}

async fn run_segments_inner(
    client: &reqwest::Client,
    store: &mut Store,
    spec: RunSpec,
    opts: &DownloadOptions,
    _allow_restart: bool,
) -> Result<DownloadOutcome, EngineError> {
    // Free-space pre-flight for bounded downloads: fail before allocating
    // the sparse `.part` when the staging volume cannot hold the remainder.
    if let Some(total) = spec.total_len
        && let Some(dir) = spec.staging_path.parent()
    {
        let current = std::fs::metadata(&spec.staging_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let needed = total.saturating_sub(current);
        if needed > 0
            && let Some(available) = crate::storage::free_space_bytes(dir)
            && available < needed
        {
            let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Failed);
            return Err(EngineError::InsufficientSpace { needed, available });
        }
    }

    let target = match spec.total_len {
        Some(total) => OsFileTarget::open_or_create(&spec.staging_path, total)?,
        None => OsFileTarget::open_growing(&spec.staging_path, spec.truncate_staging)?,
    };
    let writer = Arc::new(FencedWriter::spawn(
        spec.download_id,
        spec.leases.clone(),
        target,
        16 * 1024 * 1024,
    ));
    let origin_sem = Arc::new(Semaphore::new(opts.per_origin_limit.max(1)));

    let mut handles = Vec::new();
    for lease in &spec.leases {
        if lease.committed_cursor >= lease.end_exclusive {
            continue;
        }
        handles.push(tokio::spawn(download_one_segment(
            client.clone(),
            SegmentTask {
                url: spec.url.clone(),
                prior: spec.prior_identity.clone(),
                accepts_ranges: spec.accepts_ranges,
                lease: *lease,
                writer: Arc::clone(&writer),
                origin_sem: Arc::clone(&origin_sem),
                opts: opts.clone(),
            },
        )));
    }

    // (checkpointing factored into checkpoint_now below)

    let mut tick = tokio::time::interval(opts.checkpoint_interval.max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = tick.tick().await;
    // Checkpoint failures are never silently swallowed: three consecutive
    // failures abort the run (tasks are cancelled) and surface as an error
    // with the job marked Failed, instead of losing unbounded progress.
    let mut checkpoint_failures: u32 = 0;
    let mut checkpoint_error: Option<EngineError> = None;
    while !handles.iter().all(|h| h.is_finished()) {
        tokio::select! {
            _ = tick.tick() => {
                match checkpoint_now(store, &writer, &spec, opts).await {
                    Ok(_) => checkpoint_failures = 0,
                    Err(err) => {
                        checkpoint_failures += 1;
                        if checkpoint_failures >= 3 && checkpoint_error.is_none() {
                            checkpoint_error = Some(err);
                            opts.cancel.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }

    let mut first_err: Option<EngineError> = None;
    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(join_err) => {
                if first_err.is_none() {
                    first_err = Some(EngineError::Io(std::io::Error::other(join_err)));
                }
            }
        }
    }

    if let Some(err) = checkpoint_error {
        let _ = checkpoint_now(store, &writer, &spec, opts).await;
        drop(writer);
        let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Failed);
        return Err(err);
    }

    let snap = checkpoint_now(store, &writer, &spec, opts).await?;
    let snap_map: HashMap<afflux_domain::SegmentId, u64> = snap.into_iter().collect();
    drop(writer);

    let bounded_complete = spec.total_len.is_some()
        && spec.leases.iter().all(|l| {
            snap_map
                .get(&l.segment_id)
                .copied()
                .unwrap_or(l.committed_cursor)
                >= l.end_exclusive
        });
    let paused = opts.cancel.load(Ordering::Relaxed) && !bounded_complete;
    if paused || matches!(first_err, Some(EngineError::Paused)) {
        let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Paused);
        let bytes: u64 = spec
            .leases
            .iter()
            .map(|l| {
                snap_map
                    .get(&l.segment_id)
                    .copied()
                    .unwrap_or(l.committed_cursor)
                    .saturating_sub(l.start)
            })
            .sum();
        return Ok(DownloadOutcome::Paused(bytes));
    }
    if let Some(err) = first_err {
        let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Failed);
        return Err(err);
    }

    let expected_len = spec.total_len.unwrap_or_else(|| {
        spec.leases
            .iter()
            .map(|l| {
                snap_map
                    .get(&l.segment_id)
                    .copied()
                    .unwrap_or(l.committed_cursor)
                    .saturating_sub(l.start)
            })
            .sum()
    });
    if spec.total_len.is_none() {
        store.record_total_len(spec.download_id, expected_len)?;
    }
    // Content-hash verification over the staged bytes before finalizing.
    // The verified SHA-256 is persisted in the intent so crash recovery can
    // distinguish our staged file from an unrelated same-size destination.
    let mut verified_sha256: Option<String> = None;
    if let Some((kind, expected_hex)) = &opts.expected_hash {
        let actual = compute_hash_file(*kind, &spec.staging_path)?;
        if !actual.eq_ignore_ascii_case(expected_hex.trim()) {
            let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Failed);
            return Err(EngineError::ChecksumMismatch);
        }
        if *kind == HashKind::Sha256 {
            verified_sha256 = Some(actual.to_ascii_lowercase());
        }
    }
    let sha256_hex = match verified_sha256 {
        Some(hex) => Some(hex),
        None => Some(compute_hash_file(HashKind::Sha256, &spec.staging_path)?),
    };
    let intent = FinalizationIntent {
        download_id: spec.download_id,
        generation: spec.generation,
        staging_path: spec.staging_path.to_string_lossy().into_owned(),
        destination_path: spec.destination_path.to_string_lossy().into_owned(),
        expected_len,
        sha256_hex,
        collision_policy: CollisionPolicy::FailOnConflict,
    };
    if failpoint_hit("before-finalize-intent") {
        std::process::exit(137);
    }
    store.record_finalization_intent(&intent)?;
    if failpoint_hit("after-finalize-intent") {
        std::process::exit(137);
    }
    finalize_intent(store, &intent)?;
    match store.job_state(spec.download_id)? {
        Some(JobState::Complete) => Ok(DownloadOutcome::Completed(expected_len)),
        Some(JobState::DestinationConflict) => {
            Ok(DownloadOutcome::DestinationConflict(expected_len))
        }
        other => {
            let _ = other;
            Err(EngineError::ChecksumMismatch)
        }
    }
}

/// Phase 0 Gate 1–3 reference segmented downloader demonstrating strict validation,
/// fenced writer ownership, 4-cursor sync barrier, and atomic finalization intent.
pub async fn download_static_segmented(
    client: &reqwest::Client,
    store: &mut Store,
    req: &SegmentedDownloadRequest<'_>,
) -> Result<(), EngineError> {
    let opts = DownloadOptions {
        segments_count: req.segments_count,
        per_origin_limit: req.per_origin_limit,
        ..DownloadOptions::default()
    };
    match download_segmented(client, store, req, &opts).await? {
        DownloadOutcome::Completed(_) | DownloadOutcome::DestinationConflict(_) => Ok(()),
        DownloadOutcome::Paused(_) => Err(EngineError::Paused),
    }
}

struct SegmentTask {
    url: String,
    prior: RepresentationIdentity,
    accepts_ranges: bool,
    lease: SegmentLease,
    writer: Arc<FencedWriter>,
    origin_sem: Arc<Semaphore>,
    opts: DownloadOptions,
}

/// Total attempts per segment (initial try + retries) for transient errors.
const MAX_SEGMENT_ATTEMPTS: u32 = 4;

fn is_transient_segment_error(err: &EngineError) -> bool {
    match err {
        EngineError::Stalled(_) | EngineError::Http(_) | EngineError::Io(_) => true,
        EngineError::UnexpectedStatus(status) => *status == 429 || *status >= 500,
        EngineError::Writer(WriterError::Io(_)) => true,
        _ => false,
    }
}

/// Segment download with in-place retries: transient failures (stalls,
/// connection resets, premature EOF, 429/5xx) re-issue the request from the
/// already-written cursor with exponential backoff + jitter, instead of
/// failing the whole job for a service-level resume cycle to repair.
async fn download_one_segment(
    client: reqwest::Client,
    task: SegmentTask,
) -> Result<(), EngineError> {
    let mut cursor = task.lease.committed_cursor;
    let mut attempt: u32 = 0;
    loop {
        match attempt_segment(&client, &task, &mut cursor).await {
            Ok(()) => return Ok(()),
            Err(err) => {
                if matches!(err, EngineError::Paused) {
                    return Err(err);
                }
                if task.opts.cancel.load(Ordering::Relaxed) {
                    return Err(EngineError::Paused);
                }
                if !is_transient_segment_error(&err) || attempt + 1 >= MAX_SEGMENT_ATTEMPTS {
                    return Err(err);
                }
                let base =
                    Duration::from_millis(100u64 << attempt.min(4)).min(Duration::from_secs(2));
                let jitter_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| (d.subsec_nanos() % 50_000_000) / 1_000_000)
                    .unwrap_or(0);
                let delay = base + Duration::from_millis(jitter_ms as u64);
                let deadline = std::time::Instant::now() + delay;
                loop {
                    if task.opts.cancel.load(Ordering::Relaxed) {
                        return Err(EngineError::Paused);
                    }
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    tokio::time::sleep(remaining.min(Duration::from_millis(25))).await;
                }
                attempt += 1;
            }
        }
    }
}

async fn attempt_segment(
    client: &reqwest::Client,
    task: &SegmentTask,
    cursor: &mut u64,
) -> Result<(), EngineError> {
    let url = &task.url;
    let prior = &task.prior;
    let accepts_ranges = task.accepts_ranges;
    let lease = task.lease;
    let writer = &task.writer;
    let origin_sem = &task.origin_sem;
    let opts = &task.opts;
    let cancel = &opts.cancel;
    let stall_timeout = opts.stall_timeout;
    let _permit = origin_sem
        .acquire()
        .await
        .map_err(|e| EngineError::Io(std::io::Error::other(e)))?;
    if cancel.load(Ordering::Relaxed) {
        return Err(EngineError::Paused);
    }

    let bounded = lease.end_exclusive != UNBOUNDED_END;
    // Caller headers first so engine-owned Range/If-Range headers below
    // always win; header values are secrets and are never logged.
    let mut req = apply_request_headers(client.get(url.as_str()), &opts.request_headers)
        .header(ACCEPT_ENCODING, "identity");
    let ranged = accepts_ranges
        && prior.has_trustworthy_range_validator()
        && lease.end_exclusive > lease.start
        && (bounded || *cursor > lease.start);
    if ranged {
        req = req.header(
            RANGE,
            format!("bytes={}-{}", *cursor, lease.end_exclusive - 1),
        );
        if let Some(if_range) = prior.if_range_value() {
            req = req.header(IF_RANGE, if_range);
        }
    }

    let mut resp = tokio::time::timeout(stall_timeout, req.send())
        .await
        .map_err(|_| EngineError::Stalled(stall_timeout))??;
    let status = resp.status().as_u16();
    let content_encoding = resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let parsed_cr = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);
    let resp_id = extract_identity(resp.headers(), parsed_cr.map(|(_, _, t)| t));

    if ranged {
        let check = HttpRangeResponse {
            status,
            content_range_start: parsed_cr.map(|(s, _, _)| s),
            content_range_end_inclusive: parsed_cr.map(|(_, e, _)| e),
            content_range_total: parsed_cr.map(|(_, _, t)| t),
            content_encoding,
            identity: resp_id,
        };
        match evaluate_ranged_response(
            prior,
            *cursor,
            bounded.then_some(lease.end_exclusive),
            &check,
        ) {
            ResumeDecision::AcceptPartial => {}
            other => {
                return Err(EngineError::RepresentationInvalidated(format!(
                    "ranged response rejected: {other:?} (status {status})"
                )));
            }
        }
    } else if status != 200 {
        return Err(EngineError::UnexpectedStatus(status));
    }

    // Per-connection bucket: this segment's own rate limit, if configured.
    // Throttle waits happen after chunk arrival, so they never count
    // toward the stall timeout (which measures inter-chunk gaps only).
    let connection_bucket = opts
        .connection_rate_bps
        .filter(|rate| *rate > 0)
        .map(TokenBucket::new);

    while let Some(chunk) = match tokio::time::timeout(stall_timeout, resp.chunk()).await {
        Ok(result) => result?,
        Err(_) => return Err(EngineError::Stalled(stall_timeout)),
    } {
        if cancel.load(Ordering::Relaxed) {
            return Err(EngineError::Paused);
        }
        if bounded && *cursor >= lease.end_exclusive {
            break;
        }
        let allowed = if bounded {
            ((lease.end_exclusive - *cursor) as usize).min(chunk.len())
        } else {
            chunk.len()
        };
        let slice = chunk[..allowed].to_vec();
        // Hierarchical pacing: per-connection -> per-download -> global.
        if let Some(bucket) = &connection_bucket {
            bucket
                .acquire(slice.len(), cancel)
                .await
                .map_err(|_| EngineError::Paused)?;
        }
        if let Some(bucket) = &opts.rate_limiter {
            bucket
                .acquire(slice.len(), cancel)
                .await
                .map_err(|_| EngineError::Paused)?;
        }
        if let Some(bucket) = &opts.global_limiter {
            bucket
                .acquire(slice.len(), cancel)
                .await
                .map_err(|_| EngineError::Paused)?;
        }
        *cursor = writer.write_chunk(lease.generation, lease.segment_id, *cursor, slice)?;
    }

    if bounded && *cursor != lease.end_exclusive {
        return Err(EngineError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "premature EOF at {cursor}, expected {}",
                lease.end_exclusive
            ),
        )));
    }
    Ok(())
}
