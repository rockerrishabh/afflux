use afflux_cli::{
    CliError, DownloadOptions, daemon_endpoint, data_dir, download_dir, open_store_exclusive,
    reconcile, resume_download,
};
use afflux_domain::JobState;
use afflux_ipc::{DataDirLock, IpcRequest, IpcResponse, ServiceHandler, serve_ipc_endpoint};
use afflux_service::{AddSpec, RetryPolicy, ServiceHandle};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// `affluxd` — Afflux headless daemon.
///
/// Default mode: long-lived service daemon. Holds the exclusive data-dir lock,
/// reconciles the store, auto-resumes incomplete downloads, and serves the
/// local IPC endpoint (`afflux` CLI and future UI clients connect here).
/// `--once`: legacy standalone mode — reconcile, resume every incomplete job
/// sequentially in-process, then exit.
#[tokio::main]
async fn main() {
    std::process::exit(match run().await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("affluxd: error: {err}");
            1
        }
    });
}

async fn run() -> Result<i32, CliError> {
    // Accept --data-dir <path> (probe-style invocation) by mapping it onto
    // the AFFLUX_DATA_DIR env var the rest of the process already honours.
    let mut arg_iter = std::env::args().skip(1).peekable();
    while let Some(arg) = arg_iter.next() {
        if arg == "--data-dir"
            && let Some(value) = arg_iter.next()
        {
            // SAFETY: startup, before any worker threads read the environment.
            unsafe { std::env::set_var("AFFLUX_DATA_DIR", value) };
        }
    }
    if std::env::args().any(|a| a == "--once") {
        run_once().await
    } else {
        run_daemon().await
    }
}

async fn run_once() -> Result<i32, CliError> {
    let (mut store, _data_dir, _lock) = open_store_exclusive()?;
    let report = reconcile(&mut store)?;
    println!(
        "affluxd: reconciled ({} finalized, {} stale paused)",
        report.finalized, report.stale_paused
    );

    let cancel = Arc::new(AtomicBool::new(false));
    {
        let cancel = Arc::clone(&cancel);
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.store(true, Ordering::Relaxed);
            }
        });
    }
    let mut opts = DownloadOptions {
        checkpoint_interval: Duration::from_millis(250),
        cancel,
        ..DownloadOptions::default()
    };

    let resumable: Vec<(u64, String, String)> = store
        .list_jobs()?
        .into_iter()
        .filter(|j| {
            matches!(
                j.state,
                JobState::Paused
                    | JobState::Failed
                    | JobState::Queued
                    | JobState::Probing
                    | JobState::RetryScheduled
                    | JobState::Downloading
            )
        })
        .map(|j| (j.download_id.0, format!("{:?}", j.state), j.url.clone()))
        .collect();

    if resumable.is_empty() {
        println!("affluxd: no resumable jobs");
        return Ok(0);
    }

    let mut failures = 0;
    for (id, state, url) in &resumable {
        println!("affluxd: resuming #{id} ({state}) {url}");
        match resume_download(&mut store, afflux_domain::DownloadId(*id), None, &mut opts).await {
            Ok((view, _outcome)) => {
                println!("affluxd: #{} -> {}", view.id, view.state);
            }
            Err(err) => {
                failures += 1;
                eprintln!("affluxd: #{id} failed: {err}");
            }
        }
    }
    Ok(if failures > 0 { 1 } else { 0 })
}

