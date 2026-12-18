use crate::http::{EngineError, extract_identity, parse_content_range};
use afflux_domain::http::RepresentationIdentity;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
use std::time::Duration;

/// Preferred IP family for outbound connections. `V4`/`V6` pin the
/// local bind address (0.0.0.0 / ::), which makes the connector prefer
/// (and fall back within) that family; `Any` uses OS defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IpFamily {
    #[default]
    Any,
    V4,
    V6,
}

impl IpFamily {
    /// Parses `ipv4` / `ipv6` / `any` (case-insensitive); anything else
    /// (including empty) maps to `Any`.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "ipv4" | "4" => Self::V4,
            "ipv6" | "6" => Self::V6,
            _ => Self::Any,
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::V4 => "ipv4",
            Self::V6 => "ipv6",
        }
    }
}

/// On Android, reqwest's rustls backend uses rustls-platform-verifier,
/// which panics on first use until initialized with a JNI `Context` we
/// don't have at this layer. Preconfigure TLS with bundled WebPKI roots
/// instead (no initialization needed); other platforms keep the system
/// trust store via the platform verifier.
fn apply_tls(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    #[cfg(target_os = "android")]
    {
        match android_client_config() {
            Ok(config) => return builder.use_preconfigured_tls(config),
            Err(e) => {
                eprintln!(
                    "warning: Android WebPKI TLS config unavailable ({e}); using platform verifier"
                );
            }
        }
    }
    builder
}

#[cfg(target_os = "android")]
fn android_client_config() -> Result<rustls::ClientConfig, String> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if roots.is_empty() {
        return Err("no WebPKI root certificates loaded".to_owned());
    }
    Ok(
        rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
}

fn apply_proxy(
    builder: reqwest::ClientBuilder,
    proxy_url: Option<&str>,
    ip_family: IpFamily,
) -> Result<reqwest::ClientBuilder, reqwest::Error> {
    let builder = match proxy_url.map(str::trim).filter(|p| !p.is_empty()) {
        Some(proxy) => builder.proxy(reqwest::Proxy::all(proxy)?),
        None => builder,
    };
    let local_address = match ip_family {
        IpFamily::Any => None,
        IpFamily::V4 => Some(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
        IpFamily::V6 => Some(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)),
    };
    Ok(builder.local_address(local_address))
}

/// ALPN-negotiated HTTP/2 client (falls back to HTTP/1.1 per-connection when
/// the server does not offer h2). Used only when a server explicitly rejects
/// HTTP/1.1 (505) or when `DownloadOptions::force_http2` is set — segmented
/// transfers stay HTTP/1.1-first by default.
pub fn build_http2_client() -> Result<reqwest::Client, reqwest::Error> {
    build_http2_client_with(None, IpFamily::Any)
}

pub fn build_http2_client_with(
    proxy_url: Option<&str>,
    ip_family: IpFamily,
) -> Result<reqwest::Client, reqwest::Error> {
    apply_proxy(
        apply_tls(
            reqwest::Client::builder()
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .connect_timeout(Duration::from_secs(30)),
        ),
        proxy_url,
        ip_family,
    )?
    .build()
}

pub fn build_http1_client() -> Result<reqwest::Client, reqwest::Error> {
    build_http1_client_with(None, IpFamily::Any)
}

pub fn build_http1_client_with(
    proxy_url: Option<&str>,
    ip_family: IpFamily,
) -> Result<reqwest::Client, reqwest::Error> {
    apply_proxy(
        apply_tls(
            reqwest::Client::builder()
                .http1_only()
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .connect_timeout(Duration::from_secs(30)),
        ),
        proxy_url,
        ip_family,
    )?
    .build()
}

/// Applies user request headers to a request builder, silently skipping
/// pairs that fail validation (parsing at the config edge rejects them;
/// this is defense-in-depth for direct API callers).
pub(crate) fn apply_request_headers(
    mut req: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            reqwest::header::HeaderName::try_from(name.as_str()),
            reqwest::header::HeaderValue::try_from(value.as_str()),
        ) {
            req = req.header(name, value);
        }
    }
    req
}

/// Headers callers must never inject through transport options: they are
/// owned by the transfer engine (range negotiation, framing, identity).
const FORBIDDEN_REQUEST_HEADERS: &[&str] = &[
    "range",
    "if-range",
    "host",
    "content-length",
    "accept-encoding",
    "transfer-encoding",
    "connection",
];

/// Parses a JSON array of `[name, value]` string pairs (the
/// `AFFLUX_REQUEST_HEADERS` env format) with header-name/value validation.
/// Returns the validated pairs; header values are never logged by callers.
pub fn parse_header_pairs_json(value: &str) -> Result<Vec<(String, String)>, String> {
    let pairs: Vec<(String, String)> =
        serde_json::from_str(value).map_err(|e| format!("invalid request headers JSON: {e}"))?;
    for (name, val) in &pairs {
        let lowered = name.trim().to_ascii_lowercase();
        if FORBIDDEN_REQUEST_HEADERS.contains(&lowered.as_str()) {
            return Err(format!("request header '{name}' is engine-managed"));
        }
        reqwest::header::HeaderName::try_from(name.trim())
            .map_err(|_| format!("invalid request header name: '{name}'"))?;
        reqwest::header::HeaderValue::try_from(val.as_str())
            .map_err(|_| format!("invalid value for request header '{name}'"))?;
    }
    Ok(pairs)
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub identity: RepresentationIdentity,
    pub accepts_ranges: bool,
    pub filename_hint: Option<String>,
    pub final_url: String,
    /// Server explicitly rejected HTTP/1.1 (505); transfers should use HTTP/2.
    pub requires_http2: bool,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn filename_from_disposition(value: &str) -> Option<String> {
    let mut fallback = None;
    for part in value.split(';') {
        let part = part.trim();
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let raw = &part[part.len() - rest.len()..];
            let encoded = raw.trim().trim_matches('"');
            // RFC 5987: charset'lang'value
            let encoded = encoded.splitn(3, '\'').last().unwrap_or(encoded);
            return Some(percent_decode(encoded)).filter(|v| !v.is_empty());
        }
        if let Some(rest) = lower.strip_prefix("filename=") {
            let raw = &part[part.len() - rest.len()..];
            fallback = Some(raw.trim().trim_matches('"').to_owned());
        }
    }
    fallback.filter(|v| !v.is_empty())
}

