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
        force_http2: false,
        ..RetryPolicy::default()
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
            request_headers: Vec::new(),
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
            request_headers: Vec::new(),
        })
        .await;
    assert!(
        result.is_err(),
        "expected exhausted stall retries to fail, got {result:?}"
    );

    let jobs = service.list().await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, "Failed");
    // First chunk of each attempt lands before the stall gap, and that
    // progress is checkpointed (not discarded) when retries exhaust.
    assert!(jobs[0].bytes_committed > 0, "checkpoint progress retained");
    service.shutdown().await;
}

#[tokio::test]
async fn user_pause_survives_service_restart() {
    let payload = deterministic_bytes(256 * 1024, 37);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/slow/200", server.base_url());

    let lock = DataDirLock::try_acquire(data.path()).unwrap();
    let service = ServiceHandle::start_with_policy(
        data.path().to_path_buf(),
        downloads.path().to_path_buf(),
        lock,
        fast_policy(3),
    )
    .await
    .unwrap();

    let add_task = {
        let service = service.clone();
        let url = url.clone();
        let downloads_path = downloads.path().to_path_buf();
        tokio::spawn(async move {
            service
                .add(AddSpec {
                    url,
                    dir: Some(downloads_path),
                    name: Some("payload.bin".to_owned()),
                    segments: 1,
                    rate_limit_bps: None,
                    expected_hash: None,
                    request_headers: Vec::new(),
                })
                .await
        })
    };

    // Wait for progress, then pause.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let jobs = service.list().await.unwrap();
        if jobs.first().map(|j| j.bytes_committed) == Some(0) {
            // not started yet
        } else if !jobs.is_empty() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "job never started");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let paused_view = service.pause(1).await.unwrap();
    assert!(paused_view.bytes_committed < payload.len() as u64);

    // Wait until the engine acknowledges the pause in persisted state.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let jobs = service.list().await.unwrap();
        if jobs.first().map(|j| j.state.as_str()) == Some("Paused") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "job never paused");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let _ = add_task.await;
    service.shutdown().await;

    // Restart the service on the same data dir: user-paused job must stay paused.
    let lock = loop {
        match DataDirLock::try_acquire(data.path()) {
            Ok(lock) => break lock,
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    };
    let service = ServiceHandle::start_with_policy(
        data.path().to_path_buf(),
        downloads.path().to_path_buf(),
        lock,
        fast_policy(3),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let jobs = service.list().await.unwrap();
    assert_eq!(jobs[0].state, "Paused", "user pause must survive restart");
    assert!(jobs[0].bytes_committed < payload.len() as u64);

    let view = service.resume(1, None, None, None).await.unwrap();
    assert_eq!(view.state, "Complete");
    assert_eq!(std::fs::read(&view.destination_path).unwrap(), payload);
    service.shutdown().await;
}

#[tokio::test]
async fn resume_with_url_override_uses_new_url() {
    let payload = deterministic_bytes(64 * 1024, 43);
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
        fast_policy(1),
    )
    .await
    .unwrap();

    let bad_url = format!("{}/stall-first/2000", server.base_url());
    let failed = service
        .add(AddSpec {
            url: bad_url,
            dir: Some(downloads.path().to_path_buf()),
            name: Some("payload.bin".to_owned()),
            segments: 1,
            rate_limit_bps: None,
            expected_hash: None,
            request_headers: Vec::new(),
        })
        .await;
    assert!(failed.is_err());

    let good_url = format!("{}/slow/5", server.base_url());
    let view = service
        .resume(1, None, None, Some(good_url.clone()))
        .await
        .unwrap();
    assert_eq!(view.state, "Complete");
    assert_eq!(view.url, good_url);
    assert_eq!(std::fs::read(&view.destination_path).unwrap(), payload);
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
            request_headers: Vec::new(),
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

#[tokio::test]
async fn events_stream_progress_and_completion() {
    use afflux_service::ServiceEvent;
    use std::sync::{Arc, Mutex};

    let payload = deterministic_bytes(256 * 1024, 41);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let lock = DataDirLock::try_acquire(data.path()).unwrap();
    let service = ServiceHandle::start_with_policy(
        data.path().to_path_buf(),
        downloads.path().to_path_buf(),
        lock,
        fast_policy(3),
    )
    .await
    .unwrap();

    let mut rx = service.subscribe();
    let collected = Arc::new(Mutex::new(Vec::<ServiceEvent>::new()));
    let collector = {
        let collected = Arc::clone(&collected);
        tokio::spawn(async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                match tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
                    Ok(Ok(event)) => {
                        let done = matches!(
                            &event,
                            ServiceEvent::JobUpdated { view } if view.state == "Complete"
                        );
                        collected.lock().unwrap().push(event);
                        if done {
                            break;
                        }
                    }
                    Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {}
                    Ok(Err(_)) => break,
                    Err(_) => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                    }
                }
            }
        })
    };

    let url = format!("{}/slow/20", server.base_url());
    let view = service
        .add(AddSpec {
            url,
            dir: Some(downloads.path().to_path_buf()),
            name: Some("payload.bin".to_owned()),
            segments: 2,
            rate_limit_bps: None,
            expected_hash: None,
            request_headers: Vec::new(),
        })
        .await
        .unwrap();
    let job_id = view.id;
    assert_eq!(view.state, "Complete");
    let _ = tokio::time::timeout(Duration::from_secs(35), collector).await;

    let events = collected.lock().unwrap().clone();
    assert!(
        events.iter().any(|e| matches!(
            e,
            ServiceEvent::JobUpdated { view } if view.state == "Complete"
        )),
        "missing completion event: {events:?}"
    );
    let progress: Vec<u64> = events
        .iter()
        .filter_map(|e| match e {
            ServiceEvent::JobProgress {
                bytes_committed, ..
            } => Some(*bytes_committed),
            _ => None,
        })
        .collect();
    assert!(
        progress.len() >= 2,
        "expected progress events, got {progress:?}"
    );
    assert!(
        progress.windows(2).all(|w| w[0] <= w[1]),
        "progress not monotonic: {progress:?}"
    );
    assert!(
        events.iter().any(|e| matches!(
            e,
            ServiceEvent::JobUpdated { view } if view.id == job_id && view.state != "Complete"
        )),
        "missing pre-completion lifecycle update: {events:?}"
    );
    service.shutdown().await;
}

