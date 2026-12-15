//! 100-kill qualification suite (Phase 1 exit gate).
//!
//! Gated by `AFFLUX_KILL_SUITE=1` (skipped in normal test runs; dedicated CI
//! job on Ubuntu). Each iteration downloads via a real `affluxd` daemon,
//! kills it mid-transfer (hard kill at a seeded progress point, or a
//! deterministic `AFFLUX_FAILPOINT` exit inside the engine), restarts the
//! daemon, resumes, and asserts: DB integrity ok, cursor progress monotonic,
//! destination never published early, final SHA-256 exact.
//!
//! Set `AFFLUX_KILL_COUNT=<n>` to stride-sample n of the 100 scenarios.

use afflux_store::Store;
use afflux_testserver::start_test_server;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tempfile::tempdir;
use tokio::process::{Child, Command};

const PAYLOAD_LEN: usize = 512 * 1024;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum Scenario {
    Transfer { segments: u32 },
    Failpoint(&'static str),
    CrossVolume,
    RetryKill,
}

fn build_scenarios(cross_volume_available: bool) -> Vec<Scenario> {
    let mut v = Vec::new();
    for _ in 0..15 {
        v.push(Scenario::Transfer { segments: 1 });
    }
    for _ in 0..20 {
        v.push(Scenario::Transfer { segments: 4 });
    }
    for _ in 0..15 {
        v.push(Scenario::Transfer { segments: 8 });
    }
    for _ in 0..10 {
        v.push(Scenario::Failpoint("after-sync-before-commit"));
    }
    for _ in 0..10 {
        v.push(Scenario::Failpoint("after-commit"));
    }
    for _ in 0..10 {
        v.push(Scenario::Failpoint("before-finalize-intent"));
    }
    for _ in 0..10 {
        v.push(Scenario::Failpoint("after-finalize-intent"));
    }
    if cross_volume_available {
        for _ in 0..5 {
            v.push(Scenario::CrossVolume);
        }
    } else {
        for _ in 0..5 {
            v.push(Scenario::Transfer { segments: 1 });
        }
    }
    for _ in 0..5 {
        v.push(Scenario::RetryKill);
    }
    v
}

fn alt_volume_root() -> Option<PathBuf> {
    let temp_root = std::path::absolute(std::env::temp_dir()).ok()?;
    let temp_drive = temp_root.components().next()?.as_os_str().to_owned();
    for letter in b'C'..=b'Z' {
        let root = PathBuf::from(format!("{}:\\", letter as char));
        if root.exists() && root.as_os_str() != temp_drive.as_os_str() {
            return Some(root);
        }
    }
    None
}

fn afflux_bin() -> &'static str {
    env!("CARGO_BIN_EXE_afflux")
}

fn affluxd_bin() -> &'static str {
    env!("CARGO_BIN_EXE_affluxd")
}

async fn wait_for_pidfile(data: &Path) -> u32 {
    let pid_path = data.join("affluxd.pid");
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = std::fs::read_to_string(&pid_path)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pidfile never appeared"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn spawn_daemon(data: &Path, downloads: &Path, extra_env: &[(&str, &str)]) -> (Child, PathBuf) {
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(data.join("affluxd.log"))
        .expect("daemon log");
    let mut cmd = Command::new(affluxd_bin());
    cmd.env("AFFLUX_DATA_DIR", data)
        .env("AFFLUX_DOWNLOAD_DIR", downloads)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let child = cmd.spawn().expect("spawn affluxd");
    (child, data.join("affluxd.pid"))
}

async fn stop_daemon(child: &mut Child, pid_path: &Path) {
    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
    let _ = std::fs::remove_file(pid_path);
}

async fn run_afflux(data: &Path, downloads: &Path, args: &[&str]) -> std::process::Output {
    Command::new(afflux_bin())
        .args(args)
        .env("AFFLUX_DATA_DIR", data)
        .env("AFFLUX_DOWNLOAD_DIR", downloads)
        .output()
        .await
        .expect("run afflux")
}

fn job_bytes(data: &Path, job_id: u64) -> Option<u64> {
    let store = Store::open(&data.join("afflux.db")).ok()?;
    store
        .list_jobs()
        .ok()?
        .into_iter()
        .find(|j| j.download_id.0 == job_id)
        .map(|j| j.bytes_committed)
}