fn filename_hint(headers: &reqwest::header::HeaderMap, final_url: &str) -> Option<String> {
    if let Some(cd) = headers
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        && let Some(name) = filename_from_disposition(cd)
    {
        return Some(name);
    }
    let parsed = url::Url::parse(final_url).ok()?;
    parsed
        .path_segments()?
        .rev()
        .find(|s| !s.is_empty())
        .map(percent_decode)
        .filter(|v| !v.is_empty())
}

async fn probe_via_get(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<ProbeResult, EngineError> {
    // Fallback for servers rejecting HEAD (405/501): a 1-byte ranged GET
    // reveals identity + range support without transferring the body.
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        apply_request_headers(client.get(url), headers)
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, "bytes=0-0")
            .send(),
    )
    .await
    .map_err(|_| EngineError::Stalled(Duration::from_secs(30)))??;
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let final_url = resp.url().to_string();
    let hint = filename_hint(&headers, &final_url);
    let cr_total = headers
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_content_range(v).map(|(_, _, total)| total))
        .or_else(|| {
            headers
                .get(CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|t| t.trim().parse::<u64>().ok())
        });
    match status {
        206 => Ok(ProbeResult {
            identity: extract_identity(&headers, cr_total),
            accepts_ranges: true,
            filename_hint: hint,
            final_url,
            requires_http2: false,
        }),
        200 => Ok(ProbeResult {
            identity: extract_identity(&headers, None),
            accepts_ranges: false,
            filename_hint: hint,
            final_url,
            requires_http2: false,
        }),
        416 => Ok(ProbeResult {
            identity: extract_identity(&headers, cr_total),
            accepts_ranges: true,
            filename_hint: hint,
            final_url,
            requires_http2: false,
        }),
        other => Err(EngineError::UnexpectedStatus(other)),
    }
}

fn probe_result_from_response(resp: &reqwest::Response, requires_http2: bool) -> ProbeResult {
    let accepts_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
    ProbeResult {
        identity: extract_identity(resp.headers(), None),
        accepts_ranges,
        filename_hint: filename_hint(resp.headers(), resp.url().as_str()),
        final_url: resp.url().to_string(),
        requires_http2,
    }
}

async fn head_probe(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<reqwest::Response, EngineError> {
    Ok(tokio::time::timeout(
        Duration::from_secs(30),
        apply_request_headers(client.head(url), headers)
            .header(ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await
    .map_err(|_| EngineError::Stalled(Duration::from_secs(30)))??)
}

pub async fn probe(client: &reqwest::Client, url: &str) -> Result<ProbeResult, EngineError> {
    probe_with(client, url, &[], None, IpFamily::Any).await
}

/// Like [`probe`], but sends caller request headers (e.g. Authorization)
/// on probe requests — many authenticated endpoints reject unauthenticated
/// HEAD/range probes even when the transfer itself would be authorized.
/// `proxy_url` configures the internally-built HTTP/2 retry client so the
/// 505 fallback stays on the same transport profile as `client`.
pub async fn probe_with(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    proxy_url: Option<&str>,
    ip_family: IpFamily,
) -> Result<ProbeResult, EngineError> {
    let resp = head_probe(client, url, headers).await?;
    let status = resp.status().as_u16();
    if status == 505 {
        // Explicit HTTP/1.1 rejection: retry once over ALPN-negotiated HTTP/2.
        drop(resp);
        let h2 = build_http2_client_with(proxy_url, ip_family)?;
        let resp2 = head_probe(&h2, url, headers).await?;
        let status2 = resp2.status().as_u16();
        if status2 == 505 {
            return Err(EngineError::UnexpectedStatus(505));
        }
        if status2 == 405 || status2 == 501 {
            drop(resp2);
            let mut via_get = probe_via_get(&h2, url, headers).await?;
            via_get.requires_http2 = true;
            return Ok(via_get);
        }
        if !resp2.status().is_success() {
            return Err(EngineError::UnexpectedStatus(status2));
        }
        return Ok(probe_result_from_response(&resp2, true));
    }
    if status == 405 || status == 501 {
        drop(resp);
        return probe_via_get(client, url, headers).await;
    }
    if !resp.status().is_success() {
        return Err(EngineError::UnexpectedStatus(status));
    }
    Ok(probe_result_from_response(&resp, false))
}

pub(crate) fn effective_client<'a>(
    base: &'a reqwest::Client,
    storage: &'a mut Option<reqwest::Client>,
    probed: &ProbeResult,
    force_http2: bool,
    proxy_url: Option<&str>,
    ip_family: IpFamily,
) -> Result<&'a reqwest::Client, EngineError> {
    if force_http2 || probed.requires_http2 {
        if storage.is_none() {
            *storage = Some(build_http2_client_with(proxy_url, ip_family)?);
        }
        Ok(storage.as_ref().expect("h2 client just built"))
    } else {
        Ok(base)
    }
}
