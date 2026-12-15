use afflux_ipc::DataDirLock;
use afflux_service::{AddSpec, RetryPolicy, ServiceHandle};
use afflux_testserver::start_test_server;
use std::time::Duration;
use tempfile::tempdir;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

fn fast_policy(max_attempts: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(50),
        stall_timeout: Duration::from_millis(250),
        global_rate_bps: None,
        connection_rate_bps: None,
    }
}

#[tokio::test]
async fn retries_stalled_requests_until_complete() {
    let payload = deterministic_bytes(64 * 1024, 31);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    // First two GETs stall 2s per chunk (exceeds the 250ms stall timeout);
    // subsequent requests are instant.
    server.state.set_stall_first_requests(2);
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let lock = DataDirLock::try_acquire(data.path()).unwrap();
    let service = ServiceHandle::start_with_policy(
        data.path().to_path_buf(),
        downloads.path().to_path_buf(),
        lock,
        fast_policy(5),
    )
    .await
    .unwrap();

    let url = format!("{}/stall-first/2000", server.base_url());
    let view = service
        .add(AddSpec {
            url,
            dir: Some(downloads.path().to_path_buf()),
            name: Some("payload.bin".to_owned()),
            segments: 1,
            rate_limit_bps: None,
            expected_hash: None,
        })
        .await
        .unwrap();
    assert_eq!(view.state, "Complete");
    assert_eq!(view.bytes_committed, payload.len() as u64);
    assert_eq!(std::fs::read(&view.destination_path).unwrap(), payload);
    service.shutdown().await;
}

#[tokio::test]
async fn exhausted_stall_retries_leave_failed_job() {
    let payload = deterministic_bytes(64 * 1024, 31);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    server.state.set_stall_first_requests(99);
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let lock = DataDirLock::try_acquire(data.path()).unwrap();
    let service = ServiceHandle::start_with_policy(
        data.path().to_path_buf(),
        downloads.path().to_path_buf(),
        lock,
        fast_policy(2),
    )
    .await
    .unwrap();

    let url = format!("{}/stall-first/2000", server.base_url());
    let result = service
        .add(AddSpec {
            url,
            dir: Some(downloads.path().to_path_buf()),
            name: Some("payload.bin".to_owned()),
            segments: 1,
            rate_limit_bps: None,
            expected_hash: None,
        })
        .await;
    assert!(
        result.is_err(),
        "expected exhausted stall retries to fail, got {result:?}"
    );

    let jobs = service.list().await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, "Failed");
    assert_eq!(jobs[0].bytes_committed, 0);
    service.shutdown().await;
}

#[tokio::test]
async fn global_rate_limit_paces_download() {
    let payload = deterministic_bytes(64 * 1024, 31);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let lock = DataDirLock::try_acquire(data.path()).unwrap();
    let mut policy = fast_policy(3);
    policy.global_rate_bps = Some(16_384);
    let service = ServiceHandle::start_with_policy(
        data.path().to_path_buf(),
        downloads.path().to_path_buf(),
        lock,
        policy,
    )
    .await
    .unwrap();

    let url = format!("{}/slow/1", server.base_url());
    let start = std::time::Instant::now();
    let view = service
        .add(AddSpec {
            url,
            dir: Some(downloads.path().to_path_buf()),
            name: Some("payload.bin".to_owned()),
            segments: 4,
            rate_limit_bps: None,
            expected_hash: None,
        })
        .await
        .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(view.state, "Complete");
    assert_eq!(std::fs::read(&view.destination_path).unwrap(), payload);
    // 64 KiB at 16 KiB/s with 16 KiB burst takes ~3s.
    assert!(
        elapsed >= Duration::from_millis(2500),
        "global limit did not pace download: {elapsed:?}"
    );
    service.shutdown().await;
}
