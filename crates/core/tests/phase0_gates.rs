use afflux_core::{
    EngineError, FencedWriter, PowerCutSimTarget, SegmentedDownloadRequest, WriterError,
    build_http1_client, download_static_segmented, finalize_intent,
};
use afflux_domain::http::{
    HttpRangeResponse, RepresentationIdentity, ResumeDecision, evaluate_ranged_response,
};
use afflux_domain::segment::partition_static;
use afflux_domain::{
    CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState, SegmentError, SegmentId,
};
use afflux_store::{NewHttpJob, Store};
use afflux_testserver::start_test_server;
use tempfile::tempdir;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[tokio::test]
async fn gate1_n_segments_open_n_tcp_connections_and_match_payload() {
    let payload = deterministic_bytes(128 * 1024, 17);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let staging = dir.path().join("file.part");
    let dest = dir.path().join("file.bin");

    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let client = build_http1_client().unwrap();
    let url = format!("{}/slow/15", server.base_url());

    download_static_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(1),
            generation: Generation(1),
            url: &url,
            staging_path: &staging,
            destination_path: &dest,
            segments_count: 4,
            per_origin_limit: 4,
        },
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    assert!(!staging.exists());
    assert_eq!(
        store.job_state(DownloadId(1)).unwrap(),
        Some(JobState::Complete)
    );
    assert!(
        server.state.max_concurrent() >= 4,
        "expected >= 4 concurrent TCP connections, saw {}",
        server.state.max_concurrent()
    );
}

#[tokio::test]
async fn gate1_rejects_same_size_changed_etag_and_bad_range_responses() {
    let v1 = deterministic_bytes(64 * 1024, 1);
    let v2 = deterministic_bytes(64 * 1024, 99);
    let server = start_test_server(v1.clone(), v2.clone()).await.unwrap();
    let client = build_http1_client().unwrap();

    // Probe v1
    let (id_v1, _) =
        afflux_core::probe_representation(&client, &format!("{}/flip-etag", server.base_url()))
            .await
            .unwrap();
    assert_eq!(id_v1.strong_etag(), Some("\"v1\""));

    // Flip server file to v2 (same length!) and test ranged response evaluation
    server.state.set_flipped(true);
    let resp = client
        .get(format!("{}/flip-etag", server.base_url()))
        .header(reqwest::header::RANGE, "bytes=32768-65535")
        .header(reqwest::header::ACCEPT_ENCODING, "identity")
        .send()
        .await
        .unwrap();

    let etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let check = HttpRangeResponse {
        status: resp.status().as_u16(),
        content_range_start: Some(32768),
        content_range_end_inclusive: Some(65535),
        content_range_total: Some(65536),
        content_encoding: None,
        identity: RepresentationIdentity {
            etag: Some(etag),
            last_modified: None,
            total_len: Some(65536),
        },
    };
    assert_eq!(
        evaluate_ranged_response(&id_v1, 32768, Some(65536), &check),
        ResumeDecision::RestartFull
    );

    // Bad 206 offset / bad total / 200 on range / unexpected gzip
    let dir = tempdir().unwrap();
    let mut store = Store::open_in_memory().unwrap();
    for (idx, route) in [
        "/bad-206-offset",
        "/bad-206-total",
        "/ignore-range-200",
        "/unexpected-gzip",
    ]
    .iter()
    .enumerate()
    {
        let res = download_static_segmented(
            &client,
            &mut store,
            &SegmentedDownloadRequest {
                download_id: DownloadId(10 + idx as u64),
                generation: Generation(1),
                url: &format!("{}{}", server.base_url(), route),
                staging_path: &dir.path().join(format!("{idx}.part")),
                destination_path: &dir.path().join(format!("{idx}.bin")),
                segments_count: 2,
                per_origin_limit: 2,
            },
        )
        .await;
        assert!(
            matches!(res, Err(EngineError::RepresentationInvalidated(_))),
            "route {route} should be rejected"
        );
    }
}

