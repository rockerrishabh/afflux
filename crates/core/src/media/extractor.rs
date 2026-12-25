//! Sidecar media extractor trait (`yt-dlp` + `yt-dlp-ejs` + QuickJS + trimmed `ffmpeg`),
//! SHA-256 integrity verification, and shell-free argv builders.
//!
//! Policy invariants:
//! - **`yt-dlp` and `yt-dlp-ejs` MUST be updated together as a matched pair.**
//! - **SHA-256 verified** before invoking any desktop-managed sidecar binary or script.
//! - **No shell execution**: arguments are constructed as explicit `Vec<String>` argv lists with
//!   `--` separating options from untrusted URLs/paths.
//! - **No DRM circumvention**: streams carrying DRM indicators are rejected with
//!   [`CoreError::DrmUnsupported`].

use crate::checksum::file_sha256_hex;
use crate::error::CoreError;
use crate::media::{
    Chapter, MediaInfo, MediaProtocol, MediaStreamKind, MediaTrack, PlaylistInfo, PlaylistItem,
    QualitySelector, SubtitleTrack, validate_http_url,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use url::Url;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Options controlling media metadata extraction.
#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    pub quality: QualitySelector,
    pub include_subtitles: bool,
    pub subtitle_languages: Vec<String>,
    pub include_thumbnail: bool,
    pub include_chapters: bool,
    pub headers: BTreeMap<String, String>,
    pub cookies: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
}

/// Pluggable metadata extractor backend (implemented by sidecar `yt-dlp`, tests, etc.).
pub trait Extractor: Send + Sync {
    fn name(&self) -> &str;
    fn can_handle(&self, url: &str) -> bool;
    fn extract<'a>(
        &'a self,
        url: &'a str,
        opts: &'a ExtractOptions,
    ) -> BoxFuture<'a, Result<MediaInfo, CoreError>>;
    fn extract_playlist<'a>(
        &'a self,
        url: &'a str,
        opts: &'a ExtractOptions,
    ) -> BoxFuture<'a, Result<PlaylistInfo, CoreError>>;
}

/// Managed external sidecar binaries/scripts used for site extraction and muxing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarKind {
    YtDlp,
    YtDlpEjs,
    QuickJs,
    Ffmpeg,
}

/// Pinned version, relative path, and SHA-256 digest for one sidecar artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarEntry {
    pub kind: SidecarKind,
    pub version: String,
    /// Relative path inside the sidecar root directory (must not contain `..` or be absolute).
    pub rel_path: String,
    /// Lowercase or uppercase 64-character hex SHA-256 digest.
    pub sha256_hex: String,
}

/// Manifest pinning the matched sidecar bundle distributed/managed on desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarManifest {
    pub bundle_version: String,
    /// Shared release tag binding `yt-dlp` and `yt-dlp-ejs` so they update together.
    pub yt_dlp_pair_tag: String,
    pub entries: Vec<SidecarEntry>,
}

impl SidecarManifest {
    /// Verifies that the manifest contains valid SHA-256 digests, safe relative paths,
    /// and a matched `yt-dlp` + `yt-dlp-ejs` pair.
    pub fn validate(&self) -> Result<(), CoreError> {
        let mut seen = std::collections::BTreeSet::new();
        let mut yt_dlp: Option<&SidecarEntry> = None;
        let mut yt_dlp_ejs: Option<&SidecarEntry> = None;
        for entry in &self.entries {
            if !seen.insert(entry.kind) {
                return Err(CoreError::InvalidRequest(format!(
                    "duplicate sidecar entry for {:?}",
                    entry.kind
                )));
            }
            if !is_safe_rel_path(&entry.rel_path) {
                return Err(CoreError::InvalidRequest(format!(
                    "unsafe sidecar relative path for {:?}",
                    entry.kind
                )));
            }
            if !is_valid_sha256_hex(&entry.sha256_hex) {
                return Err(CoreError::InvalidRequest(format!(
                    "invalid SHA-256 digest for {:?}",
                    entry.kind
                )));
            }
            match entry.kind {
                SidecarKind::YtDlp => yt_dlp = Some(entry),
                SidecarKind::YtDlpEjs => yt_dlp_ejs = Some(entry),
                SidecarKind::QuickJs | SidecarKind::Ffmpeg => {}
            }
        }
        match (yt_dlp, yt_dlp_ejs) {
            (Some(bin), Some(ejs)) => {
                if bin.version != ejs.version && self.yt_dlp_pair_tag.trim().is_empty() {
                    return Err(CoreError::InvalidRequest(
                        "yt-dlp and yt-dlp-ejs must be paired with matching versions or pair tag"
                            .into(),
                    ));
                }
            }
            (Some(_), None) | (None, Some(_)) => {
                return Err(CoreError::InvalidRequest(
                    "yt-dlp and yt-dlp-ejs must always be installed and updated together".into(),
                ));
            }
            (None, None) => {}
        }
        Ok(())
    }

