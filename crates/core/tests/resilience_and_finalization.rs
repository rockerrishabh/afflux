use afflux_core::{
    DownloadOptions, EngineError, SegmentedDownloadRequest, download_segmented, finalize_intent,
    resume_segmented,
};
use afflux_domain::http::RepresentationIdentity;
use afflux_domain::segment::partition_static;
use afflux_domain::{CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState};
use afflux_store::{NewHttpJob, Store};
use afflux_testserver::start_test_server;
use std::time::Duration;
use tempfile::tempdir;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[tokio::test]
async fn stall_timeout_fails_job_then_resume_completes() {
    let payload = deterministic_bytes(64 * 1024, 41);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let staging = dir.path().join("file.part");
    let dest = dir.path().join("file.bin");
    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let client = afflux_core::build_http1_client().unwrap();
    let url = format!("{}/slow/300", server.base_url());
    let dl = DownloadId(1);

    // Server delays 300ms between chunks; a 150ms stall timeout must abort.
    let impatient = DownloadOptions {
        segments_count: 1,
        per_origin_limit: 1,
        checkpoint_interval: Duration::from_millis(50),
        stall_timeout: Duration::from_millis(150),
        ..DownloadOptions::default()
    };
    let res = download_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: dl,
            generation: Generation(1),
            url: &url,
            staging_path: &staging,
            destination_path: &dest,
            segments_count: 1,
            per_origin_limit: 1,
        },
        &impatient,
    )
    .await;
    assert!(
        matches!(res, Err(EngineError::Stalled(_))),
        "expected stall abort, got {res:?}"
    );
    assert_eq!(store.job_state(dl).unwrap(), Some(JobState::Failed));
    assert!(staging.exists());

    // Resume with a generous timeout completes from the checkpoint.
    let patient = DownloadOptions {
        segments_count: 1,
        per_origin_limit: 1,
        checkpoint_interval: Duration::from_millis(50),
        stall_timeout: Duration::from_secs(10),
        ..DownloadOptions::default()
    };
    let outcome = resume_segmented(&client, &mut store, dl, &patient)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        afflux_core::DownloadOutcome::Completed(_)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    assert_eq!(store.job_state(dl).unwrap(), Some(JobState::Complete));
}

#[test]
fn finalize_publishes_staging_file_to_destination() {
    let dir_a = tempdir().unwrap();
    let dir_b = tempdir().unwrap();
    let staging = dir_a.path().join("job.part");
    let dest = dir_b.path().join("job.bin");
    std::fs::write(&staging, vec![7u8; 100]).unwrap();

    let dl = DownloadId(3);
    let generation = Generation(1);
    let segs = partition_static(dl, generation, 100, 1);
    let identity = RepresentationIdentity {
        etag: Some("\"v1\"".to_owned()),
        last_modified: None,
        total_len: Some(100),
    };
    let mut store = Store::open_in_memory().unwrap();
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
    let intent = FinalizationIntent {
        download_id: dl,
        generation,
        staging_path: staging_str,
        destination_path: dest_str,
        expected_len: 100,
        sha256_hex: None,
        collision_policy: CollisionPolicy::FailOnConflict,
    };
    store.record_finalization_intent(&intent).unwrap();
    finalize_intent(&mut store, &intent).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), vec![7u8; 100]);
    assert!(!staging.exists());
    assert_eq!(store.job_state(dl).unwrap(), Some(JobState::Complete));
}

#[test]
fn finalize_io_error_marks_job_failed_not_finalizing() {
    let dir = tempdir().unwrap();
    let staging = dir.path().join("job.part");
    std::fs::write(&staging, vec![7u8; 100]).unwrap();
    // Destination parent is a regular file, so publishing must fail.
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    let dest = blocker.join("job.bin");

    let dl = DownloadId(4);
    let generation = Generation(1);
    let segs = partition_static(dl, generation, 100, 1);
    let identity = RepresentationIdentity {
        etag: Some("\"v1\"".to_owned()),
        last_modified: None,
        total_len: Some(100),
    };
    let mut store = Store::open_in_memory().unwrap();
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
    let intent = FinalizationIntent {
        download_id: dl,
        generation,
        staging_path: staging_str,
        destination_path: dest_str,
        expected_len: 100,
        sha256_hex: None,
        collision_policy: CollisionPolicy::FailOnConflict,
    };
    store.record_finalization_intent(&intent).unwrap();
    assert_eq!(store.job_state(dl).unwrap(), Some(JobState::Finalizing));

    assert!(finalize_intent(&mut store, &intent).is_err());
    assert_eq!(store.job_state(dl).unwrap(), Some(JobState::Failed));
}

