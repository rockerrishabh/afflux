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
