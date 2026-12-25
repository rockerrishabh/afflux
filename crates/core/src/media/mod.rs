//! Media extraction and adaptive streaming (HLS `.m3u8`, DASH `.mpd`, sidecar extractor).
//!
//! Explicit policy: **NO DRM circumvention.** Any HLS `SAMPLE-AES*` / FairPlay / Widevine /
//! PlayReady key system, DASH `<ContentProtection>` DRM scheme, or extractor-reported DRM
//! stream is rejected with [`CoreError::DrmUnsupported`].

pub mod dash;
pub mod extractor;
pub mod hls;
pub mod sidecar_provision;

use crate::error::CoreError;
use crate::http_parse::{ContentRange, parse_content_range};
use crate::redact::{is_sensitive_header, redact_url_for_log};
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE,
    REFERER, USER_AGENT,
};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;

/// Maximum manifest body size accepted by the HLS/DASH parsers (guards against OOM on hostile input).
pub const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;

/// Maximum redirect hops followed manually when fetching manifests, keys, or segments.
const MAX_REDIRECT_HOPS: usize = 10;

/// Origin protocol of a discovered media item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaProtocol {
    Hls,
    Dash,
    Extractor,
}

/// Kind of media track within a stream bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaStreamKind {
    Video,
    Audio,
    Subtitle,
    Muxed,
}

/// Byte sub-range within a remote resource (RFC 8216 `BYTERANGE` / DASH `SegmentBase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub offset: u64,
    pub length: u64,
}

impl ByteRange {
    pub fn end_inclusive(self) -> Option<u64> {
        if self.length == 0 {
            return None;
        }
        self.offset.checked_add(self.length - 1)
    }

    pub fn to_http_header(self) -> Option<String> {
        let end = self.end_inclusive()?;
        Some(format!("bytes={}-{end}", self.offset))
    }
}

/// A selectable video, audio, or muxed track.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaTrack {
    pub id: String,
    pub kind: MediaStreamKind,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub codecs: Option<String>,
    #[serde(default)]
    pub bandwidth_bps: Option<u64>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub frame_rate: Option<f64>,
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub is_default: bool,
    /// True when the stream uses standard AES-128-CBC (non-DRM) segment encryption.
    #[serde(default)]
    pub encrypted: bool,
}

/// Subtitle or caption track metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub language: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    pub url: String,
    #[serde(default)]
    pub is_auto_generated: bool,
}

/// Chapter marker extracted from media metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub title: String,
    pub start_ms: u64,
    #[serde(default)]
    pub end_ms: Option<u64>,
}

/// Unified metadata model returned by HLS/DASH parsers and sidecar extractors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub source_url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    pub protocol: MediaProtocol,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub video_tracks: Vec<MediaTrack>,
    #[serde(default)]
    pub audio_tracks: Vec<MediaTrack>,
    #[serde(default)]
    pub subtitles: Vec<SubtitleTrack>,
    #[serde(default)]
    pub chapters: Vec<Chapter>,
}

/// Single entry in an extracted playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub index: u32,
    pub id: String,
    #[serde(default)]
    pub title: Option<String>,
    pub url: String,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// Playlist metadata returned by an extractor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistInfo {
    pub source_url: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub items: Vec<PlaylistItem>,
}

/// User preference for selecting tracks from adaptive playlists or extractor results.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum QualitySelector {
    #[default]
    Best,
    MaxHeight {
        height: u32,
    },
    AudioOnly,
    FormatId {
        id: String,
    },
}

/// Progress snapshot emitted during concurrent segment downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentDownloadProgress {
    pub completed_segments: usize,
    pub total_segments: usize,
    pub downloaded_bytes: u64,
}

/// Configuration for fetching adaptive streaming manifests, keys, and segments.
#[derive(Debug, Clone)]
pub struct MediaDownloaderConfig {
    pub concurrency: usize,
    pub max_retries: u32,
    pub timeout: Duration,
    pub headers: BTreeMap<String, String>,
    pub cookies: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub proxy_url: Option<String>,
}