#[test]
fn gate2_fenced_writer_rejects_stale_and_fenced_writes() {
    let dl = DownloadId(1);
    let gen1 = Generation(1);
    let leases = partition_static(dl, gen1, 1000, 1);
    let target = PowerCutSimTarget::new(1000);
    let writer = FencedWriter::spawn(dl, leases, target, 1024 * 1024);

    assert_eq!(
        writer
            .write_chunk(gen1, SegmentId(0), 0, vec![1u8; 300])
            .unwrap(),
        300
    );

    // Stale generation write rejected (I-02)
    assert!(matches!(
        writer.write_chunk(Generation(0), SegmentId(0), 300, vec![2u8; 100]),
        Err(WriterError::Segment(SegmentError::StaleGeneration { .. }))
    ));

    // Fence segment end at 500, then reject write that crosses 500 (I-01)
    assert_eq!(writer.fence_segment(gen1, SegmentId(0), 500).unwrap(), 300);
    assert!(matches!(
        writer.write_chunk(gen1, SegmentId(0), 300, vec![3u8; 250]),
        Err(WriterError::Segment(SegmentError::OutOfRange { .. }))
    ));
    assert_eq!(
        writer
            .write_chunk(gen1, SegmentId(0), 300, vec![3u8; 200])
            .unwrap(),
        500
    );
}

#[test]
fn gate3_power_cut_simulation_and_finalization_reconciliation() {
    let dl = DownloadId(7);
    let gen1 = Generation(1);
    let leases = partition_static(dl, gen1, 8192, 1);
    let mut store = Store::open_in_memory().unwrap();
    let id = RepresentationIdentity {
        etag: Some("\"sim\"".to_owned()),
        last_modified: None,
        total_len: Some(8192),
    };
    store
        .create_http_job(&NewHttpJob {
            download_id: dl,
            generation: gen1,
            url: "http://example/sim",
            identity: &id,
            expected_hash: None,
            staging_path: "sim.part",
            destination_path: "sim.bin",
            segments: &leases,
        })
        .unwrap();

    let sim = PowerCutSimTarget::new(8192);
    let durable = sim.durable_handle();
    let writer = FencedWriter::spawn(dl, leases, sim, 64 * 1024);

    // Write first 4096 bytes, sync barrier, and commit SQLite cursors
    writer
        .write_chunk(gen1, SegmentId(0), 0, vec![0xAA; 4096])
        .unwrap();
    let snap = writer.sync_barrier().unwrap();
    assert_eq!(snap, vec![(SegmentId(0), 4096)]);
    store.commit_segment_cursors(dl, gen1, &snap).unwrap();

    // Write 2048 MORE bytes without syncing, then simulate power cut (drop writer)
    writer
        .write_chunk(gen1, SegmentId(0), 4096, vec![0xBB; 2048])
        .unwrap();
    drop(writer);

    let persisted = store.load_segments(dl).unwrap();
    assert_eq!(persisted[0].committed_cursor, 4096);
    let disk_after_cut = durable.lock().unwrap();
    assert!(disk_after_cut[..4096].iter().all(|&b| b == 0xAA));
    assert!(disk_after_cut[4096..].iter().all(|&b| b == 0x00));

    // Finalization reconciliation: never clobber an unrelated existing destination (I-06, I-07)
    let dir = tempdir().unwrap();
    let staging = dir.path().join("job.part");
    let dest = dir.path().join("job.bin");
    std::fs::write(&staging, vec![1u8; 100]).unwrap();
    std::fs::write(&dest, b"unrelated existing user file").unwrap();

    let dl2 = DownloadId(8);
    let segs2 = partition_static(dl2, gen1, 100, 1);
    let staging_str = staging.to_string_lossy();
    let dest_str = dest.to_string_lossy();
    store
        .create_http_job(&NewHttpJob {
            download_id: dl2,
            generation: gen1,
            url: "http://example/conflict",
            identity: &id,
            expected_hash: None,
            staging_path: &staging_str,
            destination_path: &dest_str,
            segments: &segs2,
        })
        .unwrap();
    let intent = FinalizationIntent {
        download_id: dl2,
        generation: gen1,
        staging_path: staging.to_string_lossy().into_owned(),
        destination_path: dest.to_string_lossy().into_owned(),
        expected_len: 100,
        sha256_hex: None,
        collision_policy: CollisionPolicy::FailOnConflict,
    };
    store.record_finalization_intent(&intent).unwrap();
    finalize_intent(&mut store, &intent).unwrap();

    assert_eq!(
        store.job_state(dl2).unwrap(),
        Some(JobState::DestinationConflict)
    );
    assert_eq!(
        std::fs::read(&dest).unwrap(),
        b"unrelated existing user file"
    );
    assert!(staging.exists());
}
