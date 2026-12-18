use crate::finalize::HashKind;
use crate::probe::IpFamily;
use crate::rate_limit::TokenBucket;
use crate::storage::WriterError;
use afflux_domain::{DownloadId, Generation, SegmentId};
use afflux_store::StoreError;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use thiserror::Error;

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
    JobNotFound(DownloadId),
}

/// Sentinel `end_exclusive` for unknown-length single-stream segments.
pub const UNBOUNDED_END: u64 = i64::MAX as u64;

pub type ProgressCallback = Arc<dyn Fn(u64, Option<u64>) + Send + Sync>;

/// A cursor-commit request handed to the service actor (see
/// `DownloadOptions::cursor_sink`). The receiver commits through its
/// single writer connection and replies on the included oneshot.
pub struct CursorCommit {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub updates: Vec<(SegmentId, u64)>,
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
    pub force_http2: bool,
    /// Preferred IP family for internally-built clients (HTTP/2 fallback).
    pub ip_family: IpFamily,
    /// Proxy URL for internally-built clients (HTTP/2 fallback).
    pub proxy_url: Option<String>,
    /// Extra request headers (e.g. Authorization, Cookie) sent on probe and segment requests.
    pub request_headers: Vec<(String, String)>,
    /// Optional cursor-commit sink; `None` commits through the engine's own store connection.
    pub cursor_sink: Option<CursorSink>,
    /// Async progress channel (`bytes_committed`, `total_len`); lossy `try_send`.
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
            ip_family: IpFamily::Any,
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

pub struct SegmentedDownloadRequest<'a> {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub url: &'a str,
    pub staging_path: &'a Path,
    pub destination_path: &'a Path,
    pub segments_count: u32,
    pub per_origin_limit: usize,
}
