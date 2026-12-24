#![cfg(feature = "media")]

use aes::Aes128;
use afflux_core::ErrorCode;
use afflux_core::media::dash::{download_dash_representation, parse_mpd};
use afflux_core::media::hls::{HlsPlaylist, download_hls_playlist, parse_m3u8, sequence_iv};
use afflux_core::media::{MediaDownloaderConfig, build_media_http_client};
use cbc::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::Pkcs7};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

type Aes128CbcEnc = cbc::Encryptor<Aes128>;

fn encrypt_aes128(key: &[u8; 16], iv: &[u8; 16], plain: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; plain.len() + 16];
    buf[..plain.len()].copy_from_slice(plain);
    let ct = Aes128CbcEnc::new(key.into(), iv.into())
        .encrypt_padded::<Pkcs7>(&mut buf, plain.len())
        .unwrap();
    ct.to_vec()
}

async fn spawn_static_server(
    routes: HashMap<String, Vec<u8>>,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let routes = Arc::new(routes);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let routes = routes.clone();
            let hits = hits_bg.clone();
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut req_buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path.contains("seg") {
                    hits.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(body) = routes.get(path) {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                } else {
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            });
        }
    });

    (format!("http://{addr}"), hits, handle)
}

#[tokio::test]
async fn hls_aes128_download_with_init_and_resume() {
    let key = [0x5au8; 16];
    let init = b"INIT_HEADER_";
    let seg0_plain = b"SEGMENT_ZERO_PAYLOAD";
    let seg1_plain = b"SEGMENT_ONE_PAYLOAD!";
    let seg0_ct = encrypt_aes128(&key, &sequence_iv(1), seg0_plain);
    let seg1_ct = encrypt_aes128(&key, &sequence_iv(2), seg1_plain);

    let mut routes = HashMap::new();
    routes.insert("/key.bin".into(), key.to_vec());
    routes.insert("/init.mp4".into(), init.to_vec());
    routes.insert("/seg0.ts".into(), seg0_ct);
    routes.insert("/seg1.ts".into(), seg1_ct);

    let (base, hits, server) = spawn_static_server(routes).await;
    let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:1
#EXT-X-MAP:URI=\"init.mp4\"
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"
#EXTINF:6.0,
seg0.ts
#EXTINF:6.0,
seg1.ts
#EXT-X-ENDLIST
";
    let manifest_url = format!("{base}/list.m3u8");
    let HlsPlaylist::Media(media) = parse_m3u8(m3u8, &manifest_url).unwrap() else {
        panic!("expected media playlist");
    };
    let origin = url::Url::parse(&manifest_url).unwrap();

    let tmp = tempfile::tempdir().unwrap();
    let work_dir = tmp.path().join("work");
    let dest = tmp.path().join("output.mp4");

    // Pre-populate cached init segment (index 0) and seg0 (index 1) plus matching cache
    // fingerprint to verify resume skips them.
    let fp = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(format!("hls\0|{base}/key.bin:1|{base}/key.bin:2|\0"));
        for (i, u) in [
            (0usize, format!("{base}/init.mp4")),
            (1usize, format!("{base}/seg0.ts")),
            (2usize, format!("{base}/seg1.ts")),
        ] {
            h.update(i.to_le_bytes());
            h.update(b":");
            h.update(u.as_bytes());
            h.update(b":\n");
        }
        h.finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    tokio::fs::create_dir_all(&work_dir).await.unwrap();
    tokio::fs::write(work_dir.join(".cache_fingerprint"), fp.as_bytes())
        .await
        .unwrap();
    tokio::fs::write(work_dir.join("000000.seg"), init)
        .await
        .unwrap();
    tokio::fs::write(work_dir.join("000001.seg"), seg0_plain)
        .await
        .unwrap();

    let cfg = MediaDownloaderConfig::default();
    let client = build_media_http_client(&cfg).unwrap();
    let assembled = download_hls_playlist::<fn(_)>(
        &client,
        &cfg,
        &media,
        &work_dir,
        &dest,
        Some(&origin),
        None,
    )
    .await
    .unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(init);
    expected.extend_from_slice(seg0_plain);
    expected.extend_from_slice(seg1_plain);
    assert_eq!(assembled, expected.len() as u64);
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), expected);
    // Only seg1 should have been fetched from the server.
    assert_eq!(hits.load(Ordering::Relaxed), 1);

    server.abort();
}

