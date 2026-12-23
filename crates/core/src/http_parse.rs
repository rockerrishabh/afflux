use percent_encoding::percent_decode_str;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use url::Url;

/// Duplicate filename conflict resolution policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictMode {
    #[default]
    AutoRename,
    Overwrite,
    Skip,
}

/// Parsed HTTP `Content-Range` header (RFC 9110 §14.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentRange {
    /// `bytes <start>-<end>/<total>` or `bytes <start>-<end>/*`
    Range {
        start: u64,
        end: u64,
        total: Option<u64>,
    },
    /// `bytes */<total>` (e.g. on 416 Range Not Satisfiable)
    Unsatisfied { total: u64 },
}

/// Parses an HTTP `Content-Range` header value with ASCII case-insensitive unit matching.
pub fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let trimmed = raw.trim();
    let (unit, spec) = trimmed.split_once(|c: char| c.is_ascii_whitespace())?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let spec = spec.trim();
    let (range_part, total_part) = spec.split_once('/')?;
    let total_part = total_part.trim();

    if range_part.trim() == "*" {
        let total = total_part.parse::<u64>().ok()?;
        return Some(ContentRange::Unsatisfied { total });
    }

    let (start_str, end_str) = range_part.trim().split_once('-')?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }

    let total = if total_part == "*" {
        None
    } else {
        let t = total_part.parse::<u64>().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };

    Some(ContentRange::Range { start, end, total })
}

/// Parsed HTTP `ETag` validator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEtag {
    pub raw: String,
    pub is_weak: bool,
}

pub fn parse_etag(raw: &str) -> Option<ParsedEtag> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("W/") {
        if rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2 {
            return Some(ParsedEtag {
                raw: trimmed.to_string(),
                is_weak: true,
            });
        }
        return None;
    }
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        Some(ParsedEtag {
            raw: trimmed.to_string(),
            is_weak: false,
        })
    } else {
        None
    }
}

/// Selects the `If-Range` header value strictly per **RFC 9110 §13.1.5**:
/// - Strong `ETag` → send `If-Range: <etag>`
/// - Weak `ETag` (`W/"..."`) → send **NO** `If-Range`
/// - **No `ETag` at all** and strong `Last-Modified` (at least 1 s older than `server_date`)
///   → send `If-Range: <last-modified>`
/// - Otherwise → `None`
pub fn select_if_range(
    etag: Option<&str>,
    last_modified: Option<&str>,
    server_date: Option<&str>,
) -> Option<String> {
    if let Some(raw_etag) = etag {
        // Any ETag present (even weak or unparseable) forbids falling back to Last-Modified.
        return match parse_etag(raw_etag) {
            Some(parsed) if !parsed.is_weak => Some(parsed.raw),
            _ => None,
        };
    }

    let lm = last_modified?.trim();
    let lm_time = httpdate::parse_http_date(lm).ok()?;
    let ref_time = server_date
        .and_then(|d| httpdate::parse_http_date(d.trim()).ok())
        .unwrap_or_else(SystemTime::now);

    match ref_time.duration_since(lm_time) {
        Ok(age) if age >= Duration::from_secs(1) => Some(lm.to_string()),
        _ => None,
    }
}

/// Parses `Retry-After` (delay-seconds or HTTP-date), capped to `max_wait`.
pub fn parse_retry_after(raw: &str, max_wait: Duration) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs).min(max_wait));
    }
    let target = httpdate::parse_http_date(trimmed).ok()?;
    let wait = target.duration_since(SystemTime::now()).unwrap_or_default();
    Some(wait.min(max_wait))
}

/// Parses `Content-Disposition` (including RFC 5987 `filename*`) and sanitizes the result.
/// `filename*` takes precedence over `filename`.
pub fn parse_content_disposition(raw: &str) -> Option<String> {
    let mut plain_name: Option<String> = None;
    let mut ext_name: Option<String> = None;

    for param in split_disposition_params(raw) {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        let val = val.trim();
        if key == "filename*" {
            if let Some(decoded) = decode_rfc5987(val) {
                ext_name = Some(decoded);
            }
        } else if key == "filename" && plain_name.is_none() {
            plain_name = Some(unquote_header_value(val));
        }
    }

    ext_name
        .or(plain_name)
        .and_then(|name| sanitize_filename(&name))
}

