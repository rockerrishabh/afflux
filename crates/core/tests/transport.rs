//! Transport-profile tests: request headers and proxy routing.

use afflux_core::{
    DownloadOptions, EngineError, SegmentedDownloadRequest, build_http1_client_with,
    download_segmented, parse_header_pairs_json,
};
use afflux_domain::{DownloadId, Generation};
use afflux_store::Store;
use afflux_testserver::start_test_server;
use tempfile::tempdir;

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

#[tokio::test]
async fn headers_required_endpoint_needs_authorization_header() {
    let payload = deterministic_bytes(128 * 1024, 7);
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let url = format!("{}/needs-auth", server.base_url());

    // Without the header the probe is rejected (401) before any job row.
    {
        let dir = tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
        let client = build_http1_client_with(None).unwrap();
        let err = download_segmented(
            &client,
            &mut store,
            &SegmentedDownloadRequest {
                download_id: DownloadId(1),
                generation: Generation(1),
                url: &url,
                staging_path: &dir.path().join("file.part"),
                destination_path: &dir.path().join("file.bin"),
                segments_count: 2,
                per_origin_limit: 4,
            },
            &DownloadOptions::default(),
        )
        .await
        .expect_err("unauthenticated download must fail");
        assert!(
            matches!(err, EngineError::UnexpectedStatus(401)),
            "expected 401 from probe, got {err:?}"
        );
    }

    // With the header, probe + ranged segments all carry it.
    {
        let dir = tempdir().unwrap();
        let dest = dir.path().join("file.bin");
        let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
        let client = build_http1_client_with(None).unwrap();
        let opts = DownloadOptions {
            segments_count: 4,
            request_headers: vec![("Authorization".to_owned(), "Bearer afflux-test".to_owned())],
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
                per_origin_limit: 4,
            },
            &opts,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
    }
}

#[tokio::test]
async fn proxy_client_routes_through_configured_proxy() {
    let payload = deterministic_bytes(64 * 1024, 21);
    // The testserver doubles as the proxy: it routes absolute-form proxy
    // requests by path, exactly like a forwarding HTTP proxy would for
    // plain-http origins.
    let server = start_test_server(payload.clone(), payload.clone())
        .await
        .unwrap();
    let proxy_url = server.base_url();
    // Origin port 1 is closed: success proves traffic went via the proxy.
    let url = "http://127.0.0.1:1/file.bin".to_owned();

    let dir = tempdir().unwrap();
    let dest = dir.path().join("file.bin");
    let mut store = Store::open(&dir.path().join("afflux.db")).unwrap();
    let client = build_http1_client_with(Some(&proxy_url)).unwrap();
    let opts = DownloadOptions {
        segments_count: 2,
        proxy_url: Some(proxy_url),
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
            segments_count: 2,
            per_origin_limit: 4,
        },
        &opts,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), payload);
}

#[test]
fn header_pairs_json_validation_rules() {
    let ok = parse_header_pairs_json(r#"[["Authorization","Bearer x"],["X-Trace","1"]]"#).unwrap();
    assert_eq!(ok.len(), 2);
    assert_eq!(ok[0], ("Authorization".to_owned(), "Bearer x".to_owned()));

    // Engine-managed headers are rejected.
    assert!(parse_header_pairs_json(r#"[["Range","bytes=0-1"]]"#).is_err());
    assert!(parse_header_pairs_json(r#"[["Host","evil"]]"#).is_err());
    // Invalid names / values / JSON.
    assert!(parse_header_pairs_json(r#"[["Bad Name","x"]]"#).is_err());
    assert!(parse_header_pairs_json(r#"[["X-Ok","a\nb"]]"#).is_err());
    assert!(parse_header_pairs_json("not json").is_err());
    assert!(parse_header_pairs_json(r#"{"Authorization":"Bearer x"}"#).is_err());
}
