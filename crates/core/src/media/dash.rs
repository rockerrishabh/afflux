//! Native Rust DASH (`.mpd`) XML parser (via `roxmltree`) and segment downloader.
//!
//! Supports:
//! - `<SegmentBase>` (with optional `<Initialization range="..."/>`)
//! - `<SegmentList>` (with `<Initialization>` and `<SegmentURL>`)
//! - `<SegmentTemplate>` (`@initialization`, `@media`, `@startNumber`, `@duration`, `@timescale`,
//!   and `<SegmentTimeline><S t="..." d="..." r="..."/></SegmentTimeline>`)
//!
//! Explicitly rejects DRM `<ContentProtection>` schemes with [`CoreError::DrmUnsupported`].

use crate::error::CoreError;
use crate::media::{
    ByteRange, FetchSegment, MAX_MANIFEST_BYTES, MediaDownloaderConfig, MediaInfo, MediaProtocol,
    MediaStreamKind, MediaTrack, QualitySelector, SegmentDownloadProgress,
    compute_segment_fingerprint, download_and_assemble_segments, resolve_http_ref,
    validate_http_url,
};
use reqwest::Client;
use roxmltree::{Document, Node};
use std::path::Path;
use std::sync::Arc;
use url::Url;

/// Hard cap on expanded `<SegmentTimeline>` entries to prevent OOM on hostile manifests.
const MAX_TIMELINE_SEGMENTS: usize = 50_000;

/// Parsed DASH manifest.
#[derive(Debug, Clone, PartialEq)]
pub struct DashManifest {
    pub is_dynamic: bool,
    pub duration_ms: Option<u64>,
    pub video_representations: Vec<DashRepresentation>,
    pub audio_representations: Vec<DashRepresentation>,
}

/// Downloadable DASH `<Representation>` with all segments resolved to absolute HTTP/HTTPS URLs.
#[derive(Debug, Clone, PartialEq)]
pub struct DashRepresentation {
    pub id: String,
    pub kind: MediaStreamKind,
    pub bandwidth_bps: u64,
    pub mime_type: Option<String>,
    pub codecs: Option<String>,
    pub language: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub initialization: Option<DashSegment>,
    pub segments: Vec<DashSegment>,
}

/// A single fetchable DASH segment (init or media).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashSegment {
    pub url: String,
    pub byte_range: Option<ByteRange>,
}

/// Inherited segment addressing context across Period -> AdaptationSet -> Representation.
/// Tracks the closest addressing kind level and merges `SegmentTemplate` attributes individually
/// per ISO/IEC 23009-1 §5.3.9.
#[derive(Clone, Default)]
struct SegmentContext<'a> {
    segment_base: Option<Node<'a, 'a>>,
    segment_list: Option<Node<'a, 'a>>,
    template_chain: Vec<Node<'a, 'a>>,
    primary_kind: Option<AddressingKind>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AddressingKind {
    Template,
    List,
    Base,
}

impl<'a> SegmentContext<'a> {
    fn merged_with(&self, node: Node<'a, 'a>) -> Self {
        let mut next = self.clone();
        for child in node.children().filter(Node::is_element) {
            match child.tag_name().name() {
                "SegmentBase" => {
                    next.segment_base = Some(child);
                    next.primary_kind = Some(AddressingKind::Base);
                }
                "SegmentList" => {
                    next.segment_list = Some(child);
                    next.primary_kind = Some(AddressingKind::List);
                }
                "SegmentTemplate" => {
                    next.template_chain.push(child);
                    next.primary_kind = Some(AddressingKind::Template);
                }
                _ => {}
            }
        }
        next
    }

    fn template_attr(&self, name: &str) -> Option<&'a str> {
        self.template_chain
            .iter()
            .rev()
            .find_map(|n| n.attribute(name))
    }

    fn template_timeline(&self) -> Option<Node<'a, 'a>> {
        self.template_chain.iter().rev().find_map(|n| {
            n.children()
                .find(|c| c.is_element() && c.tag_name().name() == "SegmentTimeline")
        })
    }
}