fn split_disposition_params(raw: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut start = 0usize;

    for (idx, ch) in raw.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            ';' if !in_quotes => {
                parts.push(&raw[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= raw.len() {
        parts.push(&raw[start..]);
    }
    parts
}

fn unquote_header_value(val: &str) -> String {
    let trimmed = val.trim();
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

fn decode_rfc5987(raw: &str) -> Option<String> {
    let unquoted = unquote_header_value(raw);
    let mut parts = unquoted.splitn(3, '\'');
    let charset = parts.next()?.trim();
    let _lang = parts.next()?;
    let encoded = parts.next()?;
    if !charset.eq_ignore_ascii_case("utf-8") && !charset.eq_ignore_ascii_case("utf8") {
        return None;
    }
    Some(percent_decode_str(encoded).decode_utf8_lossy().into_owned())
}

/// Derives a safe filename from a URL path segment as a fallback when no `Content-Disposition` exists.
/// Returns `None` when the trailing segment looks like an authorization token or immediately follows
/// an auth marker segment (for example `/token/<secret>`).
pub fn filename_from_url(url: &Url) -> Option<String> {
    let segs: Vec<&str> = url.path_segments()?.collect();
    let last = *segs.last()?;
    if last.is_empty() {
        return None;
    }
    if segs.len() >= 2 && crate::redact::is_auth_marker_segment(segs[segs.len() - 2]) {
        return None;
    }
    let decoded = percent_decode_str(last).decode_utf8_lossy();
    if crate::redact::is_probable_token_segment(&decoded) {
        return None;
    }
    sanitize_filename(&decoded)
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "CLOCK$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Sanitizes an untrusted filename into a single cross-platform-safe basename.
pub fn sanitize_filename(raw: &str) -> Option<String> {
    let base = raw.rsplit(['/', '\\']).next()?.trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let mut name = cleaned.trim().trim_end_matches(['.', ' ']).to_string();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    if is_windows_reserved_name(&name) {
        name.insert(0, '_');
    }
    // Cap length at 200 bytes while preserving the extension (incl. compound .tar.*).
    if name.len() > 200 {
        let lower = name.to_ascii_lowercase();
        let ext_start = [".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst"]
            .into_iter()
            .find(|ext| lower.ends_with(ext))
            .map(|ext| name.len() - ext.len())
            .or_else(|| name.rfind('.'));
        if let Some(dot) = ext_start {
            let ext = &name[dot..];
            if ext.len() < 32 {
                let keep = 200 - ext.len();
                let mut stem = name[..dot].to_string();
                while stem.len() > keep {
                    stem.pop();
                }
                let trimmed_stem = stem.trim_end_matches(['.', ' ']);
                name = format!("{trimmed_stem}{ext}");
            } else {
                while name.len() > 200 {
                    name.pop();
                }
            }
        } else {
            while name.len() > 200 {
                name.pop();
            }
        }
    }
    let final_name = name.trim().trim_end_matches(['.', ' ']);
    if final_name.is_empty() || final_name == "." || final_name == ".." {
        None
    } else {
        Some(final_name.to_string())
    }
}

/// Safely joins `filename` inside `base_dir`, defending against path traversal and
/// symlink escapes, and applies `conflict_mode`.
///
/// Returns `Ok(None)` when `conflict_mode == ConflictMode::Skip` and the file already exists.
pub fn resolve_safe_output_path(
    base_dir: &Path,
    filename: &str,
    conflict_mode: ConflictMode,
) -> std::io::Result<Option<PathBuf>> {
    let safe_name = sanitize_filename(filename)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid filename"))?;
    let name_path = Path::new(&safe_name);
    if name_path.components().count() != 1
        || !matches!(name_path.components().next(), Some(Component::Normal(_)))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "filename must be a single normal path component",
        ));
    }

    std::fs::create_dir_all(base_dir)?;
    let canon_base = std::fs::canonicalize(base_dir)?;
    let candidate = canon_base.join(&safe_name);
    ensure_no_symlink_escape(&canon_base, &candidate)?;

    if !candidate.exists() {
        return Ok(Some(candidate));
    }

    match conflict_mode {
        ConflictMode::Overwrite => Ok(Some(candidate)),
        ConflictMode::Skip => Ok(None),
        ConflictMode::AutoRename => {
            let (stem, ext) = match safe_name.rfind('.') {
                Some(idx) if idx > 0 => (&safe_name[..idx], &safe_name[idx..]),
                _ => (safe_name.as_str(), ""),
            };
            for n in 1..=10_000u32 {
                let alt = canon_base.join(format!("{stem} ({n}){ext}"));
                if !alt.exists() {
                    ensure_no_symlink_escape(&canon_base, &alt)?;
                    return Ok(Some(alt));
                }
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not find unused filename after 10000 attempts",
            ))
        }
    }
}

fn ensure_no_symlink_escape(canon_base: &Path, candidate: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(candidate)
        && meta.file_type().is_symlink()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write through a symlink",
        ));
    }
    if candidate.parent() != Some(canon_base) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "resolved output path escaped download directory",
        ));
    }
    Ok(())
}