    pub fn entry(&self, kind: SidecarKind) -> Option<&SidecarEntry> {
        self.entries.iter().find(|e| e.kind == kind)
    }
}

/// Locates and SHA-256-verifies managed desktop sidecars before execution.
#[derive(Debug, Clone)]
pub struct SidecarManager {
    root_dir: PathBuf,
    manifest: SidecarManifest,
}

impl SidecarManager {
    pub fn new(root_dir: PathBuf, manifest: SidecarManifest) -> Result<Self, CoreError> {
        manifest.validate()?;
        Ok(Self { root_dir, manifest })
    }

    /// Resolves `kind` on disk and verifies its SHA-256 digest matches the manifest.
    pub fn resolve_verified(&self, kind: SidecarKind) -> Result<PathBuf, CoreError> {
        let entry = self.manifest.entry(kind).ok_or_else(|| {
            CoreError::ExtractorUnavailable(format!("sidecar {kind:?} is not in manifest"))
        })?;
        let full_path = self.root_dir.join(&entry.rel_path);
        if !full_path.is_file() {
            return Err(CoreError::ExtractorUnavailable(format!(
                "sidecar {kind:?} not found on disk"
            )));
        }
        let actual = file_sha256_hex(&full_path)?;
        if !actual.eq_ignore_ascii_case(&entry.sha256_hex) {
            return Err(CoreError::ChecksumMismatch {
                expected: entry.sha256_hex.to_ascii_lowercase(),
                actual: actual.to_ascii_lowercase(),
            });
        }
        Ok(full_path)
    }
}

/// Builds a shell-free argv list for `yt-dlp --dump-single-json` metadata extraction.
pub fn build_yt_dlp_info_args(
    url: &str,
    opts: &ExtractOptions,
    quickjs_path: Option<&Path>,
    playlist: bool,
) -> Result<Vec<String>, CoreError> {
    let validated = validate_http_url(url)?;
    let mut args = vec![
        "--ignore-config".to_string(),
        "--dump-single-json".to_string(),
        "--no-warnings".to_string(),
        "--no-exec".to_string(),
        "--skip-download".to_string(),
    ];
    if playlist {
        args.push("--flat-playlist".to_string());
    } else {
        args.push("--no-playlist".to_string());
    }
    if let Some(qjs) = quickjs_path {
        let qjs_str = qjs.to_string_lossy();
        args.push("--js-runtimes".to_string());
        args.push(format!("quickjs:{qjs_str}"));
    }
    if let Some(ref_val) = &opts.referer {
        args.push("--referer".to_string());
        args.push(ref_val.clone());
    }
    if let Some(ua) = &opts.user_agent {
        args.push("--user-agent".to_string());
        args.push(ua.clone());
    }
    for (k, v) in &opts.headers {
        if k.contains(['\r', '\n', ':']) || v.contains(['\r', '\n']) {
            return Err(CoreError::InvalidRequest(
                "invalid header characters".into(),
            ));
        }
        args.push("--add-header".to_string());
        args.push(format!("{k}:{v}"));
    }
    // Always terminate options before the untrusted URL.
    args.push("--".to_string());
    args.push(validated.into());
    Ok(args)
}

