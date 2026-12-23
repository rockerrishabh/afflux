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

/// Strips query strings, fragments, and embedded `user:pass@` userinfo from a URL
/// before storing it in the ordinary SQLite `url` column.
///
/// Full signed URLs and credentials live exclusively inside the encrypted `auth_blob`
/// (or session-only RAM when no OS keyring is available).
pub fn sanitize_url_for_storage(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.to_string();
    }
    // Fallback for malformed inputs: strip query, fragment, and leading userinfo if present.
    let no_qf = trimmed.split(['?', '#']).next().unwrap_or("");
    if let Some((scheme, rest)) = no_qf.split_once("://") {
        let (authority, path) = match rest.find(['/', '\\']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        let host = authority.rsplit('@').next().unwrap_or("");
        format!("{scheme}://{host}{path}")
    } else {
        no_qf.to_string()
    }
}

/// Returns a log-safe URL string (`scheme://host/path`, replacing query/fragment with `<redacted>`).
pub fn redact_url_for_log(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = Url::parse(trimmed) {
        let had_query = parsed.query().is_some();
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        let mut out = parsed.to_string();
        if had_query {
            out.push_str("?<redacted>");
        }
        return out;
    }
    let clean = sanitize_url_for_storage(trimmed);
    if trimmed.contains('?') {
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
    fn redact_urls_in_text_scrubs_error_strings() {
        let msg = "failed fetching https://bob:pw@cdn.example.com/f?sig=secret, retrying";
        let out = redact_urls_in_text(msg);
        assert!(!out.contains("bob:pw"));
        assert!(!out.contains("secret"));
        assert!(out.contains("https://cdn.example.com/f?<redacted>"));
    }
}