/// Parses a DASH `.mpd` XML document, resolving relative URLs against `base_url`.
pub fn parse_mpd(xml: &str, base_url: &str) -> Result<DashManifest, CoreError> {
    if xml.len() > MAX_MANIFEST_BYTES {
        return Err(CoreError::InvalidRequest(
            "DASH MPD exceeds maximum allowed size".into(),
        ));
    }
    let manifest_url = validate_http_url(base_url)?;
    let doc = Document::parse(xml)
        .map_err(|e| CoreError::InvalidRequest(format!("invalid DASH MPD XML: {e}")))?;
    let root = doc.root_element();
    if root.tag_name().name() != "MPD" {
        return Err(CoreError::InvalidRequest(
            "DASH manifest root element must be <MPD>".into(),
        ));
    }

    let is_dynamic = root
        .attribute("type")
        .is_some_and(|t| t.eq_ignore_ascii_case("dynamic"));
    let duration_ms = root
        .attribute("mediaPresentationDuration")
        .and_then(parse_iso8601_duration_ms);
    let mpd_base = resolve_child_base_url(root, &manifest_url)?;

    let mut video_representations = Vec::new();
    let mut audio_representations = Vec::new();
    let mut remaining_segments = MAX_TIMELINE_SEGMENTS;

    for period in root
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Period")
    {
        reject_content_protection(period)?;
        let period_base = resolve_child_base_url(period, &mpd_base)?;
        let period_dur_ms = period
            .attribute("duration")
            .and_then(parse_iso8601_duration_ms)
            .or(duration_ms);
        let period_ctx = SegmentContext::default().merged_with(period);

        for aset in period
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "AdaptationSet")
        {
            reject_content_protection(aset)?;
            let aset_base = resolve_child_base_url(aset, &period_base)?;
            let aset_ctx = period_ctx.merged_with(aset);
            let aset_mime = aset.attribute("mimeType");
            let aset_codecs = aset.attribute("codecs");
            let aset_lang = aset.attribute("lang");
            let content_type = aset.attribute("contentType");

            for rep in aset
                .children()
                .filter(|n| n.is_element() && n.tag_name().name() == "Representation")
            {
                reject_content_protection(rep)?;
                let rep_base = resolve_child_base_url(rep, &aset_base)?;
                let rep_ctx = aset_ctx.merged_with(rep);
                let mime_type = rep.attribute("mimeType").or(aset_mime).map(str::to_string);
                let codecs = rep.attribute("codecs").or(aset_codecs).map(str::to_string);
                let kind = classify_kind(content_type, mime_type.as_deref());
                if !matches!(kind, MediaStreamKind::Video | MediaStreamKind::Audio) {
                    continue;
                }
                let id = rep.attribute("id").unwrap_or("0").to_string();
                let bandwidth_bps = rep
                    .attribute("bandwidth")
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                let width = rep
                    .attribute("width")
                    .or_else(|| aset.attribute("width"))
                    .and_then(|s| s.parse::<u32>().ok());
                let height = rep
                    .attribute("height")
                    .or_else(|| aset.attribute("height"))
                    .and_then(|s| s.parse::<u32>().ok());
                let frame_rate = rep
                    .attribute("frameRate")
                    .or_else(|| aset.attribute("frameRate"))
                    .and_then(parse_frame_rate);

                let (initialization, segments) = resolve_segments(
                    &rep_ctx,
                    &rep_base,
                    &id,
                    bandwidth_bps,
                    period_dur_ms,
                    is_dynamic,
                    &mut remaining_segments,
                )?;

                let repr = DashRepresentation {
                    id,
                    kind,
                    bandwidth_bps,
                    mime_type,
                    codecs,
                    language: aset_lang.map(str::to_string),
                    width,
                    height,
                    frame_rate,
                    initialization,
                    segments,
                };
                match kind {
                    MediaStreamKind::Video => video_representations.push(repr),
                    MediaStreamKind::Audio => audio_representations.push(repr),
                    _ => {}
                }
            }
        }
    }

    Ok(DashManifest {
        is_dynamic,
        duration_ms,
        video_representations,
        audio_representations,
    })
}

