//! Native Rust HLS (`.m3u8`) parser, AES-128-CBC decryptor, and segment downloader.
//!
//! Supports:
//! - Master playlists (`#EXT-X-STREAM-INF`, `#EXT-X-MEDIA` audio/subtitle groups)
//! - Media playlists (`#EXTINF`, `#EXT-X-MAP`, `#EXT-X-BYTERANGE`, `#EXT-X-MEDIA-SEQUENCE`)
//! - Standard RFC 8216 `METHOD=AES-128` (AES-128-CBC + PKCS#7) decryption
//!
//! Explicitly rejects DRM-protected streams (`SAMPLE-AES`, `SAMPLE-AES-CTR`, `SAMPLE-AES-CENC`,
//! FairPlay, Widevine, PlayReady, etc.) with [`CoreError::DrmUnsupported`].

use crate::error::CoreError;
use crate::media::{
    ByteRange, FetchSegment, MAX_MANIFEST_BYTES, MediaDownloaderConfig, MediaInfo, MediaProtocol,
    MediaStreamKind, MediaTrack, QualitySelector, SegmentDownloadProgress, SubtitleTrack,
    compute_segment_fingerprint, download_and_assemble_segments, fetch_bytes, is_drm_key_system,
    resolve_http_ref, validate_http_url,
};
use aes::Aes128;
use cbc::cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use reqwest::Client;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use url::Url;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

/// Hard cap on playlist lines to bound CPU/memory on adversarial or fuzz input.
const MAX_PLAYLIST_LINES: usize = 100_000;

/// Maximum key size fetched for AES-128 (must be exactly 16 bytes).
const AES128_KEY_BYTES: usize = 16;

/// Parsed HLS playlist (either a master playlist or a media playlist).
#[derive(Debug, Clone, PartialEq)]
pub enum HlsPlaylist {
    Master(HlsMasterPlaylist),
    Media(HlsMediaPlaylist),
}

/// Master playlist pointing to adaptive variant streams and alternate renditions.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsMasterPlaylist {
    pub version: Option<u32>,
    pub variants: Vec<HlsVariant>,
    pub renditions: Vec<HlsRendition>,
}

/// A variant stream declared by `#EXT-X-STREAM-INF`.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsVariant {
    pub uri: String,
    pub bandwidth_bps: u64,
    pub average_bandwidth_bps: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub codecs: Option<String>,
    pub audio_group: Option<String>,
    pub subtitles_group: Option<String>,
}

/// An alternate audio/subtitle/video rendition declared by `#EXT-X-MEDIA`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsRendition {
    pub media_type: HlsMediaType,
    pub group_id: String,
    pub name: String,
    pub language: Option<String>,
    pub is_default: bool,
    pub auto_select: bool,
    pub uri: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsMediaType {
    Audio,
    Video,
    Subtitles,
    ClosedCaptions,
}

/// Media playlist containing downloadable segments.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsMediaPlaylist {
    pub version: Option<u32>,
    pub target_duration_secs: f64,
    pub media_sequence: u64,
    pub is_endlist: bool,
    pub init_map: Option<HlsInitMap>,
    pub segments: Vec<HlsSegment>,
}

/// Initialization segment declared by `#EXT-X-MAP` (common in fMP4 HLS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsInitMap {
    pub uri: String,
    pub byte_range: Option<ByteRange>,
    pub key: Option<HlsKey>,
}

/// Encryption key metadata for HLS `AES-128` segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsKey {
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

/// A single media segment inside an [`HlsMediaPlaylist`].
#[derive(Debug, Clone, PartialEq)]
pub struct HlsSegment {
    pub sequence: u64,
    pub uri: String,
    pub duration_secs: f64,
    pub byte_range: Option<ByteRange>,
    pub key: Option<HlsKey>,
    pub title: Option<String>,
}

