use afflux_core::{
    AddDownloadOptions, AuthStore, DownloadEngine, DownloadState, EngineConfig, EngineEvent,
    ErrorCode, ExpectedChecksum, MemoryKeyProvider, RefreshLinkRequest, UnavailableKeyProvider,
    file_sha256_hex,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct MockState {
    data: Vec<u8>,
    etag: Option<String>,
    last_modified: Option<String>,
    server_date: Option<String>,
    content_disposition: Option<String>,
    fail_after_bytes: Option<usize>,
    reject_403: AtomicBool,
    drop_once_at: Option<usize>,
    dropped_once: AtomicBool,
    /// Replacement payload served after the one-time drop fires (simulates the
    /// file changing on the server mid-download, same total length).
    pending_swap: std::sync::Mutex<Option<Vec<u8>>>,
    redirect_to: Option<String>,
    seen_auth_headers: std::sync::Mutex<Vec<Option<String>>>,
    seen_cookie_headers: std::sync::Mutex<Vec<Option<String>>>,
    seen_referer_headers: std::sync::Mutex<Vec<Option<String>>>,
    seen_custom_headers: std::sync::Mutex<Vec<Option<String>>>,
    seen_accept_encoding: std::sync::Mutex<Vec<Option<String>>>,
    seen_if_range: std::sync::Mutex<Vec<Option<String>>>,
    seen_range: std::sync::Mutex<Vec<Option<String>>>,
    request_count: AtomicUsize,
    /// While true, every request is held before responding (test gate for
    /// pause/cancel-while-in-flight scenarios).
    hold_requests: AtomicBool,
}

impl MockState {
    fn new(data: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            data,
            etag: Some("\"v1-strong\"".into()),
            last_modified: None,
            server_date: Some("Wed, 23 Dec 2026 12:00:00 GMT".into()),
            content_disposition: None,
            fail_after_bytes: None,
            reject_403: AtomicBool::new(false),
            drop_once_at: None,
            dropped_once: AtomicBool::new(false),
            pending_swap: std::sync::Mutex::new(None),
            redirect_to: None,
            seen_auth_headers: std::sync::Mutex::new(Vec::new()),
            seen_cookie_headers: std::sync::Mutex::new(Vec::new()),
            seen_referer_headers: std::sync::Mutex::new(Vec::new()),
            seen_custom_headers: std::sync::Mutex::new(Vec::new()),
            seen_accept_encoding: std::sync::Mutex::new(Vec::new()),
            seen_if_range: std::sync::Mutex::new(Vec::new()),
            seen_range: std::sync::Mutex::new(Vec::new()),
            request_count: AtomicUsize::new(0),
            hold_requests: AtomicBool::new(false),
        })
    }
}

async fn spawn_mock_server(state: Arc<MockState>) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let st = state.clone();
            tokio::spawn(async move {
                let _ = handle_conn(stream, st).await;
            });
        }
    });
    addr
}

