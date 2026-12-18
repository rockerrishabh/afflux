//! Download-task runner: executes one job (fresh or resume) with the
//! retry policy, checkpointing cursor commits through the actor sink.

use crate::actor::{Actor, PendingWork};
use crate::channels::ProgressSink;
use crate::policy::{DEFAULT_SEGMENTS, ReconcileReport, Reply, RetryPolicy, ServiceError};
use afflux_core::{
    CursorSink, DownloadOptions, DownloadOutcome, EngineError, SegmentedDownloadRequest,
    TokenBucket, build_http1_client_with, download_segmented, resume_segmented,
};
use afflux_core::{resolve_unique_destination, sanitize_filename};
use afflux_domain::{
    DownloadId, Generation, JobState, RepresentationIdentity, SegmentId, SegmentLease,
};
use afflux_ipc::IpcJobView;
use afflux_store::{JobSummary, NewHttpJob, Store, origin_of_url};
use std::path::{Path, PathBuf};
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
    /// Master key for opening sealed per-download headers, when the host
    /// provisioned one (`None` on hosts without a keychain, e.g. Android
    /// FFI starts — sealed-header jobs then fail closed).
    pub(crate) master_key: Option<([u8; 32], afflux_store::KeyId)>,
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
        master_key,
    } = params;
    let mut store = Store::open(&db_path).map_err(|e| e.to_string())?;
    // Sealed per-download headers (persisted at add time) win over the
    // policy/env headers for this job. Fail closed when a sealed record
    // exists but cannot be opened (no key / wrong key): never silently
    // download unauthenticated into a confusing 401 loop.
    let effective_headers: Vec<(String, String)> = if store
        .has_download_headers(DownloadId(id))
        .map_err(|e| e.to_string())?
    {
        let (key, key_id) = master_key.ok_or_else(|| {
            "sealed request headers exist but no master key is available (fail-closed)".to_owned()
        })?;
        store
            .load_download_headers(&key, key_id, DownloadId(id))
            .map_err(|e| e.to_string())?
            .unwrap_or_default()
    } else {
        policy.request_headers.clone()
    };
    let client = build_http1_client_with(policy.proxy_url.as_deref(), policy.ip_family)
        .map_err(|e| e.to_string())?;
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
            ip_family: policy.ip_family,
            request_headers: effective_headers.clone(),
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
            ip_family: std::env::var("AFFLUX_IP_FAMILY")
                .map(|v| afflux_core::IpFamily::parse(&v))
                .unwrap_or_default(),
            request_headers,
            ..Self::default()
        }
    }
}

/// Detached, time-bounded OS-keychain attempt on its own Store connection.
/// Headless keyrings can block indefinitely (no secret service, keychain
/// prompt) or panic — neither may stall daemon startup or jobs. When a
/// key id is already recorded (`recorded_exists`), any failure is fatal
/// (fail-closed); otherwise the caller falls back to the key file.
#[cfg(not(target_os = "android"))]
fn keychain_attempt(
    data_dir: &Path,
    recorded_exists: bool,
) -> Result<Option<([u8; 32], afflux_store::KeyId)>, String> {
    let db_path = data_dir.join("afflux.db");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result: Result<([u8; 32], afflux_store::KeyId), String> = (|| {
            let mut store = Store::open(&db_path).map_err(|e| e.to_string())?;
            afflux_store::load_or_init_desktop_key(&mut store, "dev.afflux.app", "master-key-v1")
                .map_err(|e| e.to_string())
        })();
        let _ = tx.send(result);
    });
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(pair)) => Ok(Some(pair)),
        Ok(Err(e)) => {
            if recorded_exists {
                Err(e)
            } else {
                Ok(None)
            }
        }
        Err(_) => {
            if recorded_exists {
                Err("keychain timed out (fail-closed)".to_owned())
            } else {
                Ok(None)
            }
        }
    }
}

/// Returns the key-file key when it exists and matches the recorded id.
#[cfg(not(target_os = "android"))]
fn load_file_key_matching(
    recorded: Option<&str>,
    data_dir: &Path,
) -> Option<([u8; 32], afflux_store::KeyId)> {
    let recorded = recorded?;
    let bytes = std::fs::read(data_dir.join("master.key")).ok()?;
    let key: [u8; 32] = bytes.try_into().ok()?;
    let key_id = afflux_store::derive_key_id(&key);
    (afflux_store::key_id_hex(key_id) == recorded).then_some((key, key_id))
}