/// Parses an HLS `.m3u8` playlist (master or media), resolving relative URIs against `base_url`.
pub fn parse_m3u8(input: &str, base_url: &str) -> Result<HlsPlaylist, CoreError> {
    if input.len() > MAX_MANIFEST_BYTES {
        return Err(CoreError::InvalidRequest(
            "HLS playlist exceeds maximum allowed size".into(),
        ));
    }
    let base = validate_http_url(base_url)?;
    let trimmed = input.trim_start_matches('\u{feff}');
    let mut lines = trimmed.lines();
    let Some(first_line) = lines.find(|l| !l.trim().is_empty()) else {
        return Err(CoreError::InvalidRequest("empty HLS playlist".into()));
    };
    if first_line.trim() != "#EXTM3U" {
        return Err(CoreError::InvalidRequest(
            "missing #EXTM3U header in HLS playlist".into(),
        ));
    }

    let mut version: Option<u32> = None;
    let mut target_duration: f64 = 0.0;
    let mut media_sequence: u64 = 0;
    let mut is_endlist = false;
    let mut is_master = false;

    let mut variants = Vec::new();
    let mut renditions = Vec::new();
    let mut segments = Vec::new();
    let mut init_map: Option<HlsInitMap> = None;

    let mut pending_stream_inf: Option<Vec<(String, String)>> = None;
    let mut pending_extinf: Option<(f64, Option<String>)> = None;
    let mut pending_byte_range_raw: Option<String> = None;
    // RFC 8216 §4.3.2.2: omitted BYTERANGE offset continues only from the immediately
    // preceding segment if it targeted the exact same resource URI.
    let mut prev_byte_range: Option<(String, u64)> = None;
    let mut current_key: Option<HlsKey> = None;
    let mut next_sequence: u64 = 0;
    let mut sequence_initialized = false;

    for (line_idx, raw_line) in lines.enumerate() {
        if line_idx >= MAX_PLAYLIST_LINES {
            return Err(CoreError::InvalidRequest(
                "HLS playlist has too many lines".into(),
            ));
        }
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-VERSION:") {
            version = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            target_duration = rest.trim().parse::<f64>().unwrap_or(0.0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            if let Ok(seq) = rest.trim().parse::<u64>() {
                media_sequence = seq;
                if !sequence_initialized {
                    next_sequence = seq;
                    sequence_initialized = true;
                }
            }
        } else if line == "#EXT-X-ENDLIST" {
            is_endlist = true;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            let attrs = parse_attr_list(rest);
            let _ = parse_key_tag(&attrs, &base)?;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_attr_list(rest);
            current_key = parse_key_tag(&attrs, &base)?;
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_attr_list(rest);
            if let Some(uri_raw) = attr_get(&attrs, "URI") {
                let uri = resolve_http_ref(&base, uri_raw)?;
                let byte_range =
                    attr_get(&attrs, "BYTERANGE").and_then(|br| parse_byte_range(br, None));
                init_map = Some(HlsInitMap {
                    uri,
                    byte_range,
                    key: current_key.clone(),
                });
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            is_master = true;
            let attrs = parse_attr_list(rest);
            if let Some(rendition) = parse_rendition(&attrs, &base)? {
                renditions.push(rendition);
            }
        } else if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            is_master = true;
            pending_stream_inf = Some(parse_attr_list(rest));
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let (dur_str, title) = match rest.split_once(',') {
                Some((d, t)) => {
                    let t = t.trim();
                    (
                        d.trim(),
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_string())
                        },
                    )
                }
                None => (rest.trim(), None),
            };
            let duration_secs = dur_str.parse::<f64>().unwrap_or(0.0).max(0.0);
            pending_extinf = Some((duration_secs, title));
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_byte_range_raw = Some(rest.trim().to_string());
        } else if line.starts_with('#') {
            // Ignore unknown/informational comments and tags per RFC 8216 §6.3.1.
            continue;
        } else if let Some(attrs) = pending_stream_inf.take() {
            let uri = resolve_http_ref(&base, line)?;
            let bandwidth_bps = attr_get(&attrs, "BANDWIDTH")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let average_bandwidth_bps =
                attr_get(&attrs, "AVERAGE-BANDWIDTH").and_then(|s| s.parse::<u64>().ok());
            let (width, height) = attr_get(&attrs, "RESOLUTION")
                .and_then(parse_resolution)
                .map_or((None, None), |(w, h)| (Some(w), Some(h)));
            let frame_rate = attr_get(&attrs, "FRAME-RATE").and_then(|s| s.parse::<f64>().ok());
            let codecs = attr_get(&attrs, "CODECS").map(str::to_string);
            let audio_group = attr_get(&attrs, "AUDIO").map(str::to_string);
            let subtitles_group = attr_get(&attrs, "SUBTITLES").map(str::to_string);
            variants.push(HlsVariant {
                uri,
                bandwidth_bps,
                average_bandwidth_bps,
                width,
                height,
                frame_rate,
                codecs,
                audio_group,
                subtitles_group,
            });
        } else if let Some((duration_secs, title)) = pending_extinf.take() {
            let uri = resolve_http_ref(&base, line)?;
            let byte_range = match pending_byte_range_raw.take() {
                Some(raw) => {
                    let prior = prev_byte_range
                        .as_ref()
                        .filter(|(prev_uri, _)| prev_uri == &uri)
                        .map(|(_, end)| *end);
                    let br = parse_byte_range(&raw, prior).ok_or_else(|| {
                        CoreError::InvalidRequest(
                            "invalid or ambiguous #EXT-X-BYTERANGE offset".into(),
                        )
                    })?;
                    let end = br.offset.checked_add(br.length).ok_or_else(|| {
                        CoreError::InvalidRequest("#EXT-X-BYTERANGE overflows u64".into())
                    })?;
                    prev_byte_range = Some((uri.clone(), end));
                    Some(br)
                }
                None => {
                    prev_byte_range = None;
                    None
                }
            };
            segments.push(HlsSegment {
                sequence: next_sequence,
                uri,
                duration_secs,
                byte_range,
                key: current_key.clone(),
                title,
            });
            next_sequence = next_sequence.saturating_add(1);
        }
    }

    if is_master {
        if variants.is_empty() && renditions.is_empty() {
            return Err(CoreError::InvalidRequest(
                "HLS master playlist has no variants or renditions".into(),
            ));
        }
        Ok(HlsPlaylist::Master(HlsMasterPlaylist {
            version,
            variants,
            renditions,
        }))
    } else {
        Ok(HlsPlaylist::Media(HlsMediaPlaylist {
            version,
            target_duration_secs: target_duration,
            media_sequence,
            is_endlist,
            init_map,
            segments,
        }))
    }
}