async fn handle_conn(mut stream: TcpStream, state: Arc<MockState>) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let req_text = String::from_utf8_lossy(&buf);
    let mut headers = BTreeMap::new();
    for line in req_text.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    state.request_count.fetch_add(1, Ordering::SeqCst);
    state
        .seen_auth_headers
        .lock()
        .unwrap()
        .push(headers.get("authorization").cloned());
    state
        .seen_cookie_headers
        .lock()
        .unwrap()
        .push(headers.get("cookie").cloned());
    state
        .seen_referer_headers
        .lock()
        .unwrap()
        .push(headers.get("referer").cloned());
    state
        .seen_custom_headers
        .lock()
        .unwrap()
        .push(headers.get("x-custom-secret").cloned());
    state
        .seen_accept_encoding
        .lock()
        .unwrap()
        .push(headers.get("accept-encoding").cloned());
    state
        .seen_if_range
        .lock()
        .unwrap()
        .push(headers.get("if-range").cloned());
    state
        .seen_range
        .lock()
        .unwrap()
        .push(headers.get("range").cloned());

    while state.hold_requests.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    if let Some(ref target) = state.redirect_to {
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    if state.reject_403.load(Ordering::SeqCst) {
        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    // After the one-time drop, serve the swapped payload if the test set one.
    let effective_data: Vec<u8> = if state.dropped_once.load(Ordering::SeqCst) {
        state
            .pending_swap
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| state.data.clone())
    } else {
        state.data.clone()
    };
    let total = effective_data.len();
    let range_hdr = headers.get("range").cloned();
    let mut extra_headers = String::new();
    if let Some(ref etag) = state.etag {
        extra_headers.push_str(&format!("ETag: {etag}\r\n"));
    }
    if let Some(ref lm) = state.last_modified {
        extra_headers.push_str(&format!("Last-Modified: {lm}\r\n"));
    }
    if let Some(ref d) = state.server_date {
        extra_headers.push_str(&format!("Date: {d}\r\n"));
    }
    if let Some(ref cd) = state.content_disposition {
        extra_headers.push_str(&format!("Content-Disposition: {cd}\r\n"));
    }

    if total == 0 && range_hdr.is_some() {
        let resp = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\n{extra_headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    if let Some(r) = range_hdr
        && let Some(spec) = r.strip_prefix("bytes=")
        && let Some((s, e)) = spec.split_once('-')
    {
        let start: usize = s.parse().unwrap_or(0);
        let end: usize = if e.is_empty() {
            total - 1
        } else {
            e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
        };
        let slice = &effective_data[start..=end];
        let resp = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
            slice.len()
        );
        stream.write_all(resp.as_bytes()).await?;

        // Simulate mid-stream drop on non-probe range request.
        if slice.len() > 1
            && let Some(cut) = state.drop_once_at
            && !state.dropped_once.swap(true, Ordering::SeqCst)
        {
            let cut = cut.min(slice.len());
            stream.write_all(&slice[..cut]).await?;
            stream.flush().await?;
            return Ok(());
        }
        if slice.len() > 1
            && let Some(limit) = state.fail_after_bytes
        {
            let cut = limit.min(slice.len());
            stream.write_all(&slice[..cut]).await?;
            stream.flush().await?;
            return Ok(());
        }
        stream.write_all(slice).await?;
        stream.flush().await?;
        return Ok(());
    }

    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{extra_headers}Connection: close\r\n\r\n"
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(&effective_data).await?;
    stream.flush().await?;
    Ok(())
}

async fn wait_for_terminal(engine: &DownloadEngine, id: u64, timeout: Duration) -> DownloadState {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(rec) = engine.get(id).await.unwrap()
            && matches!(
                rec.state,
                DownloadState::Completed
                    | DownloadState::Failed
                    | DownloadState::Canceled
                    | DownloadState::RemoteChanged
            )
        {
            return rec.state;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for download {id}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn test_payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i * 31 % 251) as u8))
        .collect()
}

fn test_engine(dir: &tempfile::TempDir, auth: AuthStore) -> DownloadEngine {
    let mut cfg = EngineConfig::new(dir.path().join("data"), dir.path().join("downloads"));
    cfg.min_segment_size = 64 * 1024;
    cfg.default_connections = 4;
    DownloadEngine::open_with_auth(cfg, auth).unwrap()
}