/// Loads or initializes the 256-bit credential master key (ADR-0008):
/// OS keychain on desktop (`load_or_init_desktop_key`), falling back to a
/// `0600` key file in the data dir when no keychain is available AND no
/// key id has been recorded yet. Once a key id is recorded in settings,
/// any keychain failure is fatal (fail-closed) — a fallback file would
/// mint a different key and orphan sealed records.
pub fn load_or_init_master_key(
    store: &mut Store,
    data_dir: &Path,
) -> Result<([u8; 32], afflux_store::KeyId), String> {
    #[cfg(not(target_os = "android"))]
    {
        let recorded = store
            .get_setting("master_key_id")
            .map_err(|e| e.to_string())?;
        match keychain_attempt(data_dir, recorded.is_some()) {
            Ok(Some(pair)) => {
                let hex = afflux_store::key_id_hex(pair.1);
                if recorded.is_none() {
                    // The attempt already recorded it via its own
                    // connection; set again idempotently on ours.
                    store
                        .set_setting("master_key_id", &hex)
                        .map_err(|e| e.to_string())?;
                }
                return Ok(pair);
            }
            Ok(None) => {
                // No usable keychain (headless): fall through to key file.
            }
            Err(e) => {
                // Keychain failed with a recorded id: rescue via the key
                // file when it is the recorded key (headless hosts that
                // originally fell back to the file have no keychain at
                // all — e.g. Linux without a default secret store).
                if let Some(pair) = load_file_key_matching(recorded.as_deref(), data_dir) {
                    return Ok(pair);
                }
                return Err(e);
            }
        }
    }
    #[cfg(target_os = "android")]
    {
        let _ = (store, data_dir);
        Err("OS keychain unavailable on Android in this build".to_owned())
    }
    #[cfg(not(target_os = "android"))]
    {
        std::fs::create_dir_all(data_dir).map_err(|e| format!("cannot create data dir: {e}"))?;
        let key_path = data_dir.join("master.key");
        let key: [u8; 32] = match std::fs::read(&key_path) {
            Ok(bytes) => bytes
                .try_into()
                .map_err(|_| "malformed master key file".to_owned())?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut key = [0u8; 32];
                rand::fill(&mut key);
                let mut opts = std::fs::OpenOptions::new();
                opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600);
                }
                let mut file = opts
                    .open(&key_path)
                    .map_err(|e| format!("cannot create master key file: {e}"))?;
                use std::io::Write;
                file.write_all(&key)
                    .map_err(|e| format!("cannot write master key file: {e}"))?;
                key
            }
            Err(e) => return Err(format!("cannot read master key file: {e}")),
        };
        let key_id = afflux_store::derive_key_id(&key);
        let key_id_hex = afflux_store::key_id_hex(key_id);
        if let Some(recorded) = store
            .get_setting("master_key_id")
            .map_err(|e| e.to_string())?
            && recorded != key_id_hex
        {
            return Err(format!(
                "master key file mismatch: recorded {recorded}, file {key_id_hex} (fail-closed)"
            ));
        }
        store
            .set_setting("master_key_id", &key_id_hex)
            .map_err(|e| e.to_string())?;
        Ok((key, key_id))
    }
}

impl Actor {
    /// Lazily loads (once) and caches the credential vault master key.
    pub(crate) fn master_key(&mut self) -> Option<([u8; 32], afflux_store::KeyId)> {
        if self.vault.is_none() {
            self.vault = Some(
                match load_or_init_master_key(&mut self.store, &self.data_dir) {
                    Ok(pair) => Some(pair),
                    Err(e) => {
                        eprintln!("warning: credential vault unavailable: {e}");
                        None
                    }
                },
            );
        }
        self.vault.flatten()
    }
}