#[tokio::test]
async fn sealed_headers_survive_service_restart_and_purge_on_completion() {
    let payload = deterministic_bytes(4 * 1024 * 1024, 43);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let data = tempdir().unwrap();
    let downloads = tempdir().unwrap();
    let url = format!("{}/needs-auth-slow/20", server.base_url());

    let start = |data: std::path::PathBuf, downloads: std::path::PathBuf| async move {
        // The previous actor may still be dropping its lock after shutdown.
        let mut lock = None;
        for _ in 0..50 {
            match DataDirLock::try_acquire(&data) {
                Ok(l) => {
                    lock = Some(l);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
        ServiceHandle::start_with_policy(
            data,
            downloads,
            lock.expect("data dir lock"),
            fast_policy(3),
        )
        .await
        .unwrap()
    };

    let service = start(data.path().to_path_buf(), downloads.path().to_path_buf()).await;
    let add_task = {
        let service = service.clone();
        let url = url.clone();
        let dir = downloads.path().to_path_buf();
        tokio::spawn(async move {
            service
                .add(AddSpec {
                    url,
                    dir: Some(dir),
                    name: Some("payload.bin".to_owned()),
                    segments: 2,
                    rate_limit_bps: None,
                    expected_hash: None,
                    request_headers: vec![(
                        "Authorization".to_owned(),
                        "Bearer afflux-test".to_owned(),
                    )],
                })
                .await
        })
    };

    // Wait for the job row, then pause it mid-transfer.
    let job_id = {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let jobs = service.list().await.unwrap();
            if let Some(job) = jobs.first() {
                break job.id;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "job row never appeared"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    service.pause(job_id).await.unwrap();
    let _ = add_task.await;

    // The sealed header record must be persisted (and required to resume).
    {
        let store = afflux_store::Store::open(&data.path().join("afflux.db")).unwrap();
        assert!(
            store
                .has_download_headers(afflux_domain::DownloadId(job_id))
                .unwrap(),
            "sealed headers must persist at rest while paused"
        );
    }
    service.shutdown().await;

    // Restart: resume supplies NO headers — they must come from the vault.
    let service = start(data.path().to_path_buf(), downloads.path().to_path_buf()).await;
    let view = service.resume(job_id, None, None, None).await.unwrap();
    assert_eq!(view.state, "Complete");

    let dest = downloads.path().join("payload.bin");
    assert_eq!(std::fs::read(&dest).unwrap(), payload);

    // Completion purges the sealed record.
    {
        let store = afflux_store::Store::open(&data.path().join("afflux.db")).unwrap();
        assert!(
            !store
                .has_download_headers(afflux_domain::DownloadId(job_id))
                .unwrap(),
            "sealed headers must be purged on completion"
        );
    }
    service.shutdown().await;
}

#[tokio::test]
async fn queue_returns_id_before_completion_and_surfaces_probe_errors() {
    let payload = deterministic_bytes(256 * 1024, 7);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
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

    // Slow body: queue must return after job creation, well before the
    // transfer completes (the detached `add` waiter would block for the
    // whole download).
    let started = std::time::Instant::now();
    let id = service
        .queue(AddSpec {
            url: format!("{}/slow/2", server.base_url()),
            dir: Some(downloads.path().to_path_buf()),
            name: Some("payload.bin".to_owned()),
            segments: 1,
            rate_limit_bps: None,
            expected_hash: None,
            request_headers: Vec::new(),
        })
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "queue blocked past job creation: {:?}",
        started.elapsed()
    );
    // The job row is created by the runner task queue() just spawned;
    // poll briefly for it to appear (same pattern as other actor tests).
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let jobs = loop {
        let jobs = service.list().await.unwrap();
        if !jobs.is_empty() {
            break jobs;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "queued job row never appeared"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].id, id);
    assert_ne!(jobs[0].state, "Complete");

    // Probe failures are returned to the queue caller, not swallowed.
    let err = service
        .queue(AddSpec {
            url: "http://127.0.0.1:1/unreachable.bin".to_owned(),
            dir: None,
            name: None,
            segments: 1,
            rate_limit_bps: None,
            expected_hash: None,
            request_headers: Vec::new(),
        })
        .await
        .unwrap_err();
    assert!(!err.is_empty(), "queue probe failure must surface an error");

    service.shutdown().await;
}