#[tokio::test]
async fn multi_connection_download_verifies_sha256_and_headers() {
    let payload = test_payload(512 * 1024, 7);
    let mut raw_state = Arc::try_unwrap(MockState::new(payload.clone()))
        .ok()
        .unwrap();
    raw_state.content_disposition =
        Some(r#"attachment; filename*=UTF-8''afflux%20test.bin"#.into());
    let state = Arc::new(raw_state);
    let addr = spawn_mock_server(state.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let hash_file = tmp.path().join("expected");
    std::fs::write(&hash_file, &payload).unwrap();
    let expected_sha = file_sha256_hex(&hash_file).unwrap();

    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x11; 32]));
    let engine = test_engine(&tmp, auth);

    let mut opts = AddDownloadOptions::simple(format!("http://{addr}/raw?sig=secret"));
    opts.expected_checksum = Some(ExpectedChecksum::Sha256(expected_sha));
    let id = engine.add_download(opts).await.unwrap();

    let final_state = wait_for_terminal(&engine, id, Duration::from_secs(10)).await;
    assert_eq!(final_state, DownloadState::Completed);

    let rec = engine.get(id).await.unwrap().unwrap();
    assert_eq!(rec.filename, "afflux test.bin");
    assert_eq!(rec.sanitized_url, format!("http://{addr}/raw"));
    assert_eq!(std::fs::read(rec.final_path.unwrap()).unwrap(), payload);

    // Every request must send Accept-Encoding: identity.
    for ae in state.seen_accept_encoding.lock().unwrap().iter() {
        assert_eq!(ae.as_deref(), Some("identity"));
    }
    // Strong ETag -> If-Range sent on segment requests.
    assert!(
        state
            .seen_if_range
            .lock()
            .unwrap()
            .iter()
            .any(|v| v.as_deref() == Some("\"v1-strong\""))
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn cross_origin_redirect_strips_authorization_and_cookie() {
    let payload = test_payload(4096, 3);
    let origin_b = MockState::new(payload.clone());
    let addr_b = spawn_mock_server(origin_b.clone()).await;

    let mut raw_a = Arc::try_unwrap(MockState::new(vec![])).ok().unwrap();
    raw_a.redirect_to = Some(format!("http://{addr_b}/target.bin"));
    let origin_a = Arc::new(raw_a);
    let addr_a = spawn_mock_server(origin_a.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x22; 32]));
    let engine = test_engine(&tmp, auth);

    let mut opts = AddDownloadOptions::simple(format!("http://{addr_a}/start.bin"));
    opts.headers
        .insert("Authorization".into(), "Bearer topsecret".into());
    opts.headers
        .insert("X-Custom-Secret".into(), "leak-me-not".into());
    opts.cookies = Some("session=abc123".into());
    opts.referer = Some(format!("http://{addr_a}/private-page?tok=1"));
    let id = engine.add_download(opts).await.unwrap();

    assert_eq!(
        wait_for_terminal(&engine, id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );

    // Origin B (different port => different origin!) must NEVER receive Authorization, Cookie, Referer, or custom headers.
    for h in origin_b.seen_auth_headers.lock().unwrap().iter() {
        assert!(h.is_none(), "Authorization leaked across origins: {h:?}");
    }
    for c in origin_b.seen_cookie_headers.lock().unwrap().iter() {
        assert!(c.is_none(), "Cookie leaked across origins: {c:?}");
    }
    for r in origin_b.seen_referer_headers.lock().unwrap().iter() {
        assert!(r.is_none(), "Referer leaked across origins: {r:?}");
    }
    for x in origin_b.seen_custom_headers.lock().unwrap().iter() {
        assert!(x.is_none(), "Custom header leaked across origins: {x:?}");
    }
    engine.shutdown().await;
}

