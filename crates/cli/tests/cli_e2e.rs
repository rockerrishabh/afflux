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

async fn wait_for_checkpoint(db_path: &std::path::Path, total: u64) -> u64 {
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut committed = 0u64;
    while std::time::Instant::now() < deadline {
        if db_path.exists()
            && let Ok(store) = Store::open(db_path)
            && let Ok(jobs) = store.list_jobs()
            && let Some(job) = jobs.first()
        {
            committed = job.bytes_committed;
            if committed > 0 && committed < total {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    committed
}

async fn wait_for_pidfile(data_dir: &std::path::Path) -> u32 {
    let pid_path = data_dir.join("affluxd.pid");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(&pid_path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("affluxd pidfile never appeared");
}

async fn stop_daemon(data_dir: &std::path::Path, download_dir: &std::path::Path) {
    let _ = run_afflux(data_dir, download_dir, &["stop"]).await;
    let pid_path = data_dir.join("affluxd.pid");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pid_path.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .output();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .output();
    }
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

    stop_daemon(data.path(), downloads.path()).await;
}

#[tokio::test]
async fn killed_daemon_download_resumes_from_sqlite_checkpoint() {
    let payload = deterministic_bytes(512 * 1024, 23);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/slow/30", server.base_url());

    // CLI add blocks on the daemon waiter; the download itself runs in affluxd.
    let mut add_child = afflux_command(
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

    let committed = wait_for_checkpoint(&data.path().join("afflux.db"), payload.len() as u64).await;
    assert!(
        committed > 0 && committed < payload.len() as u64,
        "expected a partial checkpoint, got {committed}"
    );

    // Kill the daemon mid-download; the blocked CLI client exits with an IPC error.
    let daemon_pid = wait_for_pidfile(data.path()).await;
    kill_pid(daemon_pid);
    let _ = add_child.wait().await;

    // A fresh CLI invocation reconciles the stale Downloading job to Paused
    // (direct fallback, since the daemon is gone).
    let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list[0]["state"], "Paused");
    let partial: u64 = list[0]["bytes_committed"].as_u64().unwrap();
    assert!(
        partial > 0 && partial < payload.len() as u64,
        "partial={partial}"
    );

    // Resume spawns a fresh daemon, which auto-resumes and completes the job.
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

    stop_daemon(data.path(), downloads.path()).await;
}

#[tokio::test]
async fn second_daemon_rejected_while_first_holds_lock() {
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_affluxd"))
        .env("AFFLUX_DATA_DIR", data.path())
        .env("AFFLUX_DOWNLOAD_DIR", downloads.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn affluxd");
    let _pid = wait_for_pidfile(data.path()).await;

    // Read-only list works while the daemon holds the lock. Poll until the
    // daemon is fully serving: during startup list may take the direct-store
    // fallback and race the daemon's own store open/migrations.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let out = loop {
        let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
        if out.status.success() || std::time::Instant::now() >= deadline {
            break out;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A second daemon on the same data dir is rejected by the exclusive lock.
    let second = Command::new(env!("CARGO_BIN_EXE_affluxd"))
        .env("AFFLUX_DATA_DIR", data.path())
        .env("AFFLUX_DOWNLOAD_DIR", downloads.path())
        .output()
        .await
        .expect("run second affluxd");
    assert!(!second.status.success());
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already owned"),
        "expected lock rejection, got: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    stop_daemon(data.path(), downloads.path()).await;
    let _ = daemon.wait().await;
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
                expected_hash: None,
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

#[tokio::test]
async fn limit_rate_paces_download_via_daemon() {
    let payload = deterministic_bytes(128 * 1024, 53);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/slow/2", server.base_url());

    let start = std::time::Instant::now();
    let out = run_afflux(
        data.path(),
        downloads.path(),
        &[
            "add",
            &url,
            "--name",
            "payload.bin",
            "--segments",
            "1",
            "--limit-rate",
            "16K",
            "--json",
        ],
    )
    .await;
    let elapsed = start.elapsed();
    assert!(
        out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(view["state"], "Complete");
    assert_eq!(
        std::fs::read(view["destination_path"].as_str().unwrap()).unwrap(),
        payload
    );
    // 128 KiB at 16 KiB/s with 16 KiB burst takes ~7s.
    assert!(
        elapsed >= Duration::from_secs(5),
        "per-download limit did not pace: {elapsed:?}"
    );
    stop_daemon(data.path(), downloads.path()).await;
}

#[tokio::test]
async fn capture_creates_durable_job_via_daemon() {
    use afflux_ipc::{IpcRequest, IpcResponse, client_roundtrip};

    let payload = deterministic_bytes(64 * 1024, 97);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();

    let mut daemon = Command::new(env!("CARGO_BIN_EXE_affluxd"))
        .env("AFFLUX_DATA_DIR", data.path())
        .env("AFFLUX_DOWNLOAD_DIR", downloads.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn affluxd");
    let _pid = wait_for_pidfile(data.path()).await;

    let url = format!("{}/slow/5", server.base_url());
    // The pidfile appears before the daemon serves; poll Ping until connectable.
    let endpoint = afflux_cli::daemon_endpoint(data.path());
    let ping_deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        match client_roundtrip(&endpoint, &IpcRequest::Ping).await {
            Ok(IpcResponse::Pong) => break,
            _ => {
                assert!(
                    std::time::Instant::now() < ping_deadline,
                    "daemon never became connectable"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    let resp = client_roundtrip(
        &afflux_cli::daemon_endpoint(data.path()),
        &IpcRequest::SubmitCapture {
            handoff_id: "cap-1".to_owned(),
            url,
            filename: Some("cap.bin".to_owned()),
            referrer: None,
            user_agent: None,
        },
    )
    .await
    .unwrap();
    assert!(
        matches!(resp, IpcResponse::CaptureAccepted { .. }),
        "expected durable capture acceptance, got {resp:?}"
    );

    // The job must exist in the store and complete with exact content.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let dest = loop {
        let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let job = list
            .as_array()
            .unwrap()
            .first()
            .expect("capture job listed");
        if job["state"] == "Complete" {
            break std::path::PathBuf::from(job["destination_path"].as_str().unwrap());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "capture job never completed: {job}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(std::fs::read(&dest).unwrap(), payload);

    stop_daemon(data.path(), downloads.path()).await;
    let _ = daemon.wait().await;
}

#[tokio::test]
async fn hash_flags_verify_and_reject() {
    let payload = deterministic_bytes(64 * 1024, 71);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let src = downloads.path().join("src.bin");
    std::fs::write(&src, &payload).unwrap();
    let md5_hex = afflux_core::compute_hash_file(afflux_core::HashKind::Md5, &src).unwrap();
    let url = format!("{}/slow/5", server.base_url());

    let out = run_afflux(
        data.path(),
        downloads.path(),
        &[
            "add",
            &url,
            "--name",
            "ok.bin",
            "--segments",
            "2",
            "--md5",
            &md5_hex,
            "--json",
        ],
    )
    .await;
    assert!(
        out.status.success(),
        "md5-verified add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(view["state"], "Complete");
    assert_eq!(
        std::fs::read(view["destination_path"].as_str().unwrap()).unwrap(),
        payload
    );

    let out = run_afflux(
        data.path(),
        downloads.path(),
        &[
            "add",
            &url,
            "--name",
            "bad.bin",
            "--segments",
            "1",
            "--sha256",
            &"00".repeat(32),
            "--json",
        ],
    )
    .await;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"));

    let out = run_afflux(data.path(), downloads.path(), &["list", "--json"]).await;
    assert!(out.status.success());
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let bad = list
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["destination_path"].as_str().unwrap().ends_with("bad.bin"))
        .expect("bad job listed");
    assert_eq!(bad["state"], "Failed");

    stop_daemon(data.path(), downloads.path()).await;
}

#[tokio::test]
async fn cli_version_and_help_succeed() {
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let ver = run_afflux(data.path(), downloads.path(), &["--version"]).await;
    assert!(ver.status.success());
    assert!(String::from_utf8_lossy(&ver.stdout).contains("afflux "));

    let help = run_afflux(data.path(), downloads.path(), &["--help"]).await;
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("native-host install"));
}