#[tokio::test]
async fn dash_segment_template_download_assembles_correctly() {
    let init = b"FTYP_MOOV";
    let seg1 = b"MOOF_MDAT_1";
    let seg2 = b"MOOF_MDAT_2";

    let mut routes = HashMap::new();
    routes.insert("/v1/init.mp4".into(), init.to_vec());
    routes.insert("/v1/seg-1.m4s".into(), seg1.to_vec());
    routes.insert("/v1/seg-2.m4s".into(), seg2.to_vec());

    let (base, hits, server) = spawn_static_server(routes).await;
    let mpd = r#"<MPD type="static" mediaPresentationDuration="PT8S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number$.m4s"/>
      <Representation id="v1" bandwidth="1500000" width="1280" height="720"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
    let manifest_url = format!("{base}/manifest.mpd");
    let parsed = parse_mpd(mpd, &manifest_url).unwrap();
    let origin = url::Url::parse(&manifest_url).unwrap();
    let rep = &parsed.video_representations[0];

    let tmp = tempfile::tempdir().unwrap();
    let work_dir = tmp.path().join("dash-work");
    let dest = tmp.path().join("dash-out.mp4");
    let cfg = MediaDownloaderConfig::default();
    let client = build_media_http_client(&cfg).unwrap();

    download_dash_representation::<fn(_)>(
        &client,
        &cfg,
        rep,
        &work_dir,
        &dest,
        Some(&origin),
        None,
    )
    .await
    .unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(init);
    expected.extend_from_slice(seg1);
    expected.extend_from_slice(seg2);
    assert_eq!(tokio::fs::read(&dest).await.unwrap(), expected);
    assert_eq!(hits.load(Ordering::Relaxed), 2);

    server.abort();
}

#[test]
fn drm_error_code_is_consistent() {
    let hls = "#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm\"\n#EXTINF:5,\na.ts\n";
    assert_eq!(
        parse_m3u8(hls, "https://example.com/a.m3u8")
            .unwrap_err()
            .code(),
        ErrorCode::DrmUnsupported
    );

    let dash = r#"<MPD><Period><AdaptationSet contentType="video"><ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"/><Representation id="1" bandwidth="1000"/></AdaptationSet></Period></MPD>"#;
    assert_eq!(
        parse_mpd(dash, "https://example.com/a.mpd")
            .unwrap_err()
            .code(),
        ErrorCode::DrmUnsupported
    );
}

#[tokio::test]
async fn fetch_bytes_rejects_mismatched_content_range_and_cross_origin_leaks() {
    use afflux_core::media::{ByteRange, fetch_bytes};
    use std::sync::Mutex;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let saw_cookie = Arc::new(Mutex::new(false));
    let saw_cookie_bg = saw_cookie.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = vec![0u8; 4096];
            let Ok(n) = sock.read(&mut buf).await else {
                continue;
            };
            let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if req.contains("cookie:") {
                *saw_cookie_bg.lock().unwrap() = true;
            }
            let body = if req.contains("bad-range") {
                b"WRONG" as &[u8]
            } else {
                b"OK"
            };
            let resp = if req.contains("bad-range") {
                format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-4/10\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.write_all(body).await;
        }
    });

    let cfg = MediaDownloaderConfig {
        cookies: Some("sid=SECRET".into()),
        referer: Some("https://manifest.example.com/list.m3u8".into()),
        ..MediaDownloaderConfig::default()
    };
    let client = build_media_http_client(&cfg).unwrap();
    let foreign_origin = url::Url::parse("https://manifest.example.com/list.m3u8").unwrap();

    // Cross-origin direct segment request must NOT send Cookie.
    let (data, _) = fetch_bytes(
        &client,
        &cfg,
        &format!("http://{addr}/ok"),
        None,
        1024,
        Some(&foreign_origin),
    )
    .await
    .unwrap();
    assert_eq!(data, b"OK");
    assert!(!*saw_cookie.lock().unwrap());

    // Mismatched Content-Range (requested 5..=9, got 0..=4) must fail.
    let err = fetch_bytes(
        &client,
        &cfg,
        &format!("http://{addr}/bad-range"),
        Some(ByteRange {
            offset: 5,
            length: 5,
        }),
        1024,
        Some(&foreign_origin),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::RemoteChanged);

    server.abort();
}