/// Converts a parsed master playlist into a unified [`MediaInfo`] summary.
pub fn master_to_media_info(source_url: &str, master: &HlsMasterPlaylist) -> MediaInfo {
    let video_tracks = master
        .variants
        .iter()
        .enumerate()
        .map(|(i, v)| MediaTrack {
            id: format!("hls-v{i}"),
            kind: MediaStreamKind::Video,
            label: v.height.map(|h| format!("{h}p")),
            language: None,
            mime_type: None,
            codecs: v.codecs.clone(),
            bandwidth_bps: Some(v.average_bandwidth_bps.unwrap_or(v.bandwidth_bps)),
            width: v.width,
            height: v.height,
            frame_rate: v.frame_rate,
            url: v.uri.clone(),
            headers: std::collections::BTreeMap::new(),
            is_default: i == 0,
            encrypted: false,
        })
        .collect();

    let mut audio_tracks = Vec::new();
    let mut subtitles = Vec::new();
    for (i, r) in master.renditions.iter().enumerate() {
        match r.media_type {
            HlsMediaType::Audio => {
                if let Some(uri) = &r.uri {
                    audio_tracks.push(MediaTrack {
                        id: format!("hls-a{i}"),
                        kind: MediaStreamKind::Audio,
                        label: Some(r.name.clone()),
                        language: r.language.clone(),
                        mime_type: None,
                        codecs: None,
                        bandwidth_bps: None,
                        width: None,
                        height: None,
                        frame_rate: None,
                        url: uri.clone(),
                        headers: std::collections::BTreeMap::new(),
                        is_default: r.is_default,
                        encrypted: false,
                    });
                }
            }
            HlsMediaType::Subtitles => {
                if let Some(uri) = &r.uri {
                    subtitles.push(SubtitleTrack {
                        language: r.language.clone().unwrap_or_else(|| "und".into()),
                        label: Some(r.name.clone()),
                        format: Some("webvtt".into()),
                        url: uri.clone(),
                        is_auto_generated: false,
                    });
                }
            }
            HlsMediaType::Video | HlsMediaType::ClosedCaptions => {}
        }
    }

    MediaInfo {
        source_url: source_url.to_string(),
        title: None,
        uploader: None,
        duration_ms: None,
        thumbnail_url: None,
        protocol: MediaProtocol::Hls,
        is_live: false,
        video_tracks,
        audio_tracks,
        subtitles,
        chapters: Vec::new(),
    }
}

