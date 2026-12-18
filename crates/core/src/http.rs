pub use crate::finalize::{HashKind, compute_hash_file, finalize_intent};
pub use crate::options::{
    CursorCommit, CursorSink, DownloadOptions, DownloadOutcome, EngineError, ProgressCallback,
    SegmentedDownloadRequest, UNBOUNDED_END,
};
use crate::probe::effective_client;
pub use crate::probe::{
    IpFamily, ProbeResult, build_http1_client, build_http1_client_with, build_http2_client,
    build_http2_client_with, parse_header_pairs_json, probe, probe_with,
};
use crate::segment::{SegmentTask, download_one_segment};
use crate::storage::{FencedWriter, OsFileTarget};
use afflux_domain::http::RepresentationIdentity;
use afflux_domain::segment::partition_static;
use afflux_domain::{
    CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState, SegmentId, SegmentLease,
};
use afflux_store::{NewHttpJob, Store};
use reqwest::header::{CONTENT_LENGTH, ETAG, LAST_MODIFIED};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;

/// Minimum remaining tail worth splitting (dynamic segmentation).
const MIN_SPLIT_REMAINING: u64 = 1024 * 1024;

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

fn leases_for(
    download_id: DownloadId,
    generation: Generation,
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
            segment_id: SegmentId(0),
            generation,
            start: 0,
            end_exclusive: UNBOUNDED_END,
            committed_cursor: 0,
        }],
    }
}

#[derive(Clone)]
struct RunSpec {
    download_id: DownloadId,
    generation: Generation,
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
        opts.ip_family,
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
        opts.ip_family,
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
    download_id: DownloadId,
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

    // Staging must physically support persisted checkpoints.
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
        opts.ip_family,
    )
    .await?;
    let total_changed = stored.identity.total_len != probed.identity.total_len;
    let restart = staging_bad
        || (committed > 0
            && (total_changed
                || !stored.identity.matches_equivalent(&probed.identity)
                || !probed.identity.has_trustworthy_range_validator()));
    let new_gen = Generation(stored.generation.0 + 1);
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
        effective_opts.ip_family,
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
    match run_segments_inner(client, store, spec.clone(), opts).await {
        Err(err @ EngineError::RepresentationInvalidated(_)) => {
            let Ok(probed) = probe_with(
                client,
                &spec.url,
                &opts.request_headers,
                opts.proxy_url.as_deref(),
                opts.ip_family,
            )
            .await
            else {
                return Err(err);
            };
            let new_gen = Generation(spec.generation.0 + 1);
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
                opts.ip_family,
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
            )
            .await
        }
        other => other,
    }
}

async fn checkpoint_now(
    store: &mut Store,
    writer: &FencedWriter,
    spec: &RunSpec,
    opts: &DownloadOptions,
) -> Result<Vec<(SegmentId, u64)>, EngineError> {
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
    let bytes = committed_bytes(&spec.leases, &snap);
    if let Some(cb) = &opts.on_progress {
        cb(bytes, spec.total_len);
    }
    if let Some(tx) = &opts.progress_tx {
        let _ = tx.try_send((bytes, spec.total_len));
    }
    Ok(snap)
}

fn committed_bytes(leases: &[SegmentLease], snap: &[(SegmentId, u64)]) -> u64 {
    let snap_map: HashMap<SegmentId, u64> = snap.iter().copied().collect();
    leases
        .iter()
        .map(|l| {
            snap_map
                .get(&l.segment_id)
                .copied()
                .unwrap_or(l.committed_cursor)
                .saturating_sub(l.start)
        })
        .sum()
}

type SegmentHandles = Vec<(SegmentId, tokio::task::JoinHandle<Result<(), EngineError>>)>;

struct SplitContext<'a> {
    client: &'a reqwest::Client,
    store: &'a mut Store,
    writer: &'a Arc<FencedWriter>,
    spec: &'a mut RunSpec,
    opts: &'a DownloadOptions,
    origin_sem: &'a Arc<Semaphore>,
    handles: &'a mut SegmentHandles,
    end_overrides: &'a mut HashMap<SegmentId, Arc<AtomicU64>>,
    max_segments: usize,
}

