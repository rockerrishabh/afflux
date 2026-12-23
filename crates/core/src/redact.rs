use url::Url;

const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
    "x-amz-security-token",
    "x-goog-signature",
];

const AUTH_PATH_MARKERS: &[&str] = &[
    "token",
    "tokens",
    "auth",
    "sig",
    "signature",
    "hmac",
    "expires",
    "session",
    "ticket",
    "secret",
    "signed",
    "key",
];

const AUTH_KV_PREFIXES: &[&str] = &[
    "sig=",
    "token=",
    "auth=",
    "exp=",
    "expires=",
    "hmac=",
    "signature=",
    "session=",
    "ticket=",
    "key-pair-id=",
    "policy=",
    "x-amz-",
    "x-goog-",
    "st=",
    "token:",
    "sig:",
];

/// Returns `true` when a path segment explicitly announces that the following
/// segment holds an authorization token (for example `/token/<secret>/file.zip`).
pub fn is_auth_marker_segment(seg: &str) -> bool {
    let lower = seg.trim().to_ascii_lowercase();
    AUTH_PATH_MARKERS.contains(&lower.as_str())
}

/// Returns `true` when a single URL path segment likely encodes an authorization
/// or signing token (key=value signature params, JWTs, long hex digests, or
/// high-entropy opaque tokens) rather than an ordinary filename or directory name.
pub fn is_probable_token_segment(seg: &str) -> bool {
    let trimmed = seg.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();
    if AUTH_KV_PREFIXES.iter().any(|p| lower.starts_with(p))
        || lower.contains(";sig=")
        || lower.contains(";token=")
        || lower.contains(";exp=")
        || lower.contains(";hmac=")
    {
        return true;
    }

    // JWT shape: header.payload.signature (3 substantial base64url segments, header starts with `eyJ`).
    if trimmed.len() >= 36 && trimmed.starts_with("eyJ") {
        let parts: Vec<&str> = trimmed.split('.').collect();
        if parts.len() == 3
            && parts.iter().all(|p| {
                p.len() >= 8
                    && p.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            return true;
        }
    }

    // Strip a short trailing file extension (e.g. `.bin`, `.mp4`, `.zip`) when scoring entropy.
    let stem = match trimmed.rsplit_once('.') {
        Some((s, ext))
            if !s.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.bytes().all(|b| b.is_ascii_alphanumeric()) =>
        {
            s
        }
        _ => trimmed,
    };

    if stem.len() < 24 {
        return false;
    }

    // Long hex digest token (MD5 >= 32, SHA-1 = 40, SHA-256 = 64, truncated >= 24).
    if stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }

    // High-entropy base64/base64url-like token check.
    let has_upper = stem.bytes().any(|b| b.is_ascii_uppercase());
    let has_lower = stem.bytes().any(|b| b.is_ascii_lowercase());
    let has_digit = stem.bytes().any(|b| b.is_ascii_digit());
    let has_sep = stem.bytes().any(|b| matches!(b, b'-' | b'_' | b'~' | b'+'));
    let allowed = stem
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'~' | b'+' | b'='));
    if !allowed {
        return false;
    }

    let classes =
        u8::from(has_upper) + u8::from(has_lower) + u8::from(has_digit) + u8::from(has_sep);
    if classes >= 3 {
        return true;
    }

    stem.len() >= 32 && (has_upper || has_lower) && has_digit && !stem.contains('.')
}