/// Converts a parsed [`DashManifest`] into a unified [`MediaInfo`] summary.
pub fn dash_to_media_info(source_url: &str, manifest: &DashManifest) -> MediaInfo {
    let map_rep = |r: &DashRepresentation, idx: usize| MediaTrack {
        id: r.id.clone(),
        kind: r.kind,
        label: r
            .height
            .map(|h| format!("{h}p"))
            .or_else(|| r.language.clone()),
        language: r.language.clone(),
        mime_type: r.mime_type.clone(),
        codecs: r.codecs.clone(),
        bandwidth_bps: Some(r.bandwidth_bps),
        width: r.width,
        height: r.height,
        frame_rate: r.frame_rate,
        url: r
            .segments
            .first()
            .or(r.initialization.as_ref())
            .map(|s| s.url.clone())
            .unwrap_or_else(|| source_url.to_string()),
        headers: std::collections::BTreeMap::new(),
        is_default: idx == 0,
        encrypted: false,
    };

    MediaInfo {
        source_url: source_url.to_string(),
        title: None,
        uploader: None,
        duration_ms: manifest.duration_ms,
        thumbnail_url: None,
        protocol: MediaProtocol::Dash,
        is_live: manifest.is_dynamic,
        video_tracks: manifest
            .video_representations
            .iter()
            .enumerate()
            .map(|(i, r)| map_rep(r, i))
            .collect(),
        audio_tracks: manifest
            .audio_representations
            .iter()
            .enumerate()
            .map(|(i, r)| map_rep(r, i))
            .collect(),
        subtitles: Vec::new(),
        chapters: Vec::new(),
    }
}

/// Selects the best video and audio representations matching `selector`.
pub fn select_dash_tracks<'a>(
    manifest: &'a DashManifest,
    selector: &QualitySelector,
) -> (
    Option<&'a DashRepresentation>,
    Option<&'a DashRepresentation>,
) {
    let best_audio = manifest
        .audio_representations
        .iter()
        .max_by_key(|r| r.bandwidth_bps);
    let video = match selector {
        QualitySelector::AudioOnly => None,
        QualitySelector::Best => manifest
            .video_representations
            .iter()
            .max_by_key(|r| (r.height.unwrap_or(0), r.bandwidth_bps)),
        QualitySelector::MaxHeight { height } => manifest
            .video_representations
            .iter()
            .filter(|r| r.height.is_some_and(|h| h <= *height))
            .max_by_key(|r| (r.height.unwrap_or(0), r.bandwidth_bps))
            .or_else(|| {
                manifest
                    .video_representations
                    .iter()
                    .min_by_key(|r| (r.height.unwrap_or(u32::MAX), r.bandwidth_bps))
            }),
        QualitySelector::FormatId { id } => {
            manifest.video_representations.iter().find(|r| r.id == *id)
        }
    };
    let audio = match selector {
        QualitySelector::FormatId { id } => manifest
            .audio_representations
            .iter()
            .find(|r| r.id == *id)
            .or(best_audio),
        _ => best_audio,
    };
    (video, audio)
}

/// Downloads a single DASH representation (init + all segments) concurrently with resume.
///
/// `credential_origin` should be the parsed URL of the manifest so cookies/`Referer`/custom
/// headers are never leaked to cross-origin segments referenced directly in the MPD.
#[allow(clippy::too_many_arguments)]
pub async fn download_dash_representation<P>(
    client: &Client,
    cfg: &MediaDownloaderConfig,
    rep: &DashRepresentation,
    work_dir: &Path,
    dest_path: &Path,
    credential_origin: Option<&Url>,
    on_progress: Option<Arc<P>>,
) -> Result<u64, CoreError>
where
    P: Fn(SegmentDownloadProgress) + Send + Sync + 'static,
{
    let mut fetch_segments = Vec::with_capacity(rep.segments.len() + 1);
    if let Some(init) = &rep.initialization {
        fetch_segments.push(FetchSegment {
            index: 0,
            url: init.url.clone(),
            range: init.byte_range,
        });
    }
    for seg in &rep.segments {
        fetch_segments.push(FetchSegment {
            index: fetch_segments.len(),
            url: seg.url.clone(),
            range: seg.byte_range,
        });
    }
    let fingerprint = compute_segment_fingerprint(&fetch_segments, &format!("dash\0{}", rep.id));
    let noop = Arc::new(|_idx: usize, data: Vec<u8>| async move { Ok::<_, CoreError>(data) });
    download_and_assemble_segments(
        client,
        cfg,
        fetch_segments,
        work_dir,
        dest_path,
        credential_origin,
        &fingerprint,
        noop,
        on_progress,
    )
    .await
}

