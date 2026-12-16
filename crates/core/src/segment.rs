//! Per-segment transfer execution: one leased range per task, with
//! in-task retries resuming from the local cursor on transient errors.

use crate::http::{
    DownloadOptions, EngineError, UNBOUNDED_END, extract_identity, parse_content_range,
};
use crate::probe::apply_request_headers;
use crate::rate_limit::TokenBucket;
use crate::storage::{FencedWriter, WriterError};
use afflux_domain::SegmentLease;
use afflux_domain::http::{
    HttpRangeResponse, RepresentationIdentity, ResumeDecision, evaluate_ranged_response,
};
use reqwest::header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, IF_RANGE, RANGE};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;

pub(crate) struct SegmentTask {
    pub(crate) url: String,
    pub(crate) prior: RepresentationIdentity,
    pub(crate) accepts_ranges: bool,
    pub(crate) lease: SegmentLease,
    /// Live end for this lease: dynamic splitting stores the shrunken
    /// donor end here so an in-flight donor stops at the split boundary
    /// (initialized to `lease.end_exclusive`).
    pub(crate) end_override: Arc<AtomicU64>,
    pub(crate) writer: Arc<FencedWriter>,
    pub(crate) origin_sem: Arc<Semaphore>,
    pub(crate) opts: DownloadOptions,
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
pub(crate) async fn download_one_segment(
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
    // Effective end may shrink mid-run when this lease donates its tail
    // to a split segment; reload it per attempt and per chunk below.
    let attempt_end = if bounded {
        task.end_override.load(Ordering::Relaxed)
    } else {
        lease.end_exclusive
    };
    // Caller headers first so engine-owned Range/If-Range headers below
    // always win; header values are secrets and are never logged.
    let mut req = apply_request_headers(client.get(url.as_str()), &opts.request_headers)
        .header(ACCEPT_ENCODING, "identity");
    let ranged = accepts_ranges
        && prior.has_trustworthy_range_validator()
        && attempt_end > lease.start
        && (bounded || *cursor > lease.start);
    if ranged {
        req = req.header(RANGE, format!("bytes={}-{}", *cursor, attempt_end - 1));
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
        match evaluate_ranged_response(prior, *cursor, bounded.then_some(attempt_end), &check) {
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
        // Reload the live end each chunk: a split may have shrunk this
        // donor lease while the stream was in flight. Truncating at the
        // boundary hands the tail to the new segment task.
        let live_end = if bounded {
            task.end_override.load(Ordering::Relaxed)
        } else {
            lease.end_exclusive
        };
        if bounded && *cursor >= live_end {
            break;
        }
        let allowed = if bounded {
            ((live_end - *cursor) as usize).min(chunk.len())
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

    let final_end = if bounded {
        task.end_override.load(Ordering::Relaxed)
    } else {
        lease.end_exclusive
    };
    if bounded && *cursor != final_end {
        return Err(EngineError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("premature EOF at {cursor}, expected {final_end}"),
        )));
    }
    Ok(())
}
