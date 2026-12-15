use afflux_store::Store;
use afflux_testserver::start_test_server;
use std::process::Stdio;
use std::time::Duration;
use tempfile::tempdir;
use tokio::process::Command;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

fn afflux_command(
    data_dir: &std::path::Path,
    download_dir: &std::path::Path,
    args: &[&str],
) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_afflux"));
    cmd.args(args)
        .env("AFFLUX_DATA_DIR", data_dir)
        .env("AFFLUX_DOWNLOAD_DIR", download_dir);
    cmd
}

async fn run_afflux(
    data_dir: &std::path::Path,
    download_dir: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    afflux_command(data_dir, download_dir, args)
        .output()
        .await
        .expect("run afflux")
}

#[tokio::test]
async fn add_list_and_resume_complete_download() {
    let payload = deterministic_bytes(256 * 1024, 7);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/slow/10", server.base_url());

    let out = run_afflux(
        data.path(),
        downloads.path(),
        &[
            "add",
            &url,
            "--name",
            "payload.bin",
            "--segments",
            "4",
            "--json",
        ],
    )
    .await;
    assert!(
        out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(view["state"], "Complete");
    assert_eq!(view["total_len"], payload.len());
    assert_eq!(view["bytes_committed"], payload.len());
    let dest = std::path::PathBuf::from(view["destination_path"].as_str().unwrap());
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    assert!(!std::path::PathBuf::from(view["staging_path"].as_str().unwrap()).exists());

    let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["state"], "Complete");

    // Resume on a complete job is an idempotent no-op.
    let out = run_afflux(data.path(), downloads.path(), &["resume", "1", "--json"]).await;
    assert!(
        out.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(view["state"], "Complete");
}

#[tokio::test]
async fn killed_download_resumes_from_sqlite_checkpoint() {
    let payload = deterministic_bytes(512 * 1024, 23);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/slow/30", server.base_url());

    let mut child = afflux_command(
        data.path(),
        downloads.path(),
        &[
            "add",
            &url,
            "--name",
            "payload.bin",
            "--segments",
            "1",
            "--json",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("spawn afflux add");

    // Wait until the periodic checkpoint has durably committed some bytes.
    let db_path = data.path().join("afflux.db");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut committed = 0u64;
    while std::time::Instant::now() < deadline {
        if db_path.exists()
            && let Ok(store) = Store::open(&db_path)
            && let Ok(jobs) = store.list_jobs()
            && let Some(job) = jobs.first()
        {
            committed = job.bytes_committed;
            if committed > 0 && committed < payload.len() as u64 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        committed > 0 && committed < payload.len() as u64,
        "expected a partial checkpoint, got {committed}"
    );

    child.start_kill().unwrap();
    let _ = child.wait().await;

    // A fresh CLI invocation reconciles the stale Downloading job to Paused.
    let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list[0]["state"], "Paused");
    let partial: u64 = list[0]["bytes_committed"].as_u64().unwrap();
    assert!(
        partial > 0 && partial < payload.len() as u64,
        "partial={partial}"
    );

    let out = run_afflux(data.path(), downloads.path(), &["resume", "1", "--json"]).await;
    assert!(
        out.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(view["state"], "Complete");
    let dest = std::path::PathBuf::from(view["destination_path"].as_str().unwrap());
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[tokio::test]
async fn second_mutating_process_rejected_while_download_running() {
    let payload = deterministic_bytes(512 * 1024, 23);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/slow/50", server.base_url());

    let mut child = afflux_command(
        data.path(),
        downloads.path(),
        &[
            "add",
            &url,
            "--name",
            "payload.bin",
            "--segments",
            "1",
            "--json",
        ],
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .expect("spawn afflux add");

    let db_path = data.path().join("afflux.db");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut committed = 0u64;
    while std::time::Instant::now() < deadline {
        if db_path.exists()
            && let Ok(store) = Store::open(&db_path)
            && let Ok(jobs) = store.list_jobs()
            && let Some(job) = jobs.first()
        {
            committed = job.bytes_committed;
            if committed > 0 {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(committed > 0, "download never checkpointed");

    // Read-only list works without the lock.
    let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
    assert!(
        out.status.success(),
        "list during download failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A second mutating process is rejected cleanly.
    let out = run_afflux(
        data.path(),
        downloads.path(),
        &["add", &url, "--name", "second.bin", "--json"],
    )
    .await;
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already owned"),
        "expected lock rejection, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    child.start_kill().unwrap();
    let _ = child.wait().await;
}

#[tokio::test]
async fn poisoned_finalization_intent_does_not_block_list() {
    use afflux_domain::http::RepresentationIdentity;
    use afflux_domain::segment::partition_static;
    use afflux_domain::{CollisionPolicy, DownloadId, FinalizationIntent, Generation};
    use afflux_store::NewHttpJob;

    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let staging_dir = data.path().join("staging");
    std::fs::create_dir_all(&staging_dir).unwrap();
    let staging = staging_dir.join("1.part");
    std::fs::write(&staging, vec![9u8; 100]).unwrap();
    // Destination parent does not exist: rename/copy in finalize will fail.
    let dest = data.path().join("missing-dir").join("dest.bin");

    let dl = DownloadId(1);
    let generation = Generation(1);
    let segs = partition_static(dl, generation, 100, 1);
    let identity = RepresentationIdentity {
        etag: Some("\"v1\"".to_owned()),
        last_modified: None,
        total_len: Some(100),
    };
    {
        let mut store = Store::open(&data.path().join("afflux.db")).unwrap();
        let staging_str = staging.to_string_lossy().into_owned();
        let dest_str = dest.to_string_lossy().into_owned();
        store
            .create_http_job(&NewHttpJob {
                download_id: dl,
                generation,
                url: "http://example/file",
                identity: &identity,
                staging_path: &staging_str,
                destination_path: &dest_str,
                segments: &segs,
            })
            .unwrap();
        store
            .record_finalization_intent(&FinalizationIntent {
                download_id: dl,
                generation,
                staging_path: staging_str,
                destination_path: dest_str,
                expected_len: 100,
                sha256_hex: None,
                collision_policy: CollisionPolicy::FailOnConflict,
            })
            .unwrap();
    }

    // The poisoned intent is quarantined: list still succeeds and shows the job.
    let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
    assert!(
        out.status.success(),
        "list blocked by poisoned intent: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("quarantined"),
        "expected quarantine warning, got: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
}