impl Default for MediaDownloaderConfig {
    fn default() -> Self {
        Self {
            concurrency: 4,
            max_retries: 3,
            timeout: Duration::from_secs(30),
            headers: BTreeMap::new(),
            cookies: None,
            referer: None,
            user_agent: None,
            proxy_url: None,
        }
    }
}

/// Returns true when `raw` is an HTTP(S) URL whose pathname ends in `.m3u8` or `.mpd`
/// (correctly ignoring query strings and `#fragment` components).
pub fn is_adaptive_manifest_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let lower = parsed.path().to_ascii_lowercase();
    lower.ends_with(".m3u8") || lower.ends_with(".mpd")
}

/// Ensures a URL uses `http` or `https` (blocks `file:`, `javascript:`, `data:`, etc.).
pub fn validate_http_url(raw: &str) -> Result<Url, CoreError> {
    let trimmed = raw.trim();
    let parsed = Url::parse(trimmed).map_err(|_| {
        CoreError::InvalidRequest(format!(
            "invalid media URL: {}",
            redact_url_for_log(trimmed)
        ))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(CoreError::InvalidRequest(
            "only http:// and https:// media URLs are supported".into(),
        ));
    }
    Ok(parsed)
}

/// Resolves a possibly-relative reference against `base`, allowing only HTTP/HTTPS results.
pub(crate) fn resolve_http_ref(base: &Url, reference: &str) -> Result<String, CoreError> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidRequest(
            "empty media URI reference".into(),
        ));
    }
    let joined = base
        .join(trimmed)
        .map_err(|_| CoreError::InvalidRequest("invalid relative media URI".into()))?;
    if !matches!(joined.scheme(), "http" | "https") || joined.host_str().is_none() {
        return Err(CoreError::InvalidRequest(
            "resolved media URI must use http:// or https://".into(),
        ));
    }
    Ok(joined.into())
}

/// Returns true if a key format / URI / scheme identifier matches a known DRM system.
pub fn is_drm_key_system(identifier: &str) -> bool {
    let lower = identifier.trim().to_ascii_lowercase();
    const DRM_MARKERS: &[&str] = &[
        // Widevine
        "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
        "widevine",
        // PlayReady
        "9a04f079-9840-4286-ab92-e65be0885f95",
        "playready",
        "com.microsoft.playready",
        // FairPlay
        "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
        "fairplay",
        "com.apple.streamingkeydelivery",
        "skd://",
        // ClearKey / Common Encryption / Other DRM schemes
        "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b",
        "e2719d58-a985-b3c9-781a-b030af78d30e",
        "urn:mpeg:dash:mp4protection:2011",
        "5e629af5-38da-4063-8977-97ffbd9902d4", // Marlin
        "adb41c24-2dbf-4a6d-958b-4457c0d27b95", // Nagra
        "80a6be7e-1448-4c37-9e70-d5aebe04c8d2", // Irdeto
        "9a27dd82-fde2-4725-8cbc-4234aa06ec09", // Verimatrix
        "urn:uuid:",
    ];
    DRM_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Builds a strict HTTP/1.1-only `reqwest::Client` with manual redirect handling.
pub fn build_media_http_client(cfg: &MediaDownloaderConfig) -> Result<Client, CoreError> {
    let mut builder = Client::builder()
        .http1_only()
        .redirect(Policy::none())
        .timeout(cfg.timeout)
        .connect_timeout(Duration::from_secs(15));
    if let Some(proxy_raw) = cfg.proxy_url.as_deref() {
        let proxy = reqwest::Proxy::all(proxy_raw)
            .map_err(|_| CoreError::InvalidRequest("invalid proxy URL".into()))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| CoreError::Internal(format!("failed to build media HTTP client: {e}")))
}

/// Builds a strict HTTP/1.1-only streaming `reqwest::Client` without a total request
/// deadline, using only connect and per-read timeouts so long progressive tracks succeed.
pub fn build_media_stream_client(cfg: &MediaDownloaderConfig) -> Result<Client, CoreError> {
    let mut builder = Client::builder()
        .http1_only()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(cfg.timeout);
    if let Some(proxy_raw) = cfg.proxy_url.as_deref() {
        let proxy = reqwest::Proxy::all(proxy_raw)
            .map_err(|_| CoreError::InvalidRequest("invalid proxy URL".into()))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(|e| CoreError::Internal(format!("failed to build media stream client: {e}")))
}

fn build_request_headers(
    cfg: &MediaDownloaderConfig,
    range: Option<ByteRange>,
    same_origin: bool,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    if let Some(ua) = cfg.user_agent.as_deref()
        && let Ok(v) = HeaderValue::from_str(ua)
    {
        headers.insert(USER_AGENT, v);
    }
    if same_origin {
        if let Some(ref_val) = cfg.referer.as_deref()
            && let Ok(v) = HeaderValue::from_str(ref_val)
        {
            headers.insert(REFERER, v);
        }
        if let Some(cookies) = cfg.cookies.as_deref()
            && let Ok(v) = HeaderValue::from_str(cookies)
        {
            headers.insert(reqwest::header::COOKIE, v);
        }
        for (name, val) in &cfg.headers {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(val),
            ) {
                headers.insert(hn, hv);
            }
        }
    } else {
        // Cross-origin redirect: drop cookies, Referer, and sensitive/custom auth headers.
        for (name, val) in &cfg.headers {
            if !is_sensitive_header(name)
                && name.eq_ignore_ascii_case("accept")
                && let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(val),
                )
            {
                headers.insert(hn, hv);
            }
        }
    }
    if let Some(br) = range
        && let Some(val) = br.to_http_header()
        && let Ok(hv) = HeaderValue::from_str(&val)
    {
        headers.insert(RANGE, hv);
    }
    headers
}

