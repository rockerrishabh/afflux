use crate::http::{EngineError, extract_identity, parse_content_range};
use afflux_domain::http::RepresentationIdentity;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, RANGE};
use std::time::Duration;

/// ALPN-negotiated HTTP/2 client (falls back to HTTP/1.1 per-connection when
/// the server does not offer h2). Used only when a server explicitly rejects
/// HTTP/1.1 (505) or when `DownloadOptions::force_http2` is set — segmented
/// transfers stay HTTP/1.1-first by default.
pub fn build_http2_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .connect_timeout(Duration::from_secs(30))
        .build()
}

pub fn build_http1_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .http1_only()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .connect_timeout(Duration::from_secs(30))
        .build()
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

async fn probe_via_get(client: &reqwest::Client, url: &str) -> Result<ProbeResult, EngineError> {
    // Fallback for servers rejecting HEAD (405/501): a 1-byte ranged GET
    // reveals identity + range support without transferring the body.
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .get(url)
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

async fn head_probe(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, EngineError> {
    Ok(tokio::time::timeout(
        Duration::from_secs(30),
        client.head(url).header(ACCEPT_ENCODING, "identity").send(),
    )
    .await
    .map_err(|_| EngineError::Stalled(Duration::from_secs(30)))??)
}

pub async fn probe(client: &reqwest::Client, url: &str) -> Result<ProbeResult, EngineError> {
    let resp = head_probe(client, url).await?;
    let status = resp.status().as_u16();
    if status == 505 {
        // Explicit HTTP/1.1 rejection: retry once over ALPN-negotiated HTTP/2.
        drop(resp);
        let h2 = build_http2_client()?;
        let resp2 = head_probe(&h2, url).await?;
        let status2 = resp2.status().as_u16();
        if status2 == 505 {
            return Err(EngineError::UnexpectedStatus(505));
        }
        if status2 == 405 || status2 == 501 {
            drop(resp2);
            let mut via_get = probe_via_get(&h2, url).await?;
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
        return probe_via_get(client, url).await;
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
) -> Result<&'a reqwest::Client, EngineError> {
    if force_http2 || probed.requires_http2 {
        if storage.is_none() {
            *storage = Some(build_http2_client()?);
        }
        Ok(storage.as_ref().expect("h2 client just built"))
    } else {
        Ok(base)
    }
}