/// Request describing a local `ffmpeg` stream-copy mux operation.
#[derive(Debug, Clone)]
pub struct MuxRequest {
    pub video_path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub subtitles: Vec<(PathBuf, Option<String>)>,
    pub thumbnail_path: Option<PathBuf>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub output_path: PathBuf,
    pub overwrite: bool,
    pub audio_only: bool,
}

/// Builds a shell-free argv list for `ffmpeg` stream-copy muxing (no re-encoding).
pub fn build_ffmpeg_mux_args(req: &MuxRequest) -> Result<Vec<String>, CoreError> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        if req.overwrite { "-y" } else { "-n" }.to_string(),
        "-i".to_string(),
        safe_ffmpeg_path(&req.video_path)?,
    ];
    let mut input_count: usize = 1;
    let audio_idx = if let Some(audio) = &req.audio_path {
        args.push("-i".to_string());
        args.push(safe_ffmpeg_path(audio)?);
        let idx = input_count;
        input_count += 1;
        Some(idx)
    } else {
        None
    };

    let mut sub_indices = Vec::new();
    for (sub_path, lang) in &req.subtitles {
        args.push("-i".to_string());
        args.push(safe_ffmpeg_path(sub_path)?);
        sub_indices.push((input_count, lang.clone()));
        input_count += 1;
    }

    let thumb_idx = if let Some(thumb) = &req.thumbnail_path {
        args.push("-i".to_string());
        args.push(safe_ffmpeg_path(thumb)?);
        let idx = input_count;
        Some(idx)
    } else {
        None
    };

    if req.audio_only {
        args.push("-map".to_string());
        args.push("0:a:0".to_string());
    } else {
        args.push("-map".to_string());
        args.push("0:v:0".to_string());
        if let Some(a) = audio_idx {
            args.push("-map".to_string());
            args.push(format!("{a}:a:0"));
        } else {
            args.push("-map".to_string());
            args.push("0:a?".to_string());
        }
    }
    for (i, (sub_i, lang)) in sub_indices.iter().enumerate() {
        args.push("-map".to_string());
        args.push(format!("{sub_i}:0"));
        if let Some(l) = lang {
            args.push(format!("-metadata:s:s:{i}"));
            args.push(format!("language={l}"));
        }
    }
    if let Some(t) = thumb_idx {
        args.push("-map".to_string());
        args.push(format!("{t}:0"));
        let disp_stream = if req.audio_only {
            "-disposition:v:0"
        } else {
            "-disposition:v:1"
        };
        args.push(disp_stream.to_string());
        args.push("attached_pic".to_string());
    }
    if let Some(title) = &req.title {
        args.push("-metadata".to_string());
        args.push(format!("title={title}"));
    }
    if let Some(artist) = &req.artist {
        args.push("-metadata".to_string());
        args.push(format!("artist={artist}"));
    }
    // Preserve chapters and stream metadata from the primary input by default.
    args.push("-map_metadata".to_string());
    args.push("0".to_string());
    args.push("-map_chapters".to_string());
    args.push("0".to_string());

    args.push("-c".to_string());
    args.push("copy".to_string());
    args.push(safe_ffmpeg_path(&req.output_path)?);
    Ok(args)
}

/// Default bounded live-stream recording duration (2 hours).
pub const DEFAULT_LIVE_MAX_SECS: u64 = 2 * 60 * 60;

/// Default bounded live-stream recording file-size cap (10 GiB).
pub const DEFAULT_LIVE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Request for a bounded, crash-safe live-stream recording into Matroska (`.mkv`).
#[derive(Debug, Clone)]
pub struct LiveRecordRequest {
    pub stream_url: String,
    pub audio_url: Option<String>,
    pub output_path: PathBuf,
    pub max_secs: u64,
    pub max_bytes: u64,
    pub overwrite: bool,
    pub headers: BTreeMap<String, String>,
    pub audio_headers: BTreeMap<String, String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    pub proxy_url: Option<String>,
}