/// Simple category auto-sorting based on file extension.
pub fn category_for_filename(filename: &str) -> &'static str {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "m4v" => "Video",
        "mp3" | "flac" | "ogg" | "opus" | "wav" | "m4a" | "aac" => "Music",
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "zst" | "bz2" => "Compressed",
        "exe" | "msi" | "appimage" | "deb" | "rpm" | "apk" | "dmg" => "Programs",
        "pdf" | "doc" | "docx" | "epub" | "txt" | "md" | "csv" | "xlsx" => "Documents",
        "iso" | "img" => "DiskImages",
        _ => "General",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_case_insensitive_and_bounds_checked() {
        assert_eq!(
            parse_content_range("bytes 0-99/1000"),
            Some(ContentRange::Range {
                start: 0,
                end: 99,
                total: Some(1000)
            })
        );
        assert_eq!(
            parse_content_range("BYTES 10-19/*"),
            Some(ContentRange::Range {
                start: 10,
                end: 19,
                total: None
            })
        );
        assert_eq!(
            parse_content_range("Bytes */512"),
            Some(ContentRange::Unsatisfied { total: 512 })
        );
        assert_eq!(parse_content_range("bytes 20-10/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("items 0-10/100"), None);
    }

    #[test]
    fn content_disposition_prefers_rfc5987() {
        let header = r#"attachment; filename="fallback.zip"; filename*=UTF-8''hello%20world%20%E2%9C%93.zip"#;
        assert_eq!(
            parse_content_disposition(header).as_deref(),
            Some("hello world ✓.zip")
        );
        assert_eq!(
            parse_content_disposition(r#"attachment; filename="../../evil:name.bin""#).as_deref(),
            Some("evil_name.bin")
        );
    }

    #[test]
    fn if_range_follows_rfc9110_strictly() {
        let lm = "Wed, 21 Oct 2015 07:28:00 GMT";
        let server_date = "Wed, 21 Oct 2015 07:29:00 GMT";

        // Strong ETag -> used.
        assert_eq!(
            select_if_range(Some("\"abc\""), Some(lm), Some(server_date)).as_deref(),
            Some("\"abc\"")
        );
        // Weak ETag -> MUST NOT send If-Range or fall back to Last-Modified!
        assert_eq!(
            select_if_range(Some("W/\"abc\""), Some(lm), Some(server_date)),
            None
        );
        // No ETag, strong Last-Modified (>= 1 s older than server Date) -> used.
        assert_eq!(
            select_if_range(None, Some(lm), Some(server_date)).as_deref(),
            Some(lm)
        );
        // No ETag, Last-Modified equal to server Date -> weak date, omit.
        assert_eq!(select_if_range(None, Some(lm), Some(lm)), None);
    }

    #[test]
    fn sanitize_filename_handles_reserved_names_and_length() {
        assert_eq!(sanitize_filename("CON.txt").as_deref(), Some("_CON.txt"));
        assert_eq!(sanitize_filename("lpt9").as_deref(), Some("_lpt9"));
        assert_eq!(sanitize_filename("a.bin... ").as_deref(), Some("a.bin"));
        assert_eq!(sanitize_filename(".."), None);

        let long = format!("{}.tar.gz", "a".repeat(250));
        let sanitized = sanitize_filename(&long).unwrap();
        assert!(sanitized.len() <= 200);
        assert!(sanitized.ends_with(".tar.gz"));
    }

    #[test]
    fn filename_from_url_ignores_path_tokens() {
        let token_tail = Url::parse("https://cdn.example.com/token/myshortsecret").unwrap();
        assert_eq!(filename_from_url(&token_tail), None);

        let hex_tail = Url::parse(
            "https://cdn.example.com/dl/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
        )
        .unwrap();
        assert_eq!(filename_from_url(&hex_tail), None);

        let normal = Url::parse("https://cdn.example.com/releases/afflux-0.1.0.zip").unwrap();
        assert_eq!(
            filename_from_url(&normal).as_deref(),
            Some("afflux-0.1.0.zip")
        );
    }

    #[test]
    fn resolve_safe_output_path_auto_renames_and_skips() {
        let dir = tempfile::tempdir().unwrap();
        let first = resolve_safe_output_path(dir.path(), "test.bin", ConflictMode::AutoRename)
            .unwrap()
            .unwrap();
        std::fs::write(&first, b"x").unwrap();

        let renamed = resolve_safe_output_path(dir.path(), "test.bin", ConflictMode::AutoRename)
            .unwrap()
            .unwrap();
        assert!(renamed.file_name().unwrap().to_string_lossy() == "test (1).bin");

        let skipped = resolve_safe_output_path(dir.path(), "test.bin", ConflictMode::Skip).unwrap();
        assert!(skipped.is_none());
    }
}
