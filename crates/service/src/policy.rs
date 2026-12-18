use afflux_core::{EngineError, IpFamily};
use afflux_store::StoreError;
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::oneshot;

pub const MAX_ACTIVE_DOWNLOADS: usize = 3;
pub const DEFAULT_SEGMENTS: u32 = 8;

pub(crate) type Reply<T> = oneshot::Sender<Result<T, String>>;

/// Retry policy for transient download failures (stalls, connection drops,
/// premature EOF, HTTP 429/5xx). Attempts resume from durable SQLite
/// checkpoints; fatal errors (representation invalidation, 4xx, checksum,
/// store/writer failures) are never retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    pub stall_timeout: Duration,
    /// Daemon-wide body-read limit shared by all downloads (bytes/second).
    pub global_rate_bps: Option<u64>,
    /// Per-connection (per-segment) body-read limit (bytes/second).
    pub connection_rate_bps: Option<u64>,
    /// Force the ALPN-negotiated HTTP/2 client (HTTP/1.1 remains default;
    /// servers rejecting it with 505 auto-fallback per probe).
    pub force_http2: bool,
    /// Proxy URL applied to every client this service builds.
    pub proxy_url: Option<String>,
    /// Preferred IP family for all clients built by this service.
    pub ip_family: IpFamily,
    /// Extra request headers sent on probe + segment requests.
    pub request_headers: Vec<(String, String)>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            stall_timeout: Duration::from_secs(30),
            global_rate_bps: None,
            connection_rate_bps: None,
            force_http2: false,
            proxy_url: None,
            ip_family: IpFamily::Any,
            request_headers: Vec::new(),
        }
    }
}

#[derive(Debug, Error)]
pub enum ServiceError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("engine error: {0}")]
    Engine(#[from] EngineError),
    #[error("{0}")]
    Message(String),
}

#[derive(Debug, Clone)]
pub struct AddSpec {
    pub url: String,
    pub dir: Option<PathBuf>,
    pub name: Option<String>,
    pub segments: u32,
    /// Per-download body-read limit (bytes/second).
    pub rate_limit_bps: Option<u64>,
    /// Expected content hash as `(kind, hex)` e.g. `("sha256", "ab…")`.
    pub expected_hash: Option<(String, String)>,
    /// Per-download request headers sealed at rest before transfer starts.
    pub request_headers: Vec<(String, String)>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    pub finalized: usize,
    pub stale_paused: usize,
}