#[tokio::test]
async fn hash_verification_passes_and_mismatch_fails() {
    use afflux_core::{HashKind, compute_hash_file};

    let payload = deterministic_bytes(32 * 1024, 61);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let expected_src = dir.path().join("expected.bin");
    std::fs::write(&expected_src, &payload).unwrap();
    let md5_hex = compute_hash_file(HashKind::Md5, &expected_src).unwrap();
    assert_eq!(md5_hex.len(), 32);

    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let client = afflux_core::build_http1_client().unwrap();
    let url = format!("{}/slow/5", server.base_url());
    let opts = DownloadOptions {
        segments_count: 1,
        per_origin_limit: 1,
        expected_hash: Some((HashKind::Md5, md5_hex)),
        ..DownloadOptions::default()
    };
    let dest = dir.path().join("ok.bin");
    let outcome = download_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(5),
            generation: Generation(1),
            url: &url,
            staging_path: &dir.path().join("ok.part"),
            destination_path: &dest,
            segments_count: 1,
            per_origin_limit: 1,
        },
        &opts,
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        afflux_core::DownloadOutcome::Completed(_)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);

    // Wrong expected SHA-256: mismatch detected before finalize, nothing published.
    let bad_dest = dir.path().join("bad.bin");
    let bad_opts = DownloadOptions {
        segments_count: 1,
        per_origin_limit: 1,
        expected_hash: Some((HashKind::Sha256, "00".repeat(32))),
        ..DownloadOptions::default()
    };
    let res = download_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(6),
            generation: Generation(1),
            url: &url,
            staging_path: &dir.path().join("bad.part"),
            destination_path: &bad_dest,
            segments_count: 1,
            per_origin_limit: 1,
        },
        &bad_opts,
    )
    .await;
    assert!(
        matches!(res, Err(EngineError::ChecksumMismatch)),
        "got {res:?}"
    );
    assert!(!bad_dest.exists());
    assert_eq!(
        store.job_state(DownloadId(6)).unwrap(),
        Some(JobState::Failed)
    );
}

