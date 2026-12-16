//! Download-task runner: executes one job (fresh or resume) with the
//! retry policy, checkpointing cursor commits through the actor sink.

use crate::channels::ProgressSink;
use crate::{DEFAULT_SEGMENTS, RetryPolicy};
use afflux_core::{
    CursorSink, DownloadOptions, DownloadOutcome, EngineError, SegmentedDownloadRequest,
    TokenBucket, build_http1_client_with, download_segmented, resume_segmented,
};
use afflux_domain::{DownloadId, Generation};
use afflux_store::Store;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

fn is_retryable(err: &EngineError) -> bool {
    match err {
        EngineError::Stalled(_) | EngineError::Http(_) | EngineError::Io(_) => true,
        EngineError::UnexpectedStatus(status) => *status == 429 || *status >= 500,
        _ => false,
    }
}

pub(crate) struct FreshSpec {
    pub(crate) url: String,
    pub(crate) staging_path: PathBuf,
    pub(crate) destination_path: PathBuf,
    pub(crate) segments: u32,
}

pub(crate) fn parse_hash(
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

pub(crate) struct RunParams {
    pub(crate) db_path: PathBuf,
    pub(crate) id: u64,
    pub(crate) fresh: Option<FreshSpec>,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) policy: RetryPolicy,
    pub(crate) global_limiter: Option<Arc<TokenBucket>>,
    pub(crate) rate_limit_bps: Option<u64>,
    pub(crate) expected_hash: Option<(afflux_core::HashKind, String)>,
    pub(crate) cursor_sink: Option<CursorSink>,
    pub(crate) progress_tx: Option<ProgressSink>,
}

pub(crate) async fn run_with_retries(params: RunParams) -> Result<DownloadOutcome, String> {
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
    let client = build_http1_client_with(policy.proxy_url.as_deref()).map_err(|e| e.to_string())?;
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
            proxy_url: policy.proxy_url.clone(),
            request_headers: policy.request_headers.clone(),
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

impl RetryPolicy {
    /// Builds the daemon/desktop policy from environment variables:
    /// `AFFLUX_STALL_TIMEOUT_MS`, `AFFLUX_GLOBAL_LIMIT_BPS`,
    /// `AFFLUX_CONNECTION_LIMIT_BPS`, `AFFLUX_FORCE_HTTP2` (1/true),
    /// `AFFLUX_PROXY_URL`, and `AFFLUX_REQUEST_HEADERS` (JSON array of
    /// `[name, value]` pairs). Invalid header JSON falls back to no
    /// headers with a stderr warning (values are never printed).
    #[must_use]
    pub fn from_env() -> Self {
        let parse_u64 = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|rate| *rate > 0)
        };
        let proxy_url = std::env::var("AFFLUX_PROXY_URL")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let request_headers = match std::env::var("AFFLUX_REQUEST_HEADERS") {
            Ok(raw) if !raw.trim().is_empty() => match afflux_core::parse_header_pairs_json(&raw) {
                Ok(pairs) => pairs,
                Err(e) => {
                    eprintln!("warning: ignoring AFFLUX_REQUEST_HEADERS: {e}");
                    Vec::new()
                }
            },
            _ => Vec::new(),
        };
        Self {
            stall_timeout: std::env::var("AFFLUX_STALL_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_millis)
                .unwrap_or_else(|| Self::default().stall_timeout),
            global_rate_bps: parse_u64("AFFLUX_GLOBAL_LIMIT_BPS"),
            connection_rate_bps: parse_u64("AFFLUX_CONNECTION_LIMIT_BPS"),
            force_http2: matches!(
                std::env::var("AFFLUX_FORCE_HTTP2").as_deref(),
                Ok("1") | Ok("true")
            ),
            proxy_url,
            request_headers,
            ..Self::default()
        }
    }
}