fn push_ffmpeg_input_headers(
    args: &mut Vec<String>,
    headers: &BTreeMap<String, String>,
    referer: Option<&str>,
    user_agent: Option<&str>,
) {
    if let Some(ua) = user_agent
        && !ua.contains(['\r', '\n', '\0'])
    {
        args.push("-user_agent".to_string());
        args.push(ua.to_string());
    }
    let mut lines = Vec::new();
    let mut has_referer = false;
    for (k, v) in headers {
        let name = k.trim();
        let val = v.trim();
        if name.is_empty()
            || name.contains(['\r', '\n', '\0', ':'])
            || val.contains(['\r', '\n', '\0'])
        {
            continue;
        }
        if name.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        if name.eq_ignore_ascii_case("referer") {
            has_referer = true;
        }
        lines.push(format!("{name}: {val}\r\n"));
    }
    if !has_referer
        && let Some(rf) = referer
        && !rf.contains(['\r', '\n', '\0'])
    {
        lines.push(format!("Referer: {rf}\r\n"));
    }
    if !lines.is_empty() {
        args.push("-headers".to_string());
        args.push(lines.concat());
    }
}

/// Builds a shell-free argv list for bounded live-stream recording using `ffmpeg`.
/// Uses Matroska (`.mkv`) so stopping early or hitting a crash leaves a playable file.
///
/// NOTE: Any proxy credentials are intentionally NOT placed in argv — callers pass
/// `http_proxy`/`https_proxy` through the child environment instead.
pub fn build_ffmpeg_live_record_args(req: &LiveRecordRequest) -> Result<Vec<String>, CoreError> {
    let url = crate::media::validate_http_url(&req.stream_url)?;
    let audio_url = match &req.audio_url {
        Some(a) => Some(crate::media::validate_http_url(a)?),
        None => None,
    };
    let max_secs = req.max_secs.clamp(10, 24 * 60 * 60);
    let max_bytes = req.max_bytes.max(1024 * 1024);

    let mut args = vec![
        "-hide_banner".to_string(),
        if req.overwrite { "-y" } else { "-n" }.to_string(),
    ];
    push_ffmpeg_input_headers(
        &mut args,
        &req.headers,
        req.referer.as_deref(),
        req.user_agent.as_deref(),
    );
    args.push("-i".to_string());
    args.push(url.to_string());
    if let Some(a_url) = audio_url {
        push_ffmpeg_input_headers(
            &mut args,
            &req.audio_headers,
            req.referer.as_deref(),
            req.user_agent.as_deref(),
        );
        args.push("-i".to_string());
        args.push(a_url.to_string());
        args.push("-map".to_string());
        args.push("0:v:0".to_string());
        args.push("-map".to_string());
        args.push("1:a:0".to_string());
    }
    args.push("-c".to_string());
    args.push("copy".to_string());
    args.push("-t".to_string());
    args.push(max_secs.to_string());
    args.push("-fs".to_string());
    args.push(max_bytes.to_string());
    args.push("-f".to_string());
    args.push("matroska".to_string());
    args.push(safe_ffmpeg_path(&req.output_path)?);
    Ok(args)
}