fn split_largest_segments(
    ctx: SplitContext<'_>,
    snap: &[(SegmentId, u64)],
) -> Result<(), EngineError> {
    let snap_map: HashMap<SegmentId, u64> = snap.iter().copied().collect();
    let mut splits_left = ctx
        .spec
        .leases
        .iter()
        .filter(|l| {
            snap_map
                .get(&l.segment_id)
                .copied()
                .unwrap_or(l.committed_cursor)
                >= l.end_exclusive
        })
        .count();

    while splits_left > 0 && ctx.spec.leases.len() < ctx.max_segments {
        let donor_id = ctx
            .spec
            .leases
            .iter()
            .filter(|l| {
                !ctx.handles
                    .iter()
                    .any(|(id, h)| *id == l.segment_id && h.is_finished())
            })
            .filter_map(|l| {
                let cursor = snap_map
                    .get(&l.segment_id)
                    .copied()
                    .unwrap_or(l.committed_cursor);
                let remaining = l.end_exclusive.saturating_sub(cursor);
                (remaining >= MIN_SPLIT_REMAINING).then_some((l.segment_id, remaining))
            })
            .max_by_key(|(_, remaining)| *remaining)
            .map(|(id, _)| id);
        let Some(donor_id) = donor_id else { break };

        let Some(split) =
            ctx.writer
                .split_segment(ctx.spec.generation, donor_id, MIN_SPLIT_REMAINING)?
        else {
            break;
        };

        ctx.store.split_segment_lease(
            ctx.spec.download_id,
            ctx.spec.generation,
            split.donor_segment_id,
            split.donor_new_end,
            &split.new_lease,
        )?;
        for lease in &mut ctx.spec.leases {
            if lease.segment_id == split.donor_segment_id {
                lease.end_exclusive = split.donor_new_end;
            }
        }
        if let Some(ov) = ctx.end_overrides.get(&split.donor_segment_id) {
            ov.store(split.donor_new_end, Ordering::Relaxed);
        }
        let new_override = Arc::new(AtomicU64::new(split.new_lease.end_exclusive));
        ctx.end_overrides
            .insert(split.new_lease.segment_id, Arc::clone(&new_override));
        ctx.spec.leases.push(split.new_lease);
        ctx.handles.push((
            split.new_lease.segment_id,
            tokio::spawn(download_one_segment(
                ctx.client.clone(),
                SegmentTask {
                    url: ctx.spec.url.clone(),
                    prior: ctx.spec.prior_identity.clone(),
                    accepts_ranges: ctx.spec.accepts_ranges,
                    lease: split.new_lease,
                    end_override: new_override,
                    writer: Arc::clone(ctx.writer),
                    origin_sem: Arc::clone(ctx.origin_sem),
                    opts: ctx.opts.clone(),
                },
            )),
        ));
        splits_left -= 1;
    }
    Ok(())
}

fn verify_and_finalize_run(
    store: &mut Store,
    spec: &RunSpec,
    opts: &DownloadOptions,
    expected_len: u64,
) -> Result<DownloadOutcome, EngineError> {
    if spec.total_len.is_none() {
        store.record_total_len(spec.download_id, expected_len)?;
    }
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
        _ => Err(EngineError::ChecksumMismatch),
    }
}

async fn run_segments_inner(
    client: &reqwest::Client,
    store: &mut Store,
    mut spec: RunSpec,
    opts: &DownloadOptions,
) -> Result<DownloadOutcome, EngineError> {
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

    let mut handles: SegmentHandles = Vec::new();
    let mut end_overrides: HashMap<SegmentId, Arc<AtomicU64>> = HashMap::new();
    for lease in &spec.leases {
        if lease.committed_cursor >= lease.end_exclusive {
            continue;
        }
        let end_override = Arc::new(AtomicU64::new(lease.end_exclusive));
        end_overrides.insert(lease.segment_id, Arc::clone(&end_override));
        handles.push((
            lease.segment_id,
            tokio::spawn(download_one_segment(
                client.clone(),
                SegmentTask {
                    url: spec.url.clone(),
                    prior: spec.prior_identity.clone(),
                    accepts_ranges: spec.accepts_ranges,
                    lease: *lease,
                    end_override,
                    writer: Arc::clone(&writer),
                    origin_sem: Arc::clone(&origin_sem),
                    opts: opts.clone(),
                },
            )),
        ));
    }

    let mut tick = tokio::time::interval(opts.checkpoint_interval.max(Duration::from_millis(10)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let _ = tick.tick().await;
    let mut checkpoint_failures: u32 = 0;
    let mut checkpoint_error: Option<EngineError> = None;
    let split_enabled = spec.total_len.is_some() && spec.accepts_ranges;
    let max_segments = (opts.segments_count as usize)
        .saturating_mul(4)
        .clamp(8, 64)
        .max(spec.leases.len());
    let mut split_error: Option<EngineError> = None;

    while !handles.iter().all(|(_, h)| h.is_finished()) {
        tokio::select! {
            _ = tick.tick() => {
                match checkpoint_now(store, &writer, &spec, opts).await {
                    Ok(snap) => {
                        checkpoint_failures = 0;
                        if split_enabled && split_error.is_none() && !opts.cancel.load(Ordering::Relaxed)
                            && let Err(e) = split_largest_segments(
                                SplitContext {
                                    client,
                                    store,
                                    writer: &writer,
                                    spec: &mut spec,
                                    opts,
                                    origin_sem: &origin_sem,
                                    handles: &mut handles,
                                    end_overrides: &mut end_overrides,
                                    max_segments,
                                },
                                &snap,
                            )
                        {
                            split_error = Some(e);
                            opts.cancel.store(true, Ordering::Relaxed);
                        }
                    }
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
    for (_, h) in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
            Err(join_err) if first_err.is_none() => {
                first_err = Some(EngineError::Io(std::io::Error::other(join_err)));
            }
            _ => {}
        }
    }

    if let Some(err) = checkpoint_error.or(split_error) {
        let _ = checkpoint_now(store, &writer, &spec, opts).await;
        drop(writer);
        let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Failed);
        return Err(err);
    }

    let snap = checkpoint_now(store, &writer, &spec, opts).await?;
    drop(writer);

    let snap_map: HashMap<SegmentId, u64> = snap.iter().copied().collect();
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
        return Ok(DownloadOutcome::Paused(committed_bytes(
            &spec.leases,
            &snap,
        )));
    }
    if let Some(err) = first_err {
        let _ = store.set_job_state(spec.download_id, spec.generation, JobState::Failed);
        return Err(err);
    }

    let expected_len = spec
        .total_len
        .unwrap_or_else(|| committed_bytes(&spec.leases, &snap));
    verify_and_finalize_run(store, &spec, opts, expected_len)
}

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