fn service_handler(handle: ServiceHandle) -> ServiceHandler {
    Arc::new(move |req| {
        let handle = handle.clone();
        Box::pin(async move {
            match req {
                IpcRequest::Ping => IpcResponse::Pong,
                IpcRequest::Handshake { .. } => IpcResponse::HandshakeOk {
                    protocol_version: afflux_ipc::PROTOCOL_VERSION,
                },
                IpcRequest::AddDownload {
                    url,
                    dir,
                    name,
                    segments,
                    rate_limit_bps,
                    hash_kind,
                    hash_value,
                } => match handle
                    .add(AddSpec {
                        url,
                        dir: dir.map(PathBuf::from),
                        name,
                        segments,
                        rate_limit_bps,
                        expected_hash: match (hash_kind, hash_value) {
                            (Some(kind), Some(hex)) => Some((kind, hex)),
                            _ => None,
                        },
                    })
                    .await
                {
                    Ok(job) => IpcResponse::ServiceJob { job },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::ListDownloads => match handle.list().await {
                    Ok(jobs) => IpcResponse::ServiceJobList { jobs },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::PauseDownload { id } => match handle.pause(id).await {
                    Ok(job) => IpcResponse::ServiceJob { job },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::ResumeDownload {
                    id,
                    rate_limit_bps,
                    hash_kind,
                    hash_value,
                    url,
                } => {
                    match handle
                        .resume(
                            id,
                            rate_limit_bps,
                            match (hash_kind, hash_value) {
                                (Some(kind), Some(hex)) => Some((kind, hex)),
                                _ => None,
                            },
                            url,
                        )
                        .await
                    {
                        Ok(job) => IpcResponse::ServiceJob { job },
                        Err(reason) => IpcResponse::ServiceError { reason },
                    }
                }
                IpcRequest::RemoveDownload { id } => match handle.remove(id).await {
                    Ok(job) => IpcResponse::ServiceJob { job },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::Shutdown => {
                    handle.shutdown().await;
                    IpcResponse::ShutdownOk
                }
                IpcRequest::SubmitCapture {
                    handoff_id,
                    url,
                    filename,
                    ..
                } => {
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        IpcResponse::CaptureRejected {
                            handoff_id,
                            reason: "unsupported URL scheme".to_owned(),
                        }
                    } else {
                        // Accept only after the job is durably recorded; the
                        // browser may then safely cancel its own download.
                        match handle.capture(url, filename).await {
                            Ok(_) => IpcResponse::CaptureAccepted { handoff_id },
                            Err(reason) => IpcResponse::CaptureRejected { handoff_id, reason },
                        }
                    }
                }
                IpcRequest::AbortProvisional { handoff_id } => IpcResponse::Aborted { handoff_id },
            }
        })
    })
}

async fn run_daemon() -> Result<i32, CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let lock = DataDirLock::try_acquire(&dir)?;
    let pid_path = dir.join("affluxd.pid");

    let policy = RetryPolicy {
        stall_timeout: std::env::var("AFFLUX_STALL_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or(RetryPolicy::default().stall_timeout),
        global_rate_bps: std::env::var("AFFLUX_GLOBAL_LIMIT_BPS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|rate| *rate > 0),
        connection_rate_bps: std::env::var("AFFLUX_CONNECTION_LIMIT_BPS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|rate| *rate > 0),
        force_http2: matches!(
            std::env::var("AFFLUX_FORCE_HTTP2").as_deref(),
            Ok("1") | Ok("true")
        ),
        ..RetryPolicy::default()
    };
    let handle = ServiceHandle::start_with_policy(dir.clone(), download_dir(), lock, policy)
        .await
        .map_err(|e| CliError::Message(e.to_string()))?;
    // Pidfile only once the service is up (still just before serving; clients
    // should treat connectability, not pidfile presence, as readiness).
    std::fs::write(&pid_path, std::process::id().to_string())?;
    let endpoint = daemon_endpoint(&dir);
    let mut shutdown_watch = handle.shutdown_watch();
    let serve = serve_ipc_endpoint(&endpoint, service_handler(handle.clone()));

    println!("affluxd: serving (pid {})", std::process::id());
    tokio::select! {
        result = serve => {
            if let Err(err) = result {
                let _ = std::fs::remove_file(&pid_path);
                return Err(CliError::Message(format!("serve failed: {err}")));
            }
        }
        ctrl = tokio::signal::ctrl_c() => {
            if ctrl.is_ok() {
                handle.shutdown().await;
            }
        }
        changed = shutdown_watch.changed() => {
            let _ = changed;
            // Grace period so the ShutdownOk response can flush to the client
            // before this process exits.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let _ = std::fs::remove_file(&pid_path);
    Ok(0)
}
