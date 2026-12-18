use afflux_cli::{CliError, daemon_endpoint, data_dir, download_dir};
use afflux_ipc::{DataDirLock, serve_ipc_endpoint};
use afflux_service::{RetryPolicy, ServiceHandle};
use std::time::Duration;

/// `affluxd` — Afflux headless daemon.
///
/// Default mode: long-lived service daemon. Holds the exclusive data-dir lock,
/// reconciles the store, auto-resumes incomplete downloads, and serves the
/// local IPC endpoint.
/// `--once`: reconcile, auto-resume incomplete jobs via `afflux-service`, wait
/// for active transfers to finish, then exit.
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

fn is_active_state(state: &str) -> bool {
    matches!(
        state,
        "Queued" | "Probing" | "Downloading" | "Verifying" | "Finalizing" | "RetryScheduled"
    )
}

async fn run_once() -> Result<i32, CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let lock = DataDirLock::try_acquire(&dir)?;
    let policy = RetryPolicy::from_env();
    let handle = ServiceHandle::start_with_policy(dir, download_dir(), lock, policy)
        .await
        .map_err(|e| CliError::Message(e.to_string()))?;

    let ctrl_handle = handle.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            ctrl_handle.shutdown().await;
        }
    });

    let mut events = handle.subscribe();
    loop {
        let jobs = handle.list().await.map_err(CliError::Message)?;
        if !jobs.iter().any(|j| is_active_state(&j.state)) {
            let failures = jobs.iter().filter(|j| j.state == "Failed").count();
            for j in &jobs {
                println!("affluxd: #{} -> {} ({})", j.id, j.state, j.destination_path);
            }
            handle.shutdown().await;
            return Ok(if failures > 0 { 1 } else { 0 });
        }
        tokio::select! {
            _ = events.recv() => {}
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
    }
}

async fn run_daemon() -> Result<i32, CliError> {
    let dir = data_dir();
    std::fs::create_dir_all(dir.join("staging"))?;
    let lock = DataDirLock::try_acquire(&dir)?;
    let pid_path = dir.join("affluxd.pid");

    let policy = RetryPolicy::from_env();
    let handle = ServiceHandle::start_with_policy(dir.clone(), download_dir(), lock, policy)
        .await
        .map_err(|e| CliError::Message(e.to_string()))?;
    std::fs::write(&pid_path, std::process::id().to_string())?;
    let endpoint = daemon_endpoint(&dir);
    let mut shutdown_watch = handle.shutdown_watch();
    let serve = serve_ipc_endpoint(&endpoint, afflux_service::ipc_handler(handle.clone()));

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
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let _ = std::fs::remove_file(&pid_path);
    Ok(0)
}
