use url::Url;

/// Structured URL redaction removing userinfo, query strings, and fragments (`SEC-03`).
#[must_use]
pub fn redact_url(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return "<invalid-url-redacted>".to_owned();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.into()
}

/// Redacts sensitive HTTP header values for structured logging.
#[must_use]
pub fn redact_header_value(name: &str, value: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key"
    ) {
        "<redacted>".to_owned()
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate9_redacts_credentials_queries_and_sensitive_headers() {
        assert_eq!(
            redact_url("https://user:pass@cdn.example.com/video.mp4?token=secret#frag"),
            "https://cdn.example.com/video.mp4"
        );
        assert_eq!(
            redact_header_value("Authorization", "Bearer xyz"),
            "<redacted>"
        );
        assert_eq!(redact_header_value("Cookie", "sid=123"), "<redacted>");
        assert_eq!(
            redact_header_value("Content-Type", "video/mp4"),
            "video/mp4"
        );
    }
}