fn origins_match(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Fetches a bounded response body (HTTP/1.1, manual redirects stripping sensitive headers cross-origin).
///
/// `credential_origin` restricts cookies, `Referer`, and custom headers strictly to the
/// trusted manifest origin even when a manifest directly references a cross-origin segment or key.
pub async fn fetch_bytes(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    url_str: &str,
    range: Option<ByteRange>,
    max_bytes: usize,
    credential_origin: Option<&Url>,
) -> Result<(Vec<u8>, Url), CoreError> {
    let initial = validate_http_url(url_str)?;
    let trusted_origin = credential_origin.unwrap_or(&initial);
    let mut current = initial.clone();

    for _hop in 0..=MAX_REDIRECT_HOPS {
        let same_origin = origins_match(trusted_origin, &current);
        let headers = build_request_headers(cfg, range, same_origin);
        let resp = client
            .get(current.clone())
            .headers(headers)
            .send()
            .await
            .map_err(|e| CoreError::from_reqwest(&e))?;

        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    CoreError::Internal("redirect response missing Location header".into())
                })?;
            let next_str = resolve_http_ref(&current, loc)?;
            current = validate_http_url(&next_str)?;
            continue;
        }

        if matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE
        ) {
            return Err(CoreError::ExpiredLink {
                status: status.as_u16(),
                message: format!("media server returned HTTP {}", status.as_u16()),
            });
        }
        if !status.is_success() {
            return Err(CoreError::Internal(format!(
                "media request failed with HTTP {}",
                status.as_u16()
            )));
        }

        if range.is_some()
            && let Some(ce) = resp
                .headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok())
            && !ce.trim().is_empty()
            && !ce.trim().eq_ignore_ascii_case("identity")
        {
            return Err(CoreError::RemoteChanged(
                "server returned non-identity Content-Encoding for ranged media request".into(),
            ));
        }

        // Validate Content-Range on 206 Partial Content before accepting any ranged bytes.
        if let Some(br) = range
            && status == StatusCode::PARTIAL_CONTENT
        {
            let expected_end = br
                .end_inclusive()
                .ok_or_else(|| CoreError::InvalidRequest("empty byte range requested".into()))?;
            let cr_header = resp
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    CoreError::RemoteChanged(
                        "server returned HTTP 206 without Content-Range header".into(),
                    )
                })?;
            let (start, end) = match parse_content_range(cr_header) {
                Some(ContentRange::Range { start, end, .. }) => (start, end),
                _ => {
                    return Err(CoreError::RemoteChanged(
                        "server returned invalid Content-Range header".into(),
                    ));
                }
            };
            if start != br.offset || end != expected_end {
                return Err(CoreError::RemoteChanged(format!(
                    "Content-Range mismatch: requested {}-{expected_end}, got {start}-{end}",
                    br.offset
                )));
            }
        }

        // If we explicitly requested a byte range and the server returned 200 OK instead of
        // 206 Partial Content, slice locally only if within max_bytes.
        let got_full_for_range = range.is_some() && status == StatusCode::OK;

        let mut buf = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| CoreError::from_reqwest(&e))?;
            if buf.len().saturating_add(bytes.len()) > max_bytes {
                return Err(CoreError::InvalidRequest(format!(
                    "media response exceeded limit of {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(&bytes);
        }

        if let Some(br) = range {
            if got_full_for_range {
                let start = usize::try_from(br.offset)
                    .map_err(|_| CoreError::InvalidRequest("byte range offset overflow".into()))?;
                let end = br
                    .offset
                    .checked_add(br.length)
                    .and_then(|e| usize::try_from(e).ok())
                    .ok_or_else(|| CoreError::InvalidRequest("byte range end overflow".into()))?;
                if end > buf.len() {
                    return Err(CoreError::RemoteChanged(
                        "server ignored Range and returned shorter body".into(),
                    ));
                }
                buf = buf[start..end].to_vec();
            } else if status == StatusCode::PARTIAL_CONTENT && buf.len() as u64 != br.length {
                return Err(CoreError::RemoteChanged(format!(
                    "partial body length mismatch: expected {} bytes, got {}",
                    br.length,
                    buf.len()
                )));
            }
        }

        return Ok((buf, current));
    }

    Err(CoreError::Internal("too many redirects".into()))
}

/// Fetches a UTF-8 manifest body up to [`MAX_MANIFEST_BYTES`], scoping any credentials
/// strictly to `credential_origin` (never forwarding them to cross-origin child manifests).
pub async fn fetch_manifest_text_with_origin(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    url_str: &str,
    credential_origin: Option<&Url>,
) -> Result<(String, Url), CoreError> {
    let (bytes, final_url) = fetch_bytes(
        client,
        cfg,
        url_str,
        None,
        MAX_MANIFEST_BYTES,
        credential_origin,
    )
    .await?;
    let text = String::from_utf8(bytes)
        .map_err(|_| CoreError::InvalidRequest("media manifest is not valid UTF-8".into()))?;
    Ok((text, final_url))
}

/// Fetches a UTF-8 manifest body up to [`MAX_MANIFEST_BYTES`].
pub async fn fetch_manifest_text(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    url_str: &str,
) -> Result<(String, Url), CoreError> {
    let origin = validate_http_url(url_str)?;
    fetch_manifest_text_with_origin(client, cfg, url_str, Some(&origin)).await
}

/// Computes a stable SHA-256 fingerprint for a segment list (plus optional salt/key metadata)
/// so stale cached `.seg` files from a different playlist are never spliced into a download.
pub(crate) fn compute_segment_fingerprint(segments: &[FetchSegment], extra: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(extra.as_bytes());
    hasher.update(b"\0");
    for seg in segments {
        hasher.update(seg.index.to_le_bytes());
        hasher.update(b":");
        hasher.update(seg.url.as_bytes());
        hasher.update(b":");
        if let Some(br) = seg.range {
            hasher.update(br.offset.to_le_bytes());
            hasher.update(b"-");
            hasher.update(br.length.to_le_bytes());
        }
        hasher.update(b"\n");
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Internal descriptor for a single fetchable media segment (init or chunk).
#[derive(Debug, Clone)]
pub(crate) struct FetchSegment {
    pub index: usize,
    pub url: String,
    pub range: Option<ByteRange>,
}

/// Default per-segment byte cap (256 MiB) preventing runaway responses.
pub(crate) const MAX_SEGMENT_BYTES: usize = 256 * 1024 * 1024;

fn is_retryable(err: &CoreError) -> bool {
    matches!(err, CoreError::NetworkTimeout(_) | CoreError::Internal(_))
}

/// Downloads `segments` concurrently with retry/backoff, exclusive work-dir locking,
/// cache fingerprinting, and durable per-segment caching, then assembles them atomically
/// into `dest_path`.
///
/// Resumability: any segment whose `.seg` file already exists in `work_dir` is reused only
/// when the stored cache fingerprint matches `cache_fingerprint`. On first task failure all
/// sibling tasks are aborted immediately via `JoinSet::abort_all()`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_and_assemble_segments<F, Fut, P>(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    segments: Vec<FetchSegment>,
    work_dir: &Path,
    dest_path: &Path,
    credential_origin: Option<&Url>,
    cache_fingerprint: &str,
    transform: Arc<F>,
    on_progress: Option<Arc<P>>,
) -> Result<u64, CoreError>
where
    F: Fn(usize, Vec<u8>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Vec<u8>, CoreError>> + Send + 'static,
    P: Fn(SegmentDownloadProgress) + Send + Sync + 'static,
{
    if segments.is_empty() {
        return Err(CoreError::InvalidRequest(
            "playlist contains no segments".into(),
        ));
    }
    fs::create_dir_all(work_dir).await?;
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).await?;
    }

    // Acquire an exclusive lock on `work_dir` so two downloads never race on shared `.seg` paths.
    let lock_path = work_dir.join(".afflux.seg.lock");
    let _lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .and_then(|f| {
            f.try_lock().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "work directory is locked by another active media download",
                )
            })?;
            Ok(f)
        })
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                CoreError::EngineLocked(lock_path.to_string_lossy().into_owned())
            } else {
                CoreError::from_io(e)
            }
        })?;

    // Validate cache fingerprint: wipe stale `.seg`/`.tmp` files if manifest changed.
    let fp_path = work_dir.join(".cache_fingerprint");
    let existing_fp = fs::read_to_string(&fp_path).await.ok();
    if existing_fp.as_deref().map(str::trim) != Some(cache_fingerprint) {
        let mut entries = fs::read_dir(work_dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.ends_with(".seg") || name_s.ends_with(".seg.tmp") {
                let _ = fs::remove_file(entry.path()).await;
            }
        }
        fs::write(&fp_path, cache_fingerprint.as_bytes()).await?;
    }

    let total_segments = segments.len();
    let sem = Arc::new(Semaphore::new(cfg.concurrency.clamp(1, 16)));
    let completed = Arc::new(AtomicUsize::new(0));
    let total_bytes = Arc::new(AtomicU64::new(0));
    let owned_origin = credential_origin.cloned();

    let mut join_set = JoinSet::new();
    for seg in segments {
        let client = client.clone();
        let cfg = cfg.clone();
        let sem = sem.clone();
        let work_dir = work_dir.to_path_buf();
        let origin = owned_origin.clone();
        let transform = transform.clone();
        let completed = completed.clone();
        let total_bytes = total_bytes.clone();
        let on_progress = on_progress.clone();

        join_set.spawn(async move {
            let _permit = sem
                .acquire()
                .await
                .map_err(|_| CoreError::Internal("segment semaphore closed".into()))?;
            let final_seg_path = seg_file_path(&work_dir, seg.index);
            if let Ok(meta) = fs::metadata(&final_seg_path).await
                && meta.len() > 0
            {
                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                let bytes = total_bytes.fetch_add(meta.len(), Ordering::Relaxed) + meta.len();
                if let Some(cb) = &on_progress {
                    cb(SegmentDownloadProgress {
                        completed_segments: done,
                        total_segments,
                        downloaded_bytes: bytes,
                    });
                }
                return Ok::<(), CoreError>(());
            }

            let mut attempt: u32 = 0;
            let raw = loop {
                match fetch_bytes(
                    &client,
                    &cfg,
                    &seg.url,
                    seg.range,
                    MAX_SEGMENT_BYTES,
                    origin.as_ref(),
                )
                .await
                {
                    Ok((data, _)) => break data,
                    Err(err) if attempt < cfg.max_retries && is_retryable(&err) => {
                        attempt += 1;
                        let backoff_ms = 200u64.saturating_mul(1u64 << attempt.min(5));
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    }
                    Err(err) => return Err(err),
                }
            };

            let processed = transform(seg.index, raw).await?;
            let tmp_path = final_seg_path.with_extension("seg.tmp");
            let mut file = File::create(&tmp_path).await?;
            file.write_all(&processed).await?;
            file.flush().await?;
            file.sync_data().await?;
            drop(file);
            fs::rename(&tmp_path, &final_seg_path).await?;

            let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
            let bytes = total_bytes.fetch_add(processed.len() as u64, Ordering::Relaxed)
                + processed.len() as u64;
            if let Some(cb) = &on_progress {
                cb(SegmentDownloadProgress {
                    completed_segments: done,
                    total_segments,
                    downloaded_bytes: bytes,
                });
            }
            Ok(())
        });
    }

    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                return Err(err);
            }
            Err(join_err) => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                return Err(CoreError::Internal(format!(
                    "segment task panicked: {join_err}"
                )));
            }
        }
    }

    // Assemble segments sequentially into a temporary file, sync, then rename atomically.
    let part_path = dest_path.with_extension(format!(
        "{}.part",
        dest_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("media")
    ));
    let mut out = File::create(&part_path).await?;
    let mut assembled_bytes: u64 = 0;
    let mut copy_buf = vec![0u8; 64 * 1024];

    for index in 0..total_segments {
        let seg_path = seg_file_path(work_dir, index);
        let mut inp = File::open(&seg_path).await?;
        loop {
            let n = inp.read(&mut copy_buf).await?;
            if n == 0 {
                break;
            }
            out.write_all(&copy_buf[..n]).await?;
            assembled_bytes = assembled_bytes.saturating_add(n as u64);
        }
    }
    out.flush().await?;
    out.sync_data().await?;
    drop(out);

    fs::rename(&part_path, dest_path).await?;
    #[cfg(unix)]
    if let Some(parent) = dest_path.parent()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }

    drop(_lock_file);
    let _ = fs::remove_dir_all(work_dir).await;
    Ok(assembled_bytes)
}