/// Startup recovery: finish pending finalization intents (quarantining failures
/// so one poisoned intent cannot brick every other command) and mark jobs left
/// in `Downloading` by a dead process as `Paused`.
pub fn reconcile(store: &mut Store) -> Result<ReconcileReport, ServiceError> {
    let mut report = ReconcileReport::default();
    for intent in store.pending_finalization_intents()? {
        match afflux_core::finalize_intent(store, &intent) {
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
pub fn view_from_summary(s: &JobSummary) -> IpcJobView {
    IpcJobView {
        id: s.download_id.0,
        state: s.state.as_str().to_owned(),
        generation: s.generation.0,
        url: s.url.clone(),
        total_len: s.total_len,
        bytes_committed: s.bytes_committed,
        staging_path: s.staging_path.clone(),
        destination_path: s.destination_path.clone(),
    }
}

/// Creates the capture-style placeholder job row and seals per-download
/// headers into it (FK requires the row first). Resume repartitions the
/// placeholder (committed == 0) from a fresh probe and loads the secret.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_sealed_placeholder(
    store: &mut Store,
    key: &[u8; 32],
    key_id: afflux_store::KeyId,
    download_id: DownloadId,
    url: &str,
    expected_hash: &Option<(String, String)>,
    staging_path: &Path,
    destination_path: &Path,
    headers: &[(String, String)],
) -> Result<(), String> {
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
    store
        .create_http_job(&NewHttpJob {
            download_id,
            generation: Generation(1),
            url,
            identity: &identity,
            expected_hash: expected_hash
                .as_ref()
                .map(|(kind, hex)| (kind.as_str(), hex.as_str())),
            staging_path: &staging_path.to_string_lossy(),
            destination_path: &destination_path.to_string_lossy(),
            segments: &segments,
        })
        .map_err(|e| e.to_string())?;
    store
        .put_download_headers(key, key_id, download_id, &origin_of_url(url), headers)
        .map_err(|e| e.to_string())
}

#[cfg(all(test, not(target_os = "android")))]
mod tests {
    use super::*;

    #[test]
    fn recorded_file_key_rescues_when_keychain_disagrees() {
        // Simulates a headless host whose keychain cannot reproduce the
        // recorded (file) key: load must fall back to the matching file
        // key instead of failing closed permanently.
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
        let file_key = [42u8; 32];
        std::fs::write(dir.path().join("master.key"), file_key).unwrap();
        let hex = afflux_store::key_id_hex(afflux_store::derive_key_id(&file_key));
        store.set_setting("master_key_id", &hex).unwrap();

        let (key, key_id) = load_or_init_master_key(&mut store, dir.path()).unwrap();
        assert_eq!(key, file_key);
        assert_eq!(afflux_store::key_id_hex(key_id), hex);
    }
}

impl Actor {
    /// Creates a durable placeholder job for a browser capture and queues its
    /// download. Replies only after the job row is persisted, so a browser may
    /// safely cancel its own download once acknowledged.
    pub(crate) fn handle_capture(
        &mut self,
        url: String,
        filename: Option<String>,
        reply: Reply<IpcJobView>,
    ) {
        let result = (|| -> Result<DownloadId, String> {
            let download_id = self
                .store
                .allocate_download_id()
                .map_err(|e| e.to_string())?;
            let raw_name = filename
                .clone()
                .filter(|f| !f.trim().is_empty())
                .or_else(|| {
                    url.split(['?', '#'])
                        .next()
                        .and_then(|u| u.rsplit('/').next())
                        .map(str::to_owned)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| format!("afflux-{}.bin", download_id.0));
            let filename = sanitize_filename(&raw_name)
                .unwrap_or_else(|_| format!("afflux-{}.bin", download_id.0));
            let destination_path =
                resolve_unique_destination(&self.default_download_dir, &filename)
                    .map_err(|e| e.to_string())?;
            let staging_path = self
                .data_dir
                .join("staging")
                .join(format!("{}.part", download_id.0));
            if let Some(parent) = staging_path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let identity = afflux_domain::RepresentationIdentity {
                etag: None,
                last_modified: None,
                total_len: None,
            };
            let segments = [afflux_domain::SegmentLease {
                download_id,
                segment_id: afflux_domain::SegmentId(0),
                generation: Generation(1),
                start: 0,
                end_exclusive: afflux_core::UNBOUNDED_END,
                committed_cursor: 0,
            }];
            self.store
                .create_http_job(&afflux_store::NewHttpJob {
                    download_id,
                    generation: Generation(1),
                    url: &url,
                    identity: &identity,
                    expected_hash: None,
                    staging_path: &staging_path.to_string_lossy(),
                    destination_path: &destination_path.to_string_lossy(),
                    segments: &segments,
                })
                .map_err(|e| e.to_string())?;
            Ok(download_id)
        })();
        match result {
            Ok(download_id) => {
                self.pending.push_back(PendingWork::Resume {
                    id: download_id.0,
                    rate_limit_bps: None,
                    expected_hash: None,
                    waiters: vec![],
                });
                self.try_start_pending();
                self.emit_updated(download_id.0);
                let _ = reply.send(self.view(download_id.0));
            }
            Err(e) => {
                let _ = reply.send(Err(e));
            }
        }
    }
}
