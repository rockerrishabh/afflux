//! Dynamic segmentation (split-on-complete): fast segments finishing
//! early carve tails off slow donors mid-run.

use afflux_core::{
    DownloadOptions, SegmentedDownloadRequest, build_http1_client, download_segmented,
};
use afflux_domain::{DownloadId, Generation, JobState};
use afflux_store::Store;
use afflux_testserver::start_test_server;
use std::time::Duration;
use tempfile::tempdir;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[tokio::test]
async fn completed_segments_split_slow_donor_tails() {
    let payload = deterministic_bytes(8 * 1024 * 1024, 31);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let dir = tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let client = build_http1_client().unwrap();
    // First-half ranges are instant, second-half ranges are throttled:
    // segments [0,2MiB) and [2MiB,4MiB) finish almost immediately while
    // [4MiB,6MiB) and [6MiB,8MiB) still hold multi-MiB tails.
    let url = format!("{}/tail-slow/10", server.base_url());
    let opts = DownloadOptions {
        segments_count: 4,
        checkpoint_interval: Duration::from_millis(100),
        ..DownloadOptions::default()
    };
    download_segmented(
        &client,
        &mut store,
        &SegmentedDownloadRequest {
            download_id: DownloadId(1),
            generation: Generation(1),
            url: &url,
            staging_path: &dir.path().join("file.part"),
            destination_path: &dest,
            segments_count: 4,
            per_origin_limit: 8,
        },
        &opts,
    )
    .await
    .unwrap();

    assert_eq!(std::fs::read(&dest).unwrap(), payload);
    assert_eq!(
        store.job_state(DownloadId(1)).unwrap(),
        Some(JobState::Complete)
    );

    let job = store.load_job(DownloadId(1)).unwrap().expect("job exists");
    assert!(
        job.segments.len() > 4,
        "expected split segments beyond the initial 4, got {}",
        job.segments.len()
    );
    // Split segments start mid-range (not on the static 2 MiB grid) and
    // the lease set still tiles [0, 8MiB) exactly with no gaps/overlaps.
    assert!(
        job.segments
            .iter()
            .any(|s| s.start % (2 * 1024 * 1024) != 0),
        "expected a split segment starting off the static grid: {:?}",
        job.segments.iter().map(|s| s.start).collect::<Vec<_>>()
    );
    let mut ranges: Vec<(u64, u64)> = job
        .segments
        .iter()
        .map(|s| (s.start, s.end_exclusive))
        .collect();
    ranges.sort();
    assert_eq!(ranges.first().unwrap().0, 0);
    assert_eq!(ranges.last().unwrap().1, payload.len() as u64);
    for w in ranges.windows(2) {
        assert_eq!(w[0].1, w[1].0, "gap/overlap between segments: {ranges:?}");
    }
}
