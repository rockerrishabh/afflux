use afflux_cli::{CliError, DownloadOptions, open_store_exclusive, reconcile, resume_download};
use afflux_domain::JobState;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Headless standalone entry point (Phase 1): reconciles the store on startup,
/// then resumes every incomplete job sequentially and exits. The long-lived
/// IPC daemon loop arrives with the service actor in a later slice.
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
        match resume_download(&mut store, afflux_domain::DownloadId(*id), &mut opts).await {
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