/// Selects the best variant from an [`HlsMasterPlaylist`] matching `selector`.
pub fn select_variant<'a>(
    master: &'a HlsMasterPlaylist,
    selector: &QualitySelector,
) -> Option<&'a HlsVariant> {
    if master.variants.is_empty() {
        return None;
    }
    match selector {
        QualitySelector::Best => master
            .variants
            .iter()
            .max_by_key(|v| (v.height.unwrap_or(0), v.bandwidth_bps)),
        QualitySelector::MaxHeight { height } => master
            .variants
            .iter()
            .filter(|v| v.height.is_some_and(|h| h <= *height))
            .max_by_key(|v| (v.height.unwrap_or(0), v.bandwidth_bps))
            .or_else(|| {
                master
                    .variants
                    .iter()
                    .min_by_key(|v| (v.height.unwrap_or(u32::MAX), v.bandwidth_bps))
            }),
        QualitySelector::AudioOnly => master.variants.iter().min_by_key(|v| v.bandwidth_bps),
        QualitySelector::FormatId { id } => id
            .strip_prefix("hls-v")
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|idx| master.variants.get(idx)),
    }
}

/// Derives the RFC 8216 §5.2 default 128-bit IV from the segment media sequence number.
pub fn sequence_iv(media_sequence: u64) -> [u8; 16] {
    let b = media_sequence.to_be_bytes();
    [
        0, 0, 0, 0, 0, 0, 0, 0, b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]
}

/// Decrypts an HLS `AES-128` segment payload with AES-128-CBC and PKCS#7 unpadding.
pub fn decrypt_aes_128_cbc(
    key: &[u8; 16],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<Vec<u8>, CoreError> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err(CoreError::InvalidRequest(
            "HLS AES-128 ciphertext length must be a non-zero multiple of 16 bytes".into(),
        ));
    }
    let mut buf = ciphertext.to_vec();
    let decryptor = Aes128CbcDec::new(key.into(), iv.into());
    let plain = decryptor.decrypt_padded::<Pkcs7>(&mut buf).map_err(|_| {
        CoreError::InvalidRequest("HLS AES-128-CBC decryption/padding failed".into())
    })?;
    Ok(plain.to_vec())
}

/// Downloads an HLS media playlist (including optional `#EXT-X-MAP` init segment and
/// AES-128-CBC decryption) concurrently with per-segment caching for resume.
///
/// `credential_origin` should be the parsed URL of the manifest so cookies/`Referer`/custom
/// headers are never leaked to cross-origin segments or keys referenced directly in the playlist.
#[allow(clippy::too_many_arguments)]
pub async fn download_hls_playlist<P>(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    playlist: &HlsMediaPlaylist,
    work_dir: &Path,
    dest_path: &Path,
    credential_origin: Option<&Url>,
    on_progress: Option<Arc<P>>,
) -> Result<u64, CoreError>
where
    P: Fn(SegmentDownloadProgress) + Send + Sync + 'static,
{
    let mut fetch_segments = Vec::with_capacity(playlist.segments.len() + 1);
    let mut key_specs: Vec<Option<(HlsKey, u64)>> = Vec::with_capacity(playlist.segments.len() + 1);

    if let Some(map) = &playlist.init_map {
        fetch_segments.push(FetchSegment {
            index: 0,
            url: map.uri.clone(),
            range: map.byte_range,
        });
        key_specs.push(map.key.clone().map(|k| (k, playlist.media_sequence)));
    }
    for seg in &playlist.segments {
        let index = fetch_segments.len();
        fetch_segments.push(FetchSegment {
            index,
            url: seg.uri.clone(),
            range: seg.byte_range,
        });
        key_specs.push(seg.key.clone().map(|k| (k, seg.sequence)));
    }

    let mut key_fp = String::from("hls\0");
    for ks in &key_specs {
        if let Some((k, seq)) = ks {
            key_fp.push_str(&k.uri);
            key_fp.push(':');
            if let Some(iv) = k.iv {
                for b in iv {
                    key_fp.push_str(&format!("{b:02x}"));
                }
            } else {
                key_fp.push_str(&seq.to_string());
            }
        }
        key_fp.push('|');
    }
    let fingerprint = compute_segment_fingerprint(&fetch_segments, &key_fp);

    let key_cache: Arc<Mutex<HashMap<String, [u8; 16]>>> = Arc::new(Mutex::new(HashMap::new()));
    let key_specs = Arc::new(key_specs);
    let client_for_keys = client.clone();
    let cfg_for_keys = cfg.clone();
    let origin_for_keys = credential_origin.cloned();

    let transform = Arc::new(move |idx: usize, data: Vec<u8>| {
        let key_cache = key_cache.clone();
        let key_specs = key_specs.clone();
        let client = client_for_keys.clone();
        let cfg = cfg_for_keys.clone();
        let origin = origin_for_keys.clone();
        async move {
            let Some(Some((key_meta, seq))) = key_specs.get(idx).cloned() else {
                return Ok(data);
            };
            let key_bytes = {
                let mut cache = key_cache.lock().await;
                if let Some(k) = cache.get(&key_meta.uri) {
                    *k
                } else {
                    let (fetched, _) =
                        fetch_bytes(&client, &cfg, &key_meta.uri, None, 1024, origin.as_ref())
                            .await?;
                    let arr: [u8; AES128_KEY_BYTES] =
                        fetched.as_slice().try_into().map_err(|_| {
                            CoreError::InvalidRequest(format!(
                                "HLS AES-128 key must be 16 bytes, got {}",
                                fetched.len()
                            ))
                        })?;
                    cache.insert(key_meta.uri.clone(), arr);
                    arr
                }
            };
            let iv = key_meta.iv.unwrap_or_else(|| sequence_iv(seq));
            decrypt_aes_128_cbc(&key_bytes, &iv, &data)
        }
    });

    download_and_assemble_segments(
        client,
        cfg,
        fetch_segments,
        work_dir,
        dest_path,
        credential_origin,
        &fingerprint,
        transform,
        on_progress,
    )
    .await
}