#[tokio::test]
async fn refresh_expired_link_overlap_check_saves_new_validators_and_precedes_restart() {
    let payload = test_payload(256 * 1024, 9);
    let mut raw_old = Arc::try_unwrap(MockState::new(payload.clone()))
        .ok()
        .unwrap();
    raw_old.etag = None; // No validator at all!
    raw_old.last_modified = None;
    let old_server = Arc::new(raw_old);
    let old_addr = spawn_mock_server(old_server.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x33; 32]));
    let engine = test_engine(&tmp, auth);

    // Seed a partial download with 128 KiB already durable on disk and no validators.
    let mut opts = AddDownloadOptions::simple(format!("http://{old_addr}/expired.bin"));
    opts.connections = Some(1);
    let id = engine.add_download(opts).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let completed_rec = engine.get(id).await.unwrap().unwrap();
    let final_p = completed_rec.final_path.unwrap();
    let part_p = format!("{final_p}.part");
    std::fs::write(&part_p, &payload[..128 * 1024]).unwrap();
    std::fs::remove_file(&final_p).unwrap();

    // Put download back into Failed(ExpiredLink) with partial progress and NO validators.
    engine
        .db()
        .save_probe_and_segments(afflux_core::db::ProbeMetadataUpdate {
            id,
            filename: "expired.bin".into(),
            final_path: Some(final_p.clone()),
            part_path: Some(part_p.clone()),
            category: "General".into(),
            total_bytes: Some(payload.len() as u64),
            supports_range: true,
            etag: None,
            last_modified: None,
            server_date: None,
            segments: vec![afflux_core::SegmentRecord {
                index: 0,
                start: 0,
                end: Some(payload.len() as u64 - 1),
                downloaded: 128 * 1024,
                completed: false,
            }],
        })
        .await
        .unwrap();
    engine
        .db()
        .set_state(
            id,
            DownloadState::Failed,
            Some(ErrorCode::ExpiredLink),
            None,
        )
        .await
        .unwrap();

    // 1. Wrong bytes on new URL must fail with RemoteChanged and leave .part untouched.
    let bad_payload = test_payload(256 * 1024, 99);
    let bad_server = MockState::new(bad_payload);
    let bad_addr = spawn_mock_server(bad_server).await;
    let err = engine
        .refresh_link(RefreshLinkRequest {
            id,
            url: format!("http://{bad_addr}/new.bin"),
            headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), ErrorCode::RemoteChanged);

    // 2. Valid new URL with a NEW ETag passes size + 64 KiB overlap check, saves new ETag,
    //    and resumes from 128 KiB (NOT from byte 0!).
    let mut raw_good = Arc::try_unwrap(MockState::new(payload.clone()))
        .ok()
        .unwrap();
    raw_good.etag = Some("\"v2-new-cdn\"".into());
    let good_server = Arc::new(raw_good);
    let good_addr = spawn_mock_server(good_server.clone()).await;

    engine
        .refresh_link(RefreshLinkRequest {
            id,
            url: format!("http://{good_addr}/fresh.bin?token=new"),
            headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
        })
        .await
        .unwrap();

    assert_eq!(
        wait_for_terminal(&engine, id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let done = engine.get(id).await.unwrap().unwrap();
    assert_eq!(done.etag.as_deref(), Some("\"v2-new-cdn\""));
    assert_eq!(std::fs::read(final_p).unwrap(), payload);
    // Verify it requested overlap (64 KiB..128 KiB) and resumed from 128 KiB, never full 0-262143.
    let ranges = good_server.seen_range.lock().unwrap().clone();
    assert!(
        ranges
            .iter()
            .any(|r| r.as_deref() == Some("bytes=65536-131071"))
    );
    assert!(
        ranges
            .iter()
            .any(|r| r.as_deref() == Some("bytes=131072-262143"))
    );
    assert!(
        !ranges
            .iter()
            .any(|r| r.as_deref() == Some("bytes=0-262143"))
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn weak_etag_omits_if_range_and_no_validator_pause_restarts_from_zero() {
    let payload = test_payload(128 * 1024, 5);
    let mut raw_weak = Arc::try_unwrap(MockState::new(payload.clone()))
        .ok()
        .unwrap();
    raw_weak.etag = Some("W/\"weak-1\"".into());
    raw_weak.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".into());
    let weak_server = Arc::new(raw_weak);
    let weak_addr = spawn_mock_server(weak_server.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x44; 32]));
    let engine = test_engine(&tmp, auth);
    let id = engine
        .add_download(AddDownloadOptions::simple(format!(
            "http://{weak_addr}/weak.bin"
        )))
        .await
        .unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    // RFC 9110 §13.1.5: weak ETag -> NEVER send If-Range (nor fall back to Last-Modified).
    assert!(
        weak_server
            .seen_if_range
            .lock()
            .unwrap()
            .iter()
            .all(Option::is_none)
    );

    // Test no-validator pause/crash resume restarts from byte 0 with a warning.
    let mut raw_nv = Arc::try_unwrap(MockState::new(payload.clone()))
        .ok()
        .unwrap();
    raw_nv.etag = None;
    raw_nv.last_modified = None;
    let nv_server = Arc::new(raw_nv);
    let nv_addr = spawn_mock_server(nv_server.clone()).await;

    let mut rx = engine.subscribe();
    let mut opts = AddDownloadOptions::simple(format!("http://{nv_addr}/nv.bin"));
    opts.connections = Some(1);
    let id2 = engine.add_download(opts).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id2, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let rec2 = engine.get(id2).await.unwrap().unwrap();
    let fp = rec2.final_path.unwrap();
    let pp = format!("{fp}.part");
    std::fs::write(&pp, &payload[..64 * 1024]).unwrap();
    std::fs::remove_file(&fp).unwrap();
    engine
        .db()
        .save_probe_and_segments(afflux_core::db::ProbeMetadataUpdate {
            id: id2,
            filename: "nv.bin".into(),
            final_path: Some(fp.clone()),
            part_path: Some(pp.clone()),
            category: "General".into(),
            total_bytes: Some(payload.len() as u64),
            supports_range: true,
            etag: None,
            last_modified: None,
            server_date: None,
            segments: vec![afflux_core::SegmentRecord {
                index: 0,
                start: 0,
                end: Some(payload.len() as u64 - 1),
                downloaded: 64 * 1024,
                completed: false,
            }],
        })
        .await
        .unwrap();
    engine
        .db()
        .checkpoint_segments(
            id2,
            64 * 1024,
            vec![afflux_core::SegmentRecord {
                index: 0,
                start: 0,
                end: Some(payload.len() as u64 - 1),
                downloaded: 64 * 1024,
                completed: false,
            }],
        )
        .await
        .unwrap();
    engine
        .db()
        .set_state(id2, DownloadState::Paused, None, None)
        .await
        .unwrap();

    engine.resume(id2).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id2, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    assert_eq!(std::fs::read(fp).unwrap(), payload);

    let mut saw_warning = false;
    while let Ok(ev) = rx.try_recv() {
        if matches!(ev, EngineEvent::Warning { id, .. } if id == id2) {
            saw_warning = true;
        }
    }
    assert!(
        saw_warning,
        "expected Warning when restarting without validator"
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn session_only_mode_stores_no_auth_blob_and_sanitizes_url() {
    let payload = test_payload(2048, 1);
    let server = MockState::new(payload.clone());
    let addr = spawn_mock_server(server).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&UnavailableKeyProvider);
    let engine = test_engine(&tmp, auth);
    assert!(engine.is_session_only_auth());
    assert!(engine.session_only_notice().is_some());

    let mut opts = AddDownloadOptions::simple(format!(
        "http://alice:secret@{addr}/file.bin?token=supersecret"
    ));
    opts.cookies = Some("sid=cookie".into());
    let id = engine.add_download(opts).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );

    let rec = engine.get(id).await.unwrap().unwrap();
    assert!(rec.auth_blob.is_none());
    assert_eq!(rec.sanitized_url, format!("http://{addr}/file.bin"));
    assert!(!rec.sanitized_url.contains("supersecret"));
    assert!(!rec.sanitized_url.contains("alice:secret"));

    // Path-token URL must not persist the token in sanitized_url OR derived filename.
    let path_tok_id = engine
        .add_download(AddDownloadOptions::simple(format!(
            "http://{addr}/token/myshortsecret"
        )))
        .await
        .unwrap();
    assert_eq!(
        wait_for_terminal(&engine, path_tok_id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let path_tok_rec = engine.get(path_tok_id).await.unwrap().unwrap();
    assert_eq!(
        path_tok_rec.sanitized_url,
        format!("http://{addr}/token/<redacted>")
    );
    assert!(!path_tok_rec.sanitized_url.contains("myshortsecret"));
    assert_eq!(path_tok_rec.filename, "download");
    engine.shutdown().await;
}

#[tokio::test]
async fn zero_byte_file_and_in_session_retry_overlap() {
    let empty_server = MockState::new(vec![]);
    let empty_addr = spawn_mock_server(empty_server).await;

    let payload = test_payload(128 * 1024, 13);
    let mut raw_drop = Arc::try_unwrap(MockState::new(payload.clone()))
        .ok()
        .unwrap();
    raw_drop.etag = None;
    raw_drop.last_modified = None;
    raw_drop.drop_once_at = Some(64 * 1024);
    let drop_server = Arc::new(raw_drop);
    let drop_addr = spawn_mock_server(drop_server.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x55; 32]));
    let engine = test_engine(&tmp, auth);

    let id_empty = engine
        .add_download(AddDownloadOptions::simple(format!(
            "http://{empty_addr}/empty.txt"
        )))
        .await
        .unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id_empty, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let rec_empty = engine.get(id_empty).await.unwrap().unwrap();
    assert_eq!(rec_empty.total_bytes, Some(0));
    assert_eq!(
        std::fs::read(rec_empty.final_path.unwrap()).unwrap().len(),
        0
    );

    let mut opts = AddDownloadOptions::simple(format!("http://{drop_addr}/flaky.bin"));
    opts.connections = Some(1);
    let id_flaky = engine.add_download(opts).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id_flaky, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let rec_flaky = engine.get(id_flaky).await.unwrap().unwrap();
    assert_eq!(
        std::fs::read(rec_flaky.final_path.unwrap()).unwrap(),
        payload
    );
    // In-session retry must request 32 KiB overlap starting at 32768 (65536 - 32768).
    let ranges = drop_server.seen_range.lock().unwrap().clone();
    assert!(
        ranges
            .iter()
            .any(|r| r.as_deref() == Some("bytes=32768-131071")),
        "expected overlap retry range bytes=32768-131071, got {ranges:?}"
    );
    engine.shutdown().await;
}

#[tokio::test]
async fn weak_etag_in_session_retry_verifies_overlap_and_detects_change() {
    // Regression: a weak ETag used to count as "has validator", which skipped
    // BOTH the If-Range header (weak validators select nothing) and the
    // in-session overlap check -- so a file changed on the server mid-download
    // (same size) was silently stitched from two versions.
    let v1 = test_payload(512 * 1024, 7);
    let v2 = test_payload(512 * 1024, 99);
    let mut raw_state = Arc::try_unwrap(MockState::new(v1.clone())).ok().unwrap();
    raw_state.etag = Some("W/\"weak-v1\"".into());
    raw_state.drop_once_at = Some(32 * 1024);
    *raw_state.pending_swap.lock().unwrap() = Some(v2.clone());
    let state = Arc::new(raw_state);
    let addr = spawn_mock_server(state.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x22; 32]));
    let engine = test_engine(&tmp, auth);

    let mut opts = AddDownloadOptions::simple(format!("http://{addr}/changing.bin"));
    opts.connections = Some(1);
    let id = engine.add_download(opts).await.unwrap();

    let final_state = wait_for_terminal(&engine, id, Duration::from_secs(15)).await;
    let rec = engine.get(id).await.unwrap().unwrap();
    assert!(
        matches!(
            final_state,
            DownloadState::Failed | DownloadState::RemoteChanged
        ),
        "changed file must not complete, got {final_state:?}"
    );
    assert_eq!(
        rec.error_code,
        Some(ErrorCode::RemoteChanged),
        "overlap mismatch must surface as RemoteChanged, got {:?} ({:?})",
        rec.error_code,
        rec.error_message
    );
    engine.shutdown().await;
}