fn reject_content_protection(node: Node<'_, '_>) -> Result<(), CoreError> {
    if let Some(cp) = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "ContentProtection")
    {
        let scheme = cp.attribute("schemeIdUri").unwrap_or("unknown");
        return Err(CoreError::DrmUnsupported(format!(
            "DASH ContentProtection scheme '{scheme}' is not supported"
        )));
    }
    Ok(())
}

fn resolve_child_base_url(node: Node<'_, '_>, parent: &Url) -> Result<Url, CoreError> {
    if let Some(base_el) = node
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "BaseURL")
        && let Some(text) = base_el.text()
    {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let resolved = resolve_http_ref(parent, trimmed)?;
            return validate_http_url(&resolved);
        }
    }
    Ok(parent.clone())
}

fn classify_kind(content_type: Option<&str>, mime_type: Option<&str>) -> MediaStreamKind {
    let ct = content_type.unwrap_or("").to_ascii_lowercase();
    let mt = mime_type.unwrap_or("").to_ascii_lowercase();
    if ct == "video" || mt.starts_with("video/") {
        MediaStreamKind::Video
    } else if ct == "audio" || mt.starts_with("audio/") {
        MediaStreamKind::Audio
    } else if ct == "text" || mt.starts_with("text/") || mt.contains("vtt") || mt.contains("ttml") {
        MediaStreamKind::Subtitle
    } else {
        MediaStreamKind::Muxed
    }
}

fn resolve_segments(
    ctx: &SegmentContext<'_>,
    base: &Url,
    rep_id: &str,
    bandwidth_bps: u64,
    period_dur_ms: Option<u64>,
    is_dynamic: bool,
    remaining_segments: &mut usize,
) -> Result<(Option<DashSegment>, Vec<DashSegment>), CoreError> {
    let result = match ctx.primary_kind {
        Some(AddressingKind::Template) => resolve_segment_template(
            ctx,
            base,
            rep_id,
            bandwidth_bps,
            period_dur_ms,
            is_dynamic,
            *remaining_segments,
        )?,
        Some(AddressingKind::List) if ctx.segment_list.is_some() => {
            resolve_segment_list(ctx.segment_list.unwrap(), base, *remaining_segments)?
        }
        Some(AddressingKind::Base) => {
            // Single-file progressive SegmentBase: fetch the complete resource once instead of
            // prepending `<Initialization range="0-N"/>` in front of the full file (which would
            // duplicate the header bytes).
            if *remaining_segments == 0 {
                return Err(CoreError::InvalidRequest(
                    "DASH manifest exceeds maximum total segment count".into(),
                ));
            }
            (
                None,
                vec![DashSegment {
                    url: base.to_string(),
                    byte_range: None,
                }],
            )
        }
        _ => {
            if *remaining_segments == 0 {
                return Err(CoreError::InvalidRequest(
                    "DASH manifest exceeds maximum total segment count".into(),
                ));
            }
            (
                None,
                vec![DashSegment {
                    url: base.to_string(),
                    byte_range: None,
                }],
            )
        }
    };
    *remaining_segments = remaining_segments.saturating_sub(result.1.len());
    Ok(result)
}