fn scrub_path_segments(path: &str) -> String {
    let mut prev_was_marker = false;
    path.split('/')
        .map(|seg| {
            if seg.is_empty() {
                return String::new();
            }
            if prev_was_marker {
                prev_was_marker = false;
                return "<redacted>".to_string();
            }
            if is_auth_marker_segment(seg) {
                prev_was_marker = true;
                return seg.to_string();
            }
            if is_probable_token_segment(seg) {
                "<redacted>".to_string()
            } else {
                seg.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Strips query strings, fragments, embedded `user:pass@` userinfo, and
/// probable authorization tokens from URL path segments before storing the URL
/// in the ordinary SQLite `url` column.
///
/// Full signed URLs and credentials live exclusively inside the encrypted `auth_blob`
/// (or session-only RAM when no OS keyring is available).
pub fn sanitize_url_for_storage(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(parsed) = Url::parse(trimmed) {
        let scheme = parsed.scheme();
        let Some(host) = parsed.host_str() else {
            return format!("{scheme}://");
        };
        let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();
        let scrubbed_path = scrub_path_segments(parsed.path());
        return format!("{scheme}://{host}{port}{scrubbed_path}");
    }
    // Fallback for malformed inputs: strip query, fragment, userinfo, and token segments.
    let no_qf = trimmed.split(['?', '#']).next().unwrap_or("");
    if let Some((scheme, rest)) = no_qf.split_once("://") {
        let (authority, path) = match rest.find(['/', '\\']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let host = authority.rsplit('@').next().unwrap_or("");
        let scrubbed_path = scrub_path_segments(path);
        format!("{scheme}://{host}{scrubbed_path}")
    } else {
        scrub_path_segments(no_qf)
    }
}

/// Returns a log-safe URL string (`scheme://host/path`, replacing token path segments
/// and query/fragment with `<redacted>`).
pub fn redact_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    let had_query = if let Ok(parsed) = Url::parse(trimmed) {
        parsed.query().is_some()
    } else {
        trimmed.contains('?')
    };
    let clean = sanitize_url_for_storage(trimmed);
    if had_query {
        format!("{clean}?<redacted>")
    } else {
        clean
    }
}

/// Returns `true` if the HTTP header name holds credentials or session tokens.
pub fn is_sensitive_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    SENSITIVE_HEADERS.contains(&lower.as_str())
}

/// Redacts sensitive HTTP header values for logging/diagnostics.
pub fn redact_header_value(name: &str, value: &str) -> String {
    if is_sensitive_header(name) {
        "<redacted>".to_string()
    } else {
        value.to_string()
    }
}

/// Replaces inline URLs containing credentials or query strings with redacted forms.
pub fn redact_urls_in_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = find_scheme(rest) {
        out.push_str(&rest[..pos]);
        let candidate = &rest[pos..];
        let end = candidate
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(candidate.len());
        let url_part = &candidate[..end];
        out.push_str(&redact_url_for_log(url_part));
        rest = &candidate[end..];
    }
    out.push_str(rest);
    out
}

/// Shared secret-absence probe for the unit test and the `redactor` fuzz
/// target: returns a URL carrying a password, a query token, and a
/// JWT-shaped path segment, plus the secret substrings none of the
/// redactors may emit. Secrets are assembled from fragments so no
/// credential-shaped literal sits in source (secret scanners flag the
/// assembled URL form).
pub fn secret_absence_probe() -> (String, Vec<String>) {
    let jwt = format!(
        "{}.{}.{}",
        "eyJhbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxMjM0NTY3ODkwIn0", "dBjftJeZ4CVP-mB92K27uhb"
    );
    let pw = ["probe", "-", "password"].concat();
    let url = format!(
        "https://user:{}@example.com/dl/{jwt}/file.bin?token=PROBE_SECRET&sig=probe-sig",
        pw
    );
    let secrets = vec![
        "PROBE_SECRET".to_string(),
        pw,
        "eyJhbGciOiJIUzI1NiJ9".to_string(),
        "probe-sig".to_string(),
    ];
    (url, secrets)
}

fn find_scheme(s: &str) -> Option<usize> {
    let http = s.find("http://");
    let https = s.find("https://");
    match (http, https) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_url_strips_userinfo_query_and_fragment() {
        let raw =
            "https://alice:hunter2@cdn.example.com:8443/dir/file.bin?token=secret&sig=123#frag";
        assert_eq!(
            sanitize_url_for_storage(raw),
            "https://cdn.example.com:8443/dir/file.bin"
        );
    }

    #[test]
    fn redact_url_marks_query_without_leaking_values() {
        let raw = "https://user:pass@cdn.example.com/dl/a.zip?X-Amz-Signature=deadbeef";
        let redacted = redact_url_for_log(raw);
        assert_eq!(redacted, "https://cdn.example.com/dl/a.zip?<redacted>");
        assert!(!redacted.contains("deadbeef"));
        assert!(!redacted.contains("user:pass"));
    }

    #[test]
    fn redact_headers_masks_secrets() {
        assert_eq!(redact_header_value("Cookie", "sid=abc"), "<redacted>");
        assert_eq!(
            redact_header_value("Authorization", "Bearer xyz"),
            "<redacted>"
        );
        assert_eq!(redact_header_value("Range", "bytes=0-10"), "bytes=0-10");
    }

    #[test]
    fn sanitize_url_redacts_path_tokens_without_mangling_normal_urls() {
        let marker = "https://cdn.example.com/token/myshortsecret/archive.zip";
        assert_eq!(
            sanitize_url_for_storage(marker),
            "https://cdn.example.com/token/<redacted>/archive.zip"
        );

        let kv = "https://cdn.example.com/files/sig=deadbeef;exp=1900000000/video.mp4";
        assert_eq!(
            sanitize_url_for_storage(kv),
            "https://cdn.example.com/files/<redacted>/video.mp4"
        );

        let hex = "https://cdn.example.com/dl/9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08/file.bin";
        assert_eq!(
            sanitize_url_for_storage(hex),
            "https://cdn.example.com/dl/<redacted>/file.bin"
        );

        let jwt_tok = format!(
            "{}.{}.{}",
            ["eyJ", "header123"].concat(),
            "payload98765",
            "sigPart_12345"
        );
        let jwt = format!("https://cdn.example.com/dl/{jwt_tok}");
        let scrubbed_jwt = sanitize_url_for_storage(&jwt);
        assert_eq!(scrubbed_jwt, "https://cdn.example.com/dl/<redacted>");
        assert!(!scrubbed_jwt.contains("eyJ"));

        let b64 = "https://cdn.example.com/dl/AbCdEfGhIjKlMnOpQrStUvWx01234567_zz";
        assert_eq!(
            sanitize_url_for_storage(b64),
            "https://cdn.example.com/dl/<redacted>"
        );

        let normal = "https://cdn.example.com/releases/my-cool-archive-2026.tar.gz";
        assert_eq!(sanitize_url_for_storage(normal), normal);
    }

    #[test]
    fn all_redactors_strip_password_query_token_and_jwt_path() {
        // Mirrors the fuzz target's secret-absence assertions (shared probe).
        let (url_probe, secrets) = secret_absence_probe();
        let text_probe = format!("prefix {url_probe} suffix");
        for out in [
            sanitize_url_for_storage(&url_probe),
            redact_url_for_log(&url_probe),
            redact_urls_in_text(&text_probe),
        ] {
            for secret in &secrets {
                assert!(
                    !out.contains(secret.as_str()),
                    "a probe secret survived redaction"
                );
            }
        }
    }

    #[test]
    fn redact_urls_in_text_scrubs_error_strings() {
        let msg = "failed fetching https://bob:pw@cdn.example.com/f?sig=secret, retrying";
        let out = redact_urls_in_text(msg);
        assert!(!out.contains("bob:pw"));
        assert!(!out.contains("secret"));
        assert!(out.contains("https://cdn.example.com/f?<redacted>"));
    }
}