async fn wait_for_state(
    engine: &DownloadEngine,
    id: u64,
    want: DownloadState,
    timeout: Duration,
) -> DownloadState {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Some(rec) = engine.get(id).await.unwrap()
            && rec.state == want
        {
            return rec.state;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for download {id} to reach {want:?}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn pause_while_queued_persists_before_slot_is_granted() {
    // Regression: the lifecycle used to await the concurrency slot before
    // reading the pause signal, and pause() returned without persisting
    // state for active tasks -- so a queued download paused by the user was
    // still `Queued` in the DB and a daemon restart would have run it.
    let payload = test_payload(256 * 1024, 3);
    let state = MockState::new(payload.clone());
    state.hold_requests.store(true, Ordering::SeqCst);
    let addr = spawn_mock_server(state.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x33; 32]));
    let mut cfg = EngineConfig::new(tmp.path().join("data"), tmp.path().join("downloads"));
    cfg.max_concurrent = 1;
    let engine = DownloadEngine::open_with_auth(cfg, auth).unwrap();

    let mut opts_a = AddDownloadOptions::simple(format!("http://{addr}/a.bin"));
    opts_a.connections = Some(1);
    let id_a = engine.add_download(opts_a).await.unwrap();
    // A occupies the only slot, held in its probe request.
    wait_for_state(
        &engine,
        id_a,
        DownloadState::Probing,
        Duration::from_secs(5),
    )
    .await;

    let mut opts_b = AddDownloadOptions::simple(format!("http://{addr}/b.bin"));
    opts_b.connections = Some(1);
    let id_b = engine.add_download(opts_b).await.unwrap();
    wait_for_state(&engine, id_b, DownloadState::Queued, Duration::from_secs(5)).await;

    engine.pause(id_b).await.unwrap();
    // Must reach Paused in the DB while still waiting for the slot.
    wait_for_state(&engine, id_b, DownloadState::Paused, Duration::from_secs(5)).await;

    state.hold_requests.store(false, Ordering::SeqCst);
    assert_eq!(
        wait_for_terminal(&engine, id_a, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    // B stays paused after the slot frees: it must not have started.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let rec_b = engine.get(id_b).await.unwrap().unwrap();
    assert_eq!(rec_b.state, DownloadState::Paused);
    engine.shutdown().await;
}

#[tokio::test]
async fn pause_resume_cancel_and_cancel_completed_through_engine() {
    let payload = test_payload(256 * 1024, 5);
    let state = MockState::new(payload.clone());
    let addr = spawn_mock_server(state.clone()).await;

    let tmp = tempfile::tempdir().unwrap();
    let auth = AuthStore::from_provider(&MemoryKeyProvider::from_bytes([0x44; 32]));
    let engine = test_engine(&tmp, auth);

    // Pause a downloading item, then resume it to a verified completion.
    state.hold_requests.store(true, Ordering::SeqCst);
    let mut opts = AddDownloadOptions::simple(format!("http://{addr}/pr.bin"));
    opts.connections = Some(1);
    let id = engine.add_download(opts).await.unwrap();
    wait_for_state(&engine, id, DownloadState::Probing, Duration::from_secs(5)).await;
    engine.pause(id).await.unwrap();
    state.hold_requests.store(false, Ordering::SeqCst);
    wait_for_state(&engine, id, DownloadState::Paused, Duration::from_secs(10)).await;

    engine.resume(id).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id, Duration::from_secs(10)).await,
        DownloadState::Completed
    );
    let rec = engine.get(id).await.unwrap().unwrap();
    assert_eq!(
        std::fs::read(rec.final_path.clone().unwrap()).unwrap(),
        payload
    );

    // Cancelling a completed download is a no-op (state must not be rewritten).
    engine.cancel(id).await.unwrap();
    let rec = engine.get(id).await.unwrap().unwrap();
    assert_eq!(rec.state, DownloadState::Completed);

    // Cancelling a FAILED download discards it (unlike Completed): state
    // becomes Canceled so the part file/credentials can be dropped.
    state.reject_403.store(true, Ordering::SeqCst);
    let mut opts_failed = AddDownloadOptions::simple(format!("http://{addr}/failed.bin"));
    opts_failed.connections = Some(1);
    let id_failed = engine.add_download(opts_failed).await.unwrap();
    assert_eq!(
        wait_for_terminal(&engine, id_failed, Duration::from_secs(10)).await,
        DownloadState::Failed
    );
    state.reject_403.store(false, Ordering::SeqCst);
    engine.cancel(id_failed).await.unwrap();
    let rec_failed = engine.get(id_failed).await.unwrap().unwrap();
    assert_eq!(rec_failed.state, DownloadState::Canceled);

    // Cancel a downloading item: terminal Canceled, no final file left.
    state.hold_requests.store(true, Ordering::SeqCst);
    let mut opts2 = AddDownloadOptions::simple(format!("http://{addr}/cancel.bin"));
    opts2.connections = Some(1);
    let id2 = engine.add_download(opts2).await.unwrap();
    wait_for_state(&engine, id2, DownloadState::Probing, Duration::from_secs(5)).await;
    engine.cancel(id2).await.unwrap();
    state.hold_requests.store(false, Ordering::SeqCst);
    wait_for_state(
        &engine,
        id2,
        DownloadState::Canceled,
        Duration::from_secs(10),
    )
    .await;
    let rec2 = engine.get(id2).await.unwrap().unwrap();
    if let Some(final_path) = &rec2.final_path {
        assert!(
            !std::path::Path::new(final_path).exists(),
            "cancelled download must not leave a final file"
        );
    }
    engine.shutdown().await;
}