/// Parses `yt-dlp --dump-single-json` output into [`MediaInfo`].
/// Explicitly rejects entries marked with DRM metadata.
pub fn parse_yt_dlp_json(raw_json: &str) -> Result<MediaInfo, CoreError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|e| CoreError::InvalidRequest(format!("invalid extractor JSON: {e}")))?;
    if is_json_drm(&val) {
        return Err(CoreError::DrmUnsupported(
            "extractor reported DRM-protected stream".into(),
        ));
    }
    let source_url = val
        .get("webpage_url")
        .or_else(|| val.get("original_url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = val.get("title").and_then(Value::as_str).map(str::to_string);
    let uploader = val
        .get("uploader")
        .or_else(|| val.get("channel"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let duration_ms = val
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| (d * 1000.0).round() as u64);
    let thumbnail_url = val
        .get("thumbnail")
        .and_then(Value::as_str)
        .map(str::to_string);
    let is_live = val.get("is_live").and_then(Value::as_bool).unwrap_or(false);

    let mut video_tracks = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut all_drm = false;
    let mut saw_format = false;

    if let Some(formats) = val.get("formats").and_then(Value::as_array) {
        for fmt in formats {
            saw_format = true;
            if is_json_drm(fmt) {
                all_drm = true;
                continue;
            }
            let Some(url) = fmt.get("url").and_then(Value::as_str) else {
                continue;
            };
            let vcodec = fmt.get("vcodec").and_then(Value::as_str).unwrap_or("none");
            let acodec = fmt.get("acodec").and_then(Value::as_str).unwrap_or("none");
            let has_video = vcodec != "none";
            let has_audio = acodec != "none";
            let kind = match (has_video, has_audio) {
                (true, true) => MediaStreamKind::Muxed,
                (true, false) => MediaStreamKind::Video,
                (false, true) => MediaStreamKind::Audio,
                (false, false) => continue,
            };
            let height = fmt
                .get("height")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let width = fmt
                .get("width")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
            let bandwidth_bps = fmt
                .get("tbr")
                .or_else(|| fmt.get("abr"))
                .or_else(|| fmt.get("vbr"))
                .and_then(Value::as_f64)
                .filter(|b| b.is_finite() && *b >= 0.0)
                .map(|kbps| (kbps * 1000.0).round() as u64);
            let track = MediaTrack {
                id: fmt
                    .get("format_id")
                    .and_then(Value::as_str)
                    .unwrap_or("0")
                    .to_string(),
                kind,
                label: fmt
                    .get("format_note")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| height.map(|h| format!("{h}p"))),
                language: fmt
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                mime_type: fmt
                    .get("ext")
                    .and_then(Value::as_str)
                    .map(|e| format!("ext/{e}")),
                codecs: Some(match (has_video, has_audio) {
                    (true, true) => format!("{vcodec},{acodec}"),
                    (true, false) => vcodec.to_string(),
                    _ => acodec.to_string(),
                }),
                bandwidth_bps,
                width,
                height,
                frame_rate: fmt.get("fps").and_then(Value::as_f64),
                url: url.to_string(),
                headers: fmt
                    .get("http_headers")
                    .and_then(Value::as_object)
                    .map(|obj| {
                        obj.iter()
                            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                            .collect()
                    })
                    .unwrap_or_default(),
                is_default: false,
                encrypted: false,
            };
            match kind {
                MediaStreamKind::Audio => audio_tracks.push(track),
                MediaStreamKind::Video | MediaStreamKind::Muxed => video_tracks.push(track),
                MediaStreamKind::Subtitle => {}
            }
        }
    }

    if saw_format && all_drm && video_tracks.is_empty() && audio_tracks.is_empty() {
        return Err(CoreError::DrmUnsupported(
            "all extracted formats are DRM-protected".into(),
        ));
    }

    let mut subtitles = Vec::new();
    for (field, auto_gen) in [("subtitles", false), ("automatic_captions", true)] {
        if let Some(map) = val.get(field).and_then(Value::as_object) {
            for (lang, entries) in map {
                if let Some(first) = entries.as_array().and_then(|a| a.first())
                    && let Some(sub_url) = first.get("url").and_then(Value::as_str)
                {
                    subtitles.push(SubtitleTrack {
                        language: lang.clone(),
                        label: first
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        format: first.get("ext").and_then(Value::as_str).map(str::to_string),
                        url: sub_url.to_string(),
                        is_auto_generated: auto_gen,
                    });
                }
            }
        }
    }

    let chapters = val
        .get("chapters")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let start = c.get("start_time").and_then(Value::as_f64)?;
                    let end = c.get("end_time").and_then(Value::as_f64);
                    Some(Chapter {
                        title: c
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or("Chapter")
                            .to_string(),
                        start_ms: (start.max(0.0) * 1000.0).round() as u64,
                        end_ms: end.map(|e| (e.max(0.0) * 1000.0).round() as u64),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(MediaInfo {
        source_url,
        title,
        uploader,
        duration_ms,
        thumbnail_url,
        protocol: MediaProtocol::Extractor,
        is_live,
        video_tracks,
        audio_tracks,
        subtitles,
        chapters,
    })
}

/// Parses `yt-dlp --flat-playlist --dump-single-json` output into [`PlaylistInfo`].
pub fn parse_yt_dlp_playlist_json(raw_json: &str) -> Result<PlaylistInfo, CoreError> {
    let val: Value = serde_json::from_str(raw_json)
        .map_err(|e| CoreError::InvalidRequest(format!("invalid playlist JSON: {e}")))?;
    let source_url = val
        .get("webpage_url")
        .or_else(|| val.get("original_url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = val.get("title").and_then(Value::as_str).map(str::to_string);
    let items = val
        .get("entries")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    let raw_url = e
                        .get("webpage_url")
                        .or_else(|| e.get("url"))
                        .and_then(Value::as_str)?;
                    let validated = validate_http_url(raw_url).ok()?;
                    Some(PlaylistItem {
                        index: i as u32,
                        id: e
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        title: e.get("title").and_then(Value::as_str).map(str::to_string),
                        url: validated.into(),
                        duration_ms: e
                            .get("duration")
                            .and_then(Value::as_f64)
                            .filter(|d| d.is_finite() && *d >= 0.0)
                            .map(|d| (d * 1000.0).round() as u64),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(PlaylistInfo {
        source_url,
        title,
        items,
    })
}

/// Returns true for canonical YouTube video, shorts, music, or playlist URLs.
pub fn is_youtube_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = url.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtu.be"
    )
}

fn is_json_drm(val: &Value) -> bool {
    match val.get("has_drm") {
        Some(Value::Bool(true)) => return true,
        Some(Value::String(s)) if !s.is_empty() && !s.eq_ignore_ascii_case("false") => return true,
        _ => {}
    }
    if let Some(drm) = val.get("drm") {
        match drm {
            Value::Bool(true) => return true,
            Value::String(s) if !s.is_empty() && !s.eq_ignore_ascii_case("none") => return true,
            _ => {}
        }
    }
    false
}

fn is_safe_rel_path(rel: &str) -> bool {
    if rel.trim().is_empty() {
        return false;
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    p.components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn is_valid_sha256_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Forces ffmpeg's `file:` protocol so filenames like `concat:a|b`, `pipe:1`, `http://...`,
/// or leading `-` can never be parsed as CLI flags or remote/special protocols.
fn safe_ffmpeg_path(path: &Path) -> Result<String, CoreError> {
    let s = path.to_string_lossy();
    if s.is_empty() {
        return Err(CoreError::InvalidRequest("empty ffmpeg path".into()));
    }
    if path.is_absolute() || s.starts_with("./") || s.starts_with(".\\") {
        Ok(format!("file:{s}"))
    } else {
        Ok(format!("file:./{s}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        let d = h.finalize();
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sidecar_manifest_requires_paired_yt_dlp_and_ejs() {
        let digest = "a".repeat(64);
        let broken = SidecarManifest {
            bundle_version: "1".into(),
            yt_dlp_pair_tag: "2026.12.01".into(),
            entries: vec![SidecarEntry {
                kind: SidecarKind::YtDlp,
                version: "2026.12.01".into(),
                rel_path: "yt-dlp".into(),
                sha256_hex: digest.clone(),
            }],
        };
        assert!(broken.validate().is_err());

        let valid = SidecarManifest {
            bundle_version: "1".into(),
            yt_dlp_pair_tag: "2026.12.01".into(),
            entries: vec![
                SidecarEntry {
                    kind: SidecarKind::YtDlp,
                    version: "2026.12.01".into(),
                    rel_path: "yt-dlp".into(),
                    sha256_hex: digest.clone(),
                },
                SidecarEntry {
                    kind: SidecarKind::YtDlpEjs,
                    version: "2026.12.01".into(),
                    rel_path: "yt-dlp-ejs.js".into(),
                    sha256_hex: digest,
                },
            ],
        };
        assert!(valid.validate().is_ok());
    }

    #[test]
    fn sidecar_manager_verifies_sha256_and_rejects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("qjs");
        std::fs::write(&bin, b"quickjs-binary-bytes").unwrap();
        let good_hash = sha256_hex(b"quickjs-binary-bytes");

        let mgr = SidecarManager::new(
            dir.path().to_path_buf(),
            SidecarManifest {
                bundle_version: "1".into(),
                yt_dlp_pair_tag: "2026.12.01".into(),
                entries: vec![SidecarEntry {
                    kind: SidecarKind::QuickJs,
                    version: "2026.01".into(),
                    rel_path: "qjs".into(),
                    sha256_hex: good_hash,
                }],
            },
        )
        .unwrap();
        assert_eq!(mgr.resolve_verified(SidecarKind::QuickJs).unwrap(), bin);

        std::fs::write(&bin, b"tampered-bytes").unwrap();
        let err = mgr.resolve_verified(SidecarKind::QuickJs).unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::ChecksumMismatch);
    }

    #[test]
    fn yt_dlp_and_ffmpeg_arg_builders_are_safe() {
        let args = build_yt_dlp_info_args(
            "https://www.youtube.com/watch?v=abc123",
            &ExtractOptions::default(),
            Some(Path::new("/opt/afflux/qjs")),
            false,
        )
        .unwrap();
        let sep = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep + 1], "https://www.youtube.com/watch?v=abc123");
        assert!(args.contains(&"--ignore-config".to_string()));
        assert!(!args.contains(&"--no-call-home".to_string()));
        assert!(args.contains(&"--no-exec".to_string()));
        assert!(args.contains(&"quickjs:/opt/afflux/qjs".to_string()));

        let mux = build_ffmpeg_mux_args(&MuxRequest {
            video_path: PathBuf::from("-evil-video.mp4"),
            audio_path: Some(PathBuf::from("concat:a|b")),
            subtitles: vec![(PathBuf::from("en.vtt"), Some("eng".into()))],
            thumbnail_path: Some(PathBuf::from("cover.jpg")),
            title: Some("Sample".into()),
            artist: Some("Artist".into()),
            output_path: PathBuf::from("out.mkv"),
            overwrite: false,
            audio_only: false,
        })
        .unwrap();
        assert!(mux.contains(&"file:./-evil-video.mp4".to_string()));
        assert!(mux.contains(&"file:./concat:a|b".to_string()));
        assert!(mux.contains(&"-map_metadata".to_string()));
        assert!(mux.contains(&"-map_chapters".to_string()));
        assert!(mux.contains(&"-c".to_string()));
        assert!(mux.contains(&"copy".to_string()));
    }

    #[test]
    fn live_record_args_enforce_caps_and_mkv_container() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Token".into(), "abc".into());
        headers.insert("Bad\r\nHeader".into(), "evil".into());
        let mut audio_headers = BTreeMap::new();
        audio_headers.insert("X-Audio".into(), "xyz".into());
        let req = LiveRecordRequest {
            stream_url: "https://cdn.example.com/live/stream.m3u8".into(),
            audio_url: Some("https://cdn.example.com/live/audio.m3u8".into()),
            output_path: PathBuf::from("/tmp/recording.mkv"),
            max_secs: DEFAULT_LIVE_MAX_SECS,
            max_bytes: DEFAULT_LIVE_MAX_BYTES,
            overwrite: false,
            headers,
            audio_headers,
            referer: Some("https://example.com".into()),
            user_agent: Some("Afflux/0.3".into()),
            proxy_url: Some("http://user:pass@proxy.local:8080".into()),
        };
        let argv = build_ffmpeg_live_record_args(&req).unwrap();
        assert!(argv.contains(&"-n".to_string()));
        assert!(argv.windows(2).any(|w| w == ["-f", "matroska"]));
        assert!(argv.windows(2).any(|w| w == ["-t", "7200"]));
        assert!(argv.windows(2).any(|w| w == ["-fs", "10737418240"]));
        assert!(argv.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(argv.windows(2).any(|w| w == ["-map", "1:a:0"]));
        assert!(argv.iter().any(|a| a.contains("X-Token: abc\r\n")));
        assert!(argv.iter().any(|a| a.contains("X-Audio: xyz\r\n")));
        assert!(!argv.iter().any(|a| a.contains("Bad")));
        assert!(!argv.iter().any(|a| a.contains("pass@proxy.local")));
    }

    #[test]
    fn parses_yt_dlp_json_and_rejects_drm() {
        let sample = r#"{
            "webpage_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "title": "Test Video",
            "uploader": "Channel",
            "duration": 120.5,
            "formats": [
                {"format_id": "137", "url": "https://example.com/v.mp4", "vcodec": "avc1", "acodec": "none", "height": 1080, "tbr": 2500.0},
                {"format_id": "140", "url": "https://example.com/a.m4a", "vcodec": "none", "acodec": "mp4a", "abr": 128.0}
            ],
            "subtitles": {"en": [{"url": "https://example.com/en.vtt", "ext": "vtt", "name": "English"}]},
            "chapters": [{"title": "Intro", "start_time": 0.0, "end_time": 10.0}]
        }"#;
        let info = parse_yt_dlp_json(sample).unwrap();
        assert_eq!(info.video_tracks.len(), 1);
        assert_eq!(info.audio_tracks.len(), 1);
        assert_eq!(info.subtitles.len(), 1);
        assert_eq!(info.chapters.len(), 1);

        let drm_sample = r#"{"title":"DRM","formats":[{"format_id":"1","url":"https://x/a","vcodec":"avc1","acodec":"none","has_drm":true}]}"#;
        let err = parse_yt_dlp_json(drm_sample).unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::DrmUnsupported);
    }

    #[test]
    fn detects_youtube_urls_strictly() {
        assert!(is_youtube_url("https://www.youtube.com/watch?v=abc"));
        assert!(is_youtube_url("https://youtu.be/abc"));
        assert!(is_youtube_url("https://music.youtube.com/watch?v=abc"));
        assert!(!is_youtube_url("https://evil-youtube.com/watch?v=abc"));
        assert!(!is_youtube_url("javascript:youtube.com"));
    }

    #[test]
    fn manifest_rejects_duplicate_kinds_and_playlist_filters_non_http() {
        let digest = "b".repeat(64);
        let dup = SidecarManifest {
            bundle_version: "1".into(),
            yt_dlp_pair_tag: "2026.12.01".into(),
            entries: vec![
                SidecarEntry {
                    kind: SidecarKind::QuickJs,
                    version: "1".into(),
                    rel_path: "qjs1".into(),
                    sha256_hex: digest.clone(),
                },
                SidecarEntry {
                    kind: SidecarKind::QuickJs,
                    version: "2".into(),
                    rel_path: "qjs2".into(),
                    sha256_hex: digest,
                },
            ],
        };
        assert!(dup.validate().is_err());

        let pl = parse_yt_dlp_playlist_json(
            r#"{
                "webpage_url": "https://www.youtube.com/playlist?list=PL1",
                "title": "PL",
                "entries": [
                    {"id": "1", "url": "abc123", "title": "bare id"},
                    {"id": "2", "url": "https://www.youtube.com/watch?v=real", "title": "ok"}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(pl.items.len(), 1);
        assert_eq!(pl.items[0].url, "https://www.youtube.com/watch?v=real");
    }
}