fn parse_key_tag(attrs: &[(String, String)], base: &Url) -> Result<Option<HlsKey>, CoreError> {
    let method = attr_get(attrs, "METHOD")
        .unwrap_or("NONE")
        .to_ascii_uppercase();
    if method == "NONE" {
        return Ok(None);
    }
    if let Some(key_format) = attr_get(attrs, "KEYFORMAT")
        && !key_format.eq_ignore_ascii_case("identity")
    {
        return Err(CoreError::DrmUnsupported(format!(
            "HLS KEYFORMAT '{key_format}' is not supported (only identity AES-128)"
        )));
    }
    if method != "AES-128" {
        return Err(CoreError::DrmUnsupported(format!(
            "HLS encryption method '{method}' is not supported (only standard AES-128-CBC)"
        )));
    }
    let uri_raw = attr_get(attrs, "URI")
        .ok_or_else(|| CoreError::InvalidRequest("HLS #EXT-X-KEY AES-128 missing URI".into()))?;
    if is_drm_key_system(uri_raw) {
        return Err(CoreError::DrmUnsupported(
            "HLS DRM key URI is not supported".into(),
        ));
    }
    let uri = resolve_http_ref(base, uri_raw)?;
    let iv = match attr_get(attrs, "IV") {
        Some(raw) => Some(parse_hex_iv(raw)?),
        None => None,
    };
    Ok(Some(HlsKey { uri, iv }))
}

fn parse_rendition(
    attrs: &[(String, String)],
    base: &Url,
) -> Result<Option<HlsRendition>, CoreError> {
    let media_type = match attr_get(attrs, "TYPE") {
        Some("AUDIO") => HlsMediaType::Audio,
        Some("VIDEO") => HlsMediaType::Video,
        Some("SUBTITLES") => HlsMediaType::Subtitles,
        Some("CLOSED-CAPTIONS") => HlsMediaType::ClosedCaptions,
        _ => return Ok(None),
    };
    let Some(group_id) = attr_get(attrs, "GROUP-ID").map(str::to_string) else {
        return Ok(None);
    };
    let name = attr_get(attrs, "NAME").unwrap_or("default").to_string();
    let language = attr_get(attrs, "LANGUAGE").map(str::to_string);
    let is_default = attr_get(attrs, "DEFAULT").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
    let auto_select = attr_get(attrs, "AUTOSELECT").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
    let uri = match attr_get(attrs, "URI") {
        Some(raw) => Some(resolve_http_ref(base, raw)?),
        None => None,
    };
    Ok(Some(HlsRendition {
        media_type,
        group_id,
        name,
        language,
        is_default,
        auto_select,
        uri,
    }))
}