#[tokio::test]
async fn resume_restarts_when_staging_deleted() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let payload = deterministic_bytes(256 * 1024, 83);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let staging = dir.path().join("file.part");
    let dest = dir.path().join("file.bin");
    let db_path = dir.path().join("afflux.db");
    let url = format!("{}/slow/20", server.base_url());
    let dl = DownloadId(9);

    let cancel = Arc::new(AtomicBool::new(false));
    let client = afflux_core::build_http1_client().unwrap();
    let task = {
        let cancel = Arc::clone(&cancel);
        let url = url.clone();
        let db_path = db_path.clone();
        let staging = staging.clone();
        let dest = dest.clone();
        tokio::spawn(async move {
            let mut store = Store::open(&db_path).unwrap();
            let opts = DownloadOptions {
                segments_count: 2,
                per_origin_limit: 2,
                cancel,
                ..DownloadOptions::default()
            };
            download_segmented(
                &client,
                &mut store,
                &SegmentedDownloadRequest {
                    download_id: dl,
                    generation: Generation(1),
                    url: &url,
                    staging_path: &staging,
                    destination_path: &dest,
                    segments_count: 2,
                    per_origin_limit: 2,
                },
                &opts,
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    cancel.store(true, Ordering::Relaxed);
    let outcome = task.await.unwrap().unwrap();
    assert!(matches!(outcome, afflux_core::DownloadOutcome::Paused(_)));
    assert!(staging.exists());

    // Deleting the staging file must not let resume fabricate zero-filled
    // "committed" ranges: it restarts and reproduces the payload exactly.
    std::fs::remove_file(&staging).unwrap();

    let mut store = Store::open(&db_path).unwrap();
    let client = afflux_core::build_http1_client().unwrap();
    let opts = DownloadOptions::default();
    let outcome = resume_segmented(&client, &mut store, dl, &opts)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        afflux_core::DownloadOutcome::Completed(_)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[test]
fn publish_no_clobber_never_overwrites() {
    use afflux_core::{PublishOutcome, publish_no_clobber};

    let dir = tempdir().unwrap();
    let src = dir.path().join("src.bin");
    let dest = dir.path().join("dest.bin");
    std::fs::write(&src, b"new content").unwrap();
    std::fs::write(&dest, b"pre-existing user file").unwrap();

    assert_eq!(
        publish_no_clobber(&src, &dest).unwrap(),
        PublishOutcome::Conflict
    );
    assert_eq!(std::fs::read(&dest).unwrap(), b"pre-existing user file");
    assert!(src.exists(), "staging must survive a conflict");

    let dest2 = dir.path().join("dest2.bin");
    assert_eq!(
        publish_no_clobber(&src, &dest2).unwrap(),
        PublishOutcome::Published
    );
    assert_eq!(std::fs::read(&dest2).unwrap(), b"new content");
    assert!(!src.exists());
}

#[tokio::test]
async fn probe_falls_back_when_head_rejected() {
    let payload = deterministic_bytes(32 * 1024, 97);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let client = afflux_core::build_http1_client().unwrap();
    let url = format!("{}/no-head", server.base_url());
    let probed = afflux_core::probe(&client, &url).await.unwrap();
    assert!(probed.accepts_ranges);
    assert_eq!(probed.identity.total_len, Some(payload.len() as u64));

    let dir = tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let opts = DownloadOptions {
        segments_count: 2,
        per_origin_limit: 2,
        ..DownloadOptions::default()
    };
    let outcome = download_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(42),
            generation: Generation(1),
            url: &url,
            staging_path: &dir.path().join("file.part"),
            destination_path: &dest,
            segments_count: 2,
            per_origin_limit: 2,
        },
        &opts,
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        afflux_core::DownloadOutcome::Completed(_)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[tokio::test]
async fn segment_retries_recover_from_stalls_without_new_generation() {
    // /slow/300 delays each chunk ~300ms after an immediate first chunk;
    // a 150ms stall timeout aborts each attempt mid-segment, and the
    // per-segment retry loop resumes from the written cursor.
    let payload = deterministic_bytes(12 * 1024, 113);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let client = afflux_core::build_http1_client().unwrap();
    let opts = DownloadOptions {
        segments_count: 1,
        per_origin_limit: 1,
        stall_timeout: Duration::from_millis(150),
        ..DownloadOptions::default()
    };
    let outcome = download_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(7),
            generation: Generation(1),
            url: &format!("{}/slow/300", server.base_url()),
            staging_path: &dir.path().join("file.part"),
            destination_path: &dest,
            segments_count: 1,
            per_origin_limit: 1,
        },
        &opts,
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        afflux_core::DownloadOutcome::Completed(_)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    let jobs = store.list_jobs().unwrap();
    assert_eq!(
        jobs[0].generation.0, 1,
        "segment retries must not bump generation"
    );
}

#[tokio::test]
async fn http2_fallback_detection_and_force_http2() {
    let payload = deterministic_bytes(32 * 1024, 127);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();

    // HTTP/1.1 probe against a 505-only route fails even after h2 retry
    // (testserver speaks HTTP/1.1 only, ALPN downgrades and still gets 505).
    let h1 = afflux_core::build_http1_client().unwrap();
    let res = afflux_core::probe(&h1, &format!("{}/h2-required", server.base_url())).await;
    assert!(
        matches!(res, Err(EngineError::UnexpectedStatus(505))),
        "expected 505 detection, got {res:?}"
    );

    // h2 client against a normal route negotiates down to HTTP/1.1 fine.
    let h2 = afflux_core::build_http2_client().unwrap();
    let probed = afflux_core::probe(&h2, &format!("{}/slow/5", server.base_url()))
        .await
        .unwrap();
    assert_eq!(probed.identity.total_len, Some(payload.len() as u64));
    assert!(!probed.requires_http2);

    // Forced h2 download completes end to end.
    let dir = tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let opts = DownloadOptions {
        segments_count: 2,
        per_origin_limit: 2,
        force_http2: true,
        ..DownloadOptions::default()
    };
    let outcome = download_segmented(
        &h1,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(8),
            generation: Generation(1),
            url: &format!("{}/slow/5", server.base_url()),
            staging_path: &dir.path().join("file.part"),
            destination_path: &dest,
            segments_count: 2,
            per_origin_limit: 2,
        },
        &opts,
    )
    .await
    .unwrap();
    assert!(matches!(
        outcome,
        afflux_core::DownloadOutcome::Completed(_)
    ));
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[test]
fn free_space_reports_available_bytes() {
    let dir = tempdir().unwrap();
    let free = afflux_core::free_space_bytes(dir.path()).expect("free space queryable");
    assert!(free > 0);
}