fn seg_file_path(work_dir: &Path, index: usize) -> PathBuf {
    work_dir.join(format!("{index:06}.seg"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_range_header_formatting() {
        let r = ByteRange {
            offset: 100,
            length: 50,
        };
        assert_eq!(r.to_http_header().as_deref(), Some("bytes=100-149"));
        let zero = ByteRange {
            offset: 0,
            length: 0,
        };
        assert_eq!(zero.to_http_header(), None);
    }

    #[test]
    fn drm_marker_detection_covers_major_systems() {
        assert!(is_drm_key_system("com.apple.streamingkeydelivery"));
        assert!(is_drm_key_system("skd://key.example.com/123"));
        assert!(is_drm_key_system(
            "urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"
        ));
        assert!(is_drm_key_system(
            "urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95"
        ));
        assert!(is_drm_key_system("urn:mpeg:dash:mp4protection:2011"));
        assert!(!is_drm_key_system("identity"));
        assert!(!is_drm_key_system("https://example.com/key.bin"));
    }

    #[test]
    fn validate_http_url_blocks_non_http_schemes() {
        assert!(validate_http_url("https://example.com/master.m3u8").is_ok());
        assert!(validate_http_url("http://127.0.0.1:8080/a.mpd").is_ok());
        assert!(validate_http_url("file:///etc/passwd").is_err());
        assert!(validate_http_url("javascript:alert(1)").is_err());
        assert!(validate_http_url("ftp://example.com/a.m3u8").is_err());
    }
}