fn resolve_segment_list(
    list: Node<'_, '_>,
    base: &Url,
    max_segments: usize,
) -> Result<(Option<DashSegment>, Vec<DashSegment>), CoreError> {
    let init = list
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Initialization")
        .and_then(|n| {
            let range = n.attribute("range").and_then(parse_dash_range);
            let url = match n.attribute("sourceURL") {
                Some(s) => resolve_http_ref(base, s).ok()?,
                None => base.to_string(),
            };
            Some(DashSegment {
                url,
                byte_range: range,
            })
        });
    let mut segments = Vec::new();
    for seg in list
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "SegmentURL")
    {
        if segments.len() >= max_segments {
            return Err(CoreError::InvalidRequest(
                "DASH manifest exceeds maximum total segment count".into(),
            ));
        }
        let byte_range = seg.attribute("mediaRange").and_then(parse_dash_range);
        let url = match seg.attribute("media") {
            Some(m) => resolve_http_ref(base, m)?,
            None => base.to_string(),
        };
        segments.push(DashSegment { url, byte_range });
    }
    Ok((init, segments))
}

fn resolve_segment_template(
    ctx: &SegmentContext<'_>,
    base: &Url,
    rep_id: &str,
    bandwidth_bps: u64,
    period_dur_ms: Option<u64>,
    is_dynamic: bool,
    max_segments: usize,
) -> Result<(Option<DashSegment>, Vec<DashSegment>), CoreError> {
    let start_number = ctx
        .template_attr("startNumber")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1);
    let timescale = ctx
        .template_attr("timescale")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1)
        .max(1);

    let init = match ctx.template_attr("initialization") {
        Some(pattern) => {
            let expanded = expand_template(pattern, rep_id, bandwidth_bps, start_number, 0);
            Some(DashSegment {
                url: resolve_http_ref(base, &expanded)?,
                byte_range: None,
            })
        }
        None => None,
    };

    let Some(media_pattern) = ctx.template_attr("media") else {
        return Ok((init, Vec::new()));
    };

    let mut segments = Vec::new();
    if let Some(timeline) = ctx.template_timeline() {
        let mut current_time: u64 = 0;
        let mut number = start_number;
        let period_end_ticks = period_dur_ms.map(|ms| {
            (ms as u128)
                .saturating_mul(timescale as u128)
                .div_ceil(1000)
        });
        for s_node in timeline
            .children()
            .filter(|n| n.is_element() && n.tag_name().name() == "S")
        {
            if let Some(t) = s_node.attribute("t").and_then(|v| v.parse::<u64>().ok()) {
                current_time = t;
            }
            let d = s_node
                .attribute("d")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let r_raw = s_node
                .attribute("r")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            let repeats: usize = if r_raw < 0 {
                if is_dynamic || d == 0 {
                    return Err(CoreError::InvalidRequest(
                        "DASH SegmentTimeline negative repeat requires static period duration"
                            .into(),
                    ));
                }
                let Some(end_ticks) = period_end_ticks else {
                    return Err(CoreError::InvalidRequest(
                        "DASH SegmentTimeline negative repeat requires period duration".into(),
                    ));
                };
                if (current_time as u128) >= end_ticks {
                    0
                } else {
                    let span = end_ticks - (current_time as u128);
                    let count = span.div_ceil(d as u128);
                    usize::try_from(count).unwrap_or(max_segments.saturating_add(1))
                }
            } else {
                (r_raw as usize).saturating_add(1)
            };
            if segments.len().saturating_add(repeats) > max_segments {
                return Err(CoreError::InvalidRequest(
                    "DASH manifest exceeds maximum total segment count".into(),
                ));
            }
            for _ in 0..repeats {
                let expanded =
                    expand_template(media_pattern, rep_id, bandwidth_bps, number, current_time);
                segments.push(DashSegment {
                    url: resolve_http_ref(base, &expanded)?,
                    byte_range: None,
                });
                current_time = current_time.saturating_add(d);
                number = number.saturating_add(1);
            }
        }
    } else if let (Some(duration), Some(period_ms)) = (
        ctx.template_attr("duration")
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&d| d > 0),
        period_dur_ms,
    ) {
        let total_ticks = (period_ms as u128)
            .saturating_mul(timescale as u128)
            .div_ceil(1000);
        let count = total_ticks.div_ceil(duration as u128);
        if count > max_segments as u128 {
            return Err(CoreError::InvalidRequest(
                "DASH manifest exceeds maximum total segment count".into(),
            ));
        }
        for idx in 0..(count as usize) {
            let number = start_number.saturating_add(idx as u64);
            let time = (idx as u64).saturating_mul(duration);
            let expanded = expand_template(media_pattern, rep_id, bandwidth_bps, number, time);
            segments.push(DashSegment {
                url: resolve_http_ref(base, &expanded)?,
                byte_range: None,
            });
        }
    }

    Ok((init, segments))
}