fn newest_job_id(data: &Path, after: u64) -> Option<u64> {
    let store = Store::open(&data.join("afflux.db")).ok()?;
    store
        .list_jobs()
        .ok()?
        .into_iter()
        .map(|j| j.download_id.0)
        .filter(|id| *id > after)
        .max()
}

fn integrity_ok(data: &Path) -> bool {
    let conn = match rusqlite::Connection::open(data.join("afflux.db")) {
        Ok(c) => c,
        Err(_) => return false,
    };
    conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
        .map(|v| v == "ok")
        .unwrap_or(false)
}

async fn poll_until<F: FnMut() -> bool>(mut f: F, timeout: Duration, what: &str) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if f() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn kill_suite_100() {
    if std::env::var("AFFLUX_KILL_SUITE").ok().as_deref() != Some("1") {
        eprintln!("skipping 100-kill suite (set AFFLUX_KILL_SUITE=1)");
        return;
    }
    let payload = deterministic_bytes(PAYLOAD_LEN, 99);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    // Transfer-kill scenarios use a larger payload so the kill target is
    // reachable between 250ms checkpoints (512 KiB at 8 segments can finish
    // entirely between two polls).
    let big_payload = deterministic_bytes(4 * 1024 * 1024, 99);
    let big_server = start_test_server(big_payload.clone(), big_payload.clone())
        .await
        .unwrap();
    let data_tmp = tempdir().unwrap();
    let downloads_tmp = tempdir().unwrap();
    let data = data_tmp.path().to_path_buf();
    let downloads = downloads_tmp.path().to_path_buf();

    let alt_root = alt_volume_root();
    let mut scenarios = build_scenarios(alt_root.is_some());
    assert_eq!(scenarios.len(), 100);
    if let Ok(count) = std::env::var("AFFLUX_KILL_COUNT")
        && let Ok(n) = count.parse::<usize>()
        && n > 0
        && n < scenarios.len()
    {
        let step = scenarios.len() as f64 / n as f64;
        scenarios = (0..n)
            .map(|i| scenarios[(i as f64 * step) as usize])
            .collect();
    }
    let total = scenarios.len();
    eprintln!("kill suite: running {total} scenarios");

    let mut lcg: u64 = 0x1234_5678_9abc_def0;
    let mut next_frac = move |max_pct: u64| {
        lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((lcg >> 33) % (max_pct - 9) + 10) as u64 // 10..=max_pct percent
    };

    for (idx, scenario) in scenarios.into_iter().enumerate() {
        server.state.set_stall_first_requests(0);
        big_server.state.set_stall_first_requests(0);
        let segments = match scenario {
            Scenario::Transfer { segments } => segments,
            Scenario::CrossVolume => 2,
            Scenario::Failpoint(_) | Scenario::RetryKill => 2,
        };
        let (server, payload_ref): (&_, &Vec<u8>) = match scenario {
            Scenario::Transfer { .. } | Scenario::CrossVolume => (&big_server, &big_payload),
            _ => (&server, &payload),
        };
        let url = match scenario {
            Scenario::RetryKill => {
                server.state.set_stall_first_requests(1);
                format!("{}/stall-first/2000", server.base_url())
            }
            Scenario::Transfer { .. } | Scenario::CrossVolume => {
                format!("{}/slow/25", server.base_url())
            }
            _ => format!("{}/slow/15", server.base_url()),
        };
        let mut iter_downloads = downloads.join(format!("iter{idx}"));
        if matches!(scenario, Scenario::CrossVolume)
            && let Some(root) = &alt_root
        {
            iter_downloads = root.join(format!("afflux-kill-{}-{idx}", std::process::id()));
        }
        std::fs::create_dir_all(&iter_downloads).unwrap();
        let dest = iter_downloads.join("payload.bin");
        let prev_max_id = newest_job_id(&data, 0).unwrap_or(0);

        let mut extra_env: Vec<(&str, &str)> = Vec::new();
        if let Scenario::Failpoint(fp) = scenario {
            extra_env.push(("AFFLUX_FAILPOINT", fp));
        }
        if matches!(scenario, Scenario::RetryKill) {
            extra_env.push(("AFFLUX_STALL_TIMEOUT_MS", "250"));
        }
        let (mut daemon, pid_path) = spawn_daemon(&data, &downloads, &extra_env);
        let _pid = wait_for_pidfile(&data).await;

        let mut add_child = Command::new(afflux_bin())
            .args([
                "add",
                &url,
                "--name",
                "payload.bin",
                "--segments",
                &segments.to_string(),
                "--dir",
                &iter_downloads.to_string_lossy(),
                "--json",
            ])
            .env("AFFLUX_DATA_DIR", &data)
            .env("AFFLUX_DOWNLOAD_DIR", &downloads)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn afflux add");

        match scenario {
            Scenario::Transfer { .. } | Scenario::CrossVolume => {
                let job_id = poll_until(
                    || newest_job_id(&data, prev_max_id).is_some(),
                    Duration::from_secs(20),
                    "job row",
                )
                .await;
                let _ = job_id;
                let job_id = newest_job_id(&data, prev_max_id).unwrap();
                let cap_pct = if segments >= 8 || matches!(scenario, Scenario::CrossVolume) {
                    60
                } else {
                    89
                };
                let target = (payload_ref.len() as u64) * next_frac(cap_pct) / 100;
                let mut samples: Vec<u64> = Vec::new();
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                loop {
                    if let Some(bytes) = job_bytes(&data, job_id) {
                        if samples.last() != Some(&bytes) {
                            samples.push(bytes);
                        }
                        if bytes >= target {
                            break;
                        }
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "iter {idx}: never reached kill target {target}"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                assert!(
                    samples.windows(2).all(|w| w[0] <= w[1]),
                    "iter {idx}: non-monotonic progress {samples:?}"
                );
                daemon.start_kill().unwrap();
                let _ = daemon.wait().await;
                assert!(!dest.exists(), "iter {idx}: dest published before kill");
            }
            Scenario::Failpoint(_) | Scenario::RetryKill => {
                if matches!(scenario, Scenario::RetryKill) {
                    // Kill during the stall/backoff window after the job row exists.
                    poll_until(
                        || newest_job_id(&data, prev_max_id).is_some(),
                        Duration::from_secs(20),
                        "job row",
                    )
                    .await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    daemon.start_kill().unwrap();
                }
                let _ = tokio::time::timeout(Duration::from_secs(60), daemon.wait()).await;
                assert!(!dest.exists(), "iter {idx}: dest published at failpoint");
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(15), add_child.wait()).await;
        let _ = std::fs::remove_file(&pid_path);

        // Restart daemon (no failpoints) and resume to completion.
        let (mut daemon2, pid_path2) = spawn_daemon(&data, &downloads, &[]);
        let _pid2 = wait_for_pidfile(&data).await;
        let job_id = newest_job_id(&data, prev_max_id).expect("job exists after restart");
        let out = run_afflux(
            &data,
            &downloads,
            &["resume", &job_id.to_string(), "--json"],
        )
        .await;
        assert!(
            out.status.success(),
            "iter {idx} ({scenario:?}) resume failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let view: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(view["state"], "Complete", "iter {idx} ({scenario:?})");
        assert!(integrity_ok(&data), "iter {idx}: sqlite integrity");
        let actual_hash =
            afflux_core::compute_hash_file(afflux_core::HashKind::Sha256, &dest).unwrap();
        let expected_hash = afflux_core::compute_hash_file(afflux_core::HashKind::Sha256, &{
            let p = downloads.join("expected.bin");
            std::fs::write(&p, payload_ref).unwrap();
            p
        })
        .unwrap();
        assert_eq!(actual_hash, expected_hash, "iter {idx} ({scenario:?}) hash");
        assert_eq!(std::fs::read(&dest).unwrap(), *payload_ref);

        stop_daemon(&mut daemon2, &pid_path2).await;
        if matches!(scenario, Scenario::CrossVolume) {
            let _ = std::fs::remove_dir_all(&iter_downloads);
        }
        eprintln!("kill suite iter {idx} ok ({scenario:?})");
    }
    eprintln!("kill suite: all {total} iterations passed");
}