fn parse_hex_iv(raw: &str) -> Result<[u8; 16], CoreError> {
    let hex = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim());
    if hex.is_empty() || hex.len() > 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(CoreError::InvalidRequest("invalid HLS AES-128 IV".into()));
    }
    let padded = format!("{hex:0>32}");
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        let pair = &padded[i * 2..i * 2 + 2];
        *slot = u8::from_str_radix(pair, 16)
            .map_err(|_| CoreError::InvalidRequest("invalid HLS AES-128 IV".into()))?;
    }
    Ok(out)
}

fn parse_byte_range(raw: &str, prev_end: Option<u64>) -> Option<ByteRange> {
    let (len_str, off_str) = match raw.split_once('@') {
        Some((l, o)) => (l.trim(), Some(o.trim())),
        None => (raw.trim(), None),
    };
    let length = len_str.parse::<u64>().ok()?;
    let offset = match off_str {
        Some(o) => o.parse::<u64>().ok()?,
        None => prev_end?,
    };
    Some(ByteRange { offset, length })
}

fn parse_resolution(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.split_once(['x', 'X'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

fn attr_get<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

/// Parses an RFC 8216 attribute list (`KEY=VALUE,KEY2="quoted,value"`), panic-free on arbitrary input.
fn parse_attr_list(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        let Some(eq_idx) = rest.find('=') else {
            break;
        };
        let key = rest[..eq_idx].trim().to_ascii_uppercase();
        rest = rest[eq_idx + 1..].trim_start();
        if key.is_empty() {
            break;
        }
        let value = if let Some(after_open) = rest.strip_prefix('"') {
            if let Some(close_idx) = after_open.find('"') {
                let val = &after_open[..close_idx];
                rest = after_open[close_idx + 1..].trim_start();
                if let Some(after_comma) = rest.strip_prefix(',') {
                    rest = after_comma.trim_start();
                }
                val.to_string()
            } else {
                // Unterminated quote: take the rest without panicking.
                let val = after_open.to_string();
                rest = "";
                val
            }
        } else if let Some(comma_idx) = rest.find(',') {
            let val = rest[..comma_idx].trim().to_string();
            rest = rest[comma_idx + 1..].trim_start();
            val
        } else {
            let val = rest.trim().to_string();
            rest = "";
            val
        };
        out.push((key, value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cbc::cipher::BlockModeEncrypt;

    #[test]
    fn parses_master_playlist_and_selects_variant() {
        let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:4
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aac\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"audio/en.m3u8\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English CC\",LANGUAGE=\"en\",URI=\"subs/en.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aac\"
360p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2800000,AVERAGE-BANDWIDTH=2400000,RESOLUTION=1280x720,FRAME-RATE=30.000,CODECS=\"avc1.64001f,mp4a.40.2\",AUDIO=\"aac\"
720p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5500000,RESOLUTION=1920x1080,AUDIO=\"aac\"
1080p/index.m3u8
";
        let parsed = parse_m3u8(m3u8, "https://cdn.example.com/live/master.m3u8").unwrap();
        let HlsPlaylist::Master(master) = parsed else {
            panic!("expected master playlist");
        };
        assert_eq!(master.variants.len(), 3);
        assert_eq!(master.renditions.len(), 2);
        assert_eq!(
            select_variant(&master, &QualitySelector::Best)
                .unwrap()
                .height,
            Some(1080)
        );
        assert_eq!(
            select_variant(&master, &QualitySelector::MaxHeight { height: 720 })
                .unwrap()
                .uri,
            "https://cdn.example.com/live/720p/index.m3u8"
        );
        let info = master_to_media_info("https://cdn.example.com/live/master.m3u8", &master);
        assert_eq!(info.video_tracks.len(), 3);
        assert_eq!(info.audio_tracks.len(), 1);
        assert_eq!(info.subtitles.len(), 1);
    }

    #[test]
    fn parses_media_playlist_with_map_byterange_and_aes128() {
        let m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\",IV=0x0000000000000000000000000000000A
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXTINF:6.000,Intro
#EXT-X-BYTERANGE:1000@720
media.mp4
#EXTINF:5.500,
#EXT-X-BYTERANGE:2000
media.mp4
#EXT-X-ENDLIST
";
        let parsed = parse_m3u8(m3u8, "https://cdn.example.com/vod/list.m3u8").unwrap();
        let HlsPlaylist::Media(media) = parsed else {
            panic!("expected media playlist");
        };
        assert!(media.is_endlist);
        assert_eq!(media.media_sequence, 10);
        let map = media.init_map.unwrap();
        assert_eq!(map.uri, "https://cdn.example.com/vod/init.mp4");
        assert_eq!(
            map.byte_range,
            Some(ByteRange {
                offset: 0,
                length: 720
            })
        );
        assert_eq!(media.segments.len(), 2);
        assert_eq!(media.segments[0].sequence, 10);
        assert_eq!(
            media.segments[0].byte_range,
            Some(ByteRange {
                offset: 720,
                length: 1000
            })
        );
        assert_eq!(
            media.segments[1].byte_range,
            Some(ByteRange {
                offset: 1720,
                length: 2000
            })
        );
        assert_eq!(
            media.segments[0].key.as_ref().unwrap().iv,
            Some(sequence_iv(10))
        );
    }

    #[test]
    fn rejects_interleaved_omitted_byterange_offset_and_allows_consecutive() {
        let valid = "\
#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:6
#EXTINF:5.0,
#EXT-X-BYTERANGE:100@0
a.ts
#EXTINF:5.0,
#EXT-X-BYTERANGE:40
a.ts
#EXTINF:5.0,
#EXT-X-BYTERANGE:50@10
b.ts
#EXT-X-ENDLIST
";
        let HlsPlaylist::Media(media) = parse_m3u8(valid, "https://example.com/list.m3u8").unwrap()
        else {
            panic!("expected media playlist");
        };
        assert_eq!(media.segments.len(), 3);
        assert_eq!(media.segments[0].byte_range.unwrap().offset, 0);
        assert_eq!(media.segments[1].byte_range.unwrap().offset, 100);
        assert_eq!(media.segments[2].byte_range.unwrap().offset, 10);

        let interleaved = "\
#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:6
#EXTINF:5.0,
#EXT-X-BYTERANGE:100@0
a.ts
#EXTINF:5.0,
#EXT-X-BYTERANGE:50@10
b.ts
#EXTINF:5.0,
#EXT-X-BYTERANGE:40
a.ts
#EXT-X-ENDLIST
";
        assert!(parse_m3u8(interleaved, "https://example.com/list.m3u8").is_err());
    }

    #[test]
    fn rejects_drm_hls_methods_and_keyformats() {
        let sample_aes = "\
#EXTM3U
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://fairplay.example.com/key\",KEYFORMAT=\"com.apple.streamingkeydelivery\"
#EXTINF:6.0,
seg0.ts
";
        let err = parse_m3u8(sample_aes, "https://example.com/drm.m3u8").unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::DrmUnsupported);

        let widevine = "\
#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"https://example.com/k\",KEYFORMAT=\"urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed\"
#EXTINF:6.0,
seg0.ts
";
        let err2 = parse_m3u8(widevine, "https://example.com/drm2.m3u8").unwrap_err();
        assert_eq!(err2.code(), crate::error::ErrorCode::DrmUnsupported);

        let unknown_fmt = "\
#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"https://example.com/k\",KEYFORMAT=\"com.vendor.custom-drm\"
#EXTINF:6.0,
seg0.ts
";
        let err3 = parse_m3u8(unknown_fmt, "https://example.com/drm3.m3u8").unwrap_err();
        assert_eq!(err3.code(), crate::error::ErrorCode::DrmUnsupported);
    }

    #[test]
    fn aes_128_cbc_roundtrip() {
        type Aes128CbcEnc = cbc::Encryptor<Aes128>;
        let mut key = [0u8; 16];
        getrandom::fill(&mut key).expect("generate random test key");
        let iv = sequence_iv(42);
        let plaintext = b"hello afflux hls segment payload!!";
        let mut buf = vec![0u8; plaintext.len() + 16];
        buf[..plaintext.len()].copy_from_slice(plaintext);
        let ct = Aes128CbcEnc::new((&key).into(), (&iv).into())
            .encrypt_padded::<Pkcs7>(&mut buf, plaintext.len())
            .unwrap();
        let decrypted = decrypt_aes_128_cbc(&key, &iv, ct).unwrap();
        assert_eq!(decrypted, plaintext);
    }
}