/// Expands DASH URL template identifiers (`$RepresentationID$`, `$Bandwidth$`, `$Number$`,
/// `$Number%0Nd$`, `$Time$`, `$Time%0Nd$`, `$$`).
fn expand_template(
    pattern: &str,
    rep_id: &str,
    bandwidth_bps: u64,
    number: u64,
    time: u64,
) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let mut token = String::new();
        let mut closed = false;
        for tc in chars.by_ref() {
            if tc == '$' {
                closed = true;
                break;
            }
            token.push(tc);
        }
        if !closed {
            out.push('$');
            out.push_str(&token);
            break;
        }
        if token.is_empty() {
            out.push('$');
        } else if token == "RepresentationID" {
            out.push_str(rep_id);
        } else if token == "Bandwidth" {
            out.push_str(&bandwidth_bps.to_string());
        } else if let Some(fmt) = token.strip_prefix("Number") {
            out.push_str(&format_dash_number(number, fmt));
        } else if let Some(fmt) = token.strip_prefix("Time") {
            out.push_str(&format_dash_number(time, fmt));
        } else {
            out.push('$');
            out.push_str(&token);
            out.push('$');
        }
    }
    out
}

fn format_dash_number(value: u64, fmt: &str) -> String {
    if fmt.is_empty() {
        return value.to_string();
    }
    // Supports `%0Nd` and `%d` (clamped width to keep formatting safe on fuzz input).
    if let Some(inner) = fmt.strip_prefix("%0").and_then(|s| s.strip_suffix('d'))
        && let Ok(width) = inner.parse::<usize>()
    {
        return format!("{value:0width$}", width = width.min(32));
    }
    value.to_string()
}

fn parse_dash_range(raw: &str) -> Option<ByteRange> {
    let (start_s, end_s) = raw.trim().split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    Some(ByteRange {
        offset: start,
        length: end - start + 1,
    })
}

fn parse_frame_rate(raw: &str) -> Option<f64> {
    if let Some((num, den)) = raw.split_once('/') {
        let n = num.trim().parse::<f64>().ok()?;
        let d = den.trim().parse::<f64>().ok()?;
        if d > 0.0 { Some(n / d) } else { None }
    } else {
        raw.trim().parse::<f64>().ok()
    }
}

/// Parses an ISO-8601 duration subset (`PT#H#M#.#S`) into milliseconds.
pub fn parse_iso8601_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim().strip_prefix('P')?;
    let (_, time_part) = s.split_once('T')?;
    let mut total_secs: f64 = 0.0;
    let mut num = String::new();
    for c in time_part.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else {
            let val = num.parse::<f64>().ok()?;
            num.clear();
            match c {
                'H' | 'h' => total_secs += val * 3600.0,
                'M' | 'm' => total_secs += val * 60.0,
                'S' | 's' => total_secs += val,
                _ => return None,
            }
        }
    }
    if total_secs.is_finite() && total_secs >= 0.0 {
        Some((total_secs * 1000.0).round() as u64)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_segment_template_with_timeline() {
        let mpd = r#"<?xml version="1.0"?>
<MPD type="static" mediaPresentationDuration="PT12S">
  <Period>
    <BaseURL>https://cdn.example.com/dash/</BaseURL>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="$RepresentationID$/init.mp4" media="$RepresentationID$/seg-$Number%03d$.m4s">
        <SegmentTimeline>
          <S t="0" d="4000" r="2"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v720" bandwidth="2500000" width="1280" height="720" frameRate="30000/1001" codecs="avc1.64001f"/>
      <Representation id="v1080" bandwidth="5000000" width="1920" height="1080" codecs="avc1.640028"/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en">
      <SegmentTemplate timescale="1000" duration="6000" startNumber="1" initialization="audio/init.mp4" media="audio/seg-$Time$.m4s"/>
      <Representation id="a128" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let parsed = parse_mpd(mpd, "https://cdn.example.com/manifest.mpd").unwrap();
        assert!(!parsed.is_dynamic);
        assert_eq!(parsed.duration_ms, Some(12_000));
        assert_eq!(parsed.video_representations.len(), 2);
        assert_eq!(parsed.audio_representations.len(), 1);
        let v720 = &parsed.video_representations[0];
        assert_eq!(
            v720.initialization.as_ref().unwrap().url,
            "https://cdn.example.com/dash/v720/init.mp4"
        );
        assert_eq!(v720.segments.len(), 3);
        assert_eq!(
            v720.segments[2].url,
            "https://cdn.example.com/dash/v720/seg-003.m4s"
        );
        let audio = &parsed.audio_representations[0];
        assert_eq!(audio.segments.len(), 2);
        assert_eq!(
            audio.segments[1].url,
            "https://cdn.example.com/dash/audio/seg-6000.m4s"
        );
    }

    #[test]
    fn parses_segment_list_and_segment_base() {
        let mpd = r#"<MPD type="static">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <Representation id="list" bandwidth="1000000" height="480">
        <SegmentList>
          <Initialization sourceURL="init.mp4" range="0-511"/>
          <SegmentURL media="s1.m4s" mediaRange="512-1535"/>
        </SegmentList>
      </Representation>
      <Representation id="base" bandwidth="500000" height="360">
        <BaseURL>progressive.mp4</BaseURL>
        <SegmentBase indexRange="1000-2000">
          <Initialization range="0-999"/>
        </SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let parsed = parse_mpd(mpd, "https://example.com/v/m.mpd").unwrap();
        assert_eq!(parsed.video_representations[0].segments.len(), 1);
        assert_eq!(
            parsed.video_representations[0].segments[0].byte_range,
            Some(ByteRange {
                offset: 512,
                length: 1024
            })
        );
        assert!(parsed.video_representations[1].initialization.is_none());
        assert_eq!(parsed.video_representations[1].segments.len(), 1);
        assert_eq!(
            parsed.video_representations[1].segments[0].url,
            "https://example.com/v/progressive.mp4"
        );
    }

    #[test]
    fn expands_static_negative_repeat_and_inherits_template_attrs() {
        let mpd = r#"<MPD type="static" mediaPresentationDuration="PT12S">
  <Period>
    <SegmentTemplate timescale="1000" startNumber="5" initialization="$RepresentationID$/init.mp4"/>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate media="$RepresentationID$/seg-$Number$.m4s">
        <SegmentTimeline>
          <S t="0" d="4000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v1" bandwidth="1000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let parsed = parse_mpd(mpd, "https://example.com/m.mpd").unwrap();
        let v1 = &parsed.video_representations[0];
        assert_eq!(
            v1.initialization.as_ref().unwrap().url,
            "https://example.com/v1/init.mp4"
        );
        assert_eq!(v1.segments.len(), 3);
        assert_eq!(v1.segments[0].url, "https://example.com/v1/seg-5.m4s");
        assert_eq!(v1.segments[2].url, "https://example.com/v1/seg-7.m4s");
    }

    #[test]
    fn rejects_dash_content_protection_drm() {
        let mpd = r#"<MPD type="static">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>
      <Representation id="v1" bandwidth="2000000"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let err = parse_mpd(mpd, "https://example.com/drm.mpd").unwrap_err();
        assert_eq!(err.code(), crate::error::ErrorCode::DrmUnsupported);
    }
}
