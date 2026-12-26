//! Concurrency-capped, cancellable LinkGrabber availability probing.
//!
//! Sends `HEAD` (falling back to `GET` with `Range: bytes=0-0` on `405`/`501`/`403`)
//! without downloading file bodies, honoring proxy settings and strict redirect limits.

use crate::error::CoreError;
use crate::http_parse::{filename_from_url, parse_content_disposition, sanitize_filename};
use crate::redact::{redact_urls_in_text, sanitize_url_for_storage};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use url::Url;

const MAX_PROBE_REDIRECTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkAvailability {
    Unknown,
    Checking,
    Online,
    Offline,
}

impl LinkAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Checking => "checking",
            Self::Online => "online",
            Self::Offline => "offline",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "checking" => Self::Checking,
            "online" => Self::Online,
            "offline" => Self::Offline,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProbeTarget {
    pub id: u64,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct LinkProbeOutcome {
    pub id: u64,
    pub availability: LinkAvailability,
    pub total_bytes: Option<u64>,
    pub mime_type: Option<String>,
    pub filename: Option<String>,
    pub error_message: Option<String>,
}

/// Builds a probe HTTP/1.1 client with manual redirects and optional proxy.
pub fn build_probe_client(proxy_url: Option<&str>) -> Result<Client, CoreError> {
    let mut builder = Client::builder()
        .http1_only()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .user_agent(concat!("afflux/", env!("CARGO_PKG_VERSION")));
    if let Some(raw) = proxy_url.map(str::trim).filter(|s| !s.is_empty()) {
        let proxy = reqwest::Proxy::all(raw)
            .map_err(|_| CoreError::InvalidRequest("invalid proxy URL".into()))?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|e| CoreError::from_reqwest(&e))
}

/// Probes a single URL without downloading its body.
pub async fn probe_single_link(client: &Client, target: &ProbeTarget) -> LinkProbeOutcome {
    let Ok(parsed) = Url::parse(target.url.trim()) else {
        return LinkProbeOutcome {
            id: target.id,
            availability: LinkAvailability::Offline,
            total_bytes: None,
            mime_type: None,
            filename: None,
            error_message: Some("invalid URL".into()),
        };
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return LinkProbeOutcome {
            id: target.id,
            availability: LinkAvailability::Offline,
            total_bytes: None,
            mime_type: None,
            filename: None,
            error_message: Some("unsupported URL scheme".into()),
        };
    }

    match send_head_with_fallback(client, parsed).await {
        Ok(resp) => {
            let status = resp.status();
            let final_url = resp.url().clone();
            let headers = resp.headers().clone();
            // Drop response immediately without reading any body bytes.
            drop(resp);

            let availability = if status.is_success() || status == StatusCode::PARTIAL_CONTENT {
                LinkAvailability::Online
            } else if matches!(
                status,
                StatusCode::NOT_FOUND | StatusCode::GONE | StatusCode::BAD_REQUEST
            ) {
                LinkAvailability::Offline
            } else {
                LinkAvailability::Unknown
            };
            let total_bytes = parse_total_size_from_headers(&headers);
            let mime_type = headers
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.split(';').next().unwrap_or(s).trim().to_string())
                .filter(|s| !s.is_empty());
            let filename = headers
                .get(reqwest::header::CONTENT_DISPOSITION)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_disposition)
                .and_then(|n| sanitize_filename(&n))
                .or_else(|| filename_from_url(&final_url));
            let error_message = if availability == LinkAvailability::Offline {
                Some(format!("HTTP {}", status.as_u16()))
            } else {
                None
            };
            LinkProbeOutcome {
                id: target.id,
                availability,
                total_bytes,
                mime_type,
                filename,
                error_message,
            }
        }
        Err(err) => LinkProbeOutcome {
            id: target.id,
            availability: LinkAvailability::Unknown,
            total_bytes: None,
            mime_type: None,
            filename: None,
            error_message: Some(redact_urls_in_text(&err.to_string())),
        },
    }
}

/// Probes multiple links concurrently under a strict semaphore cap, respecting `cancel_rx`.
pub async fn probe_links_batch(
    client: &Client,
    targets: Vec<ProbeTarget>,
    max_concurrent: usize,
    cancel_rx: watch::Receiver<bool>,
) -> Vec<LinkProbeOutcome> {
    let sem = Arc::new(Semaphore::new(max_concurrent.clamp(1, 16)));
    let mut set = JoinSet::new();
    for target in targets {
        let client = client.clone();
        let sem = sem.clone();
        let mut cancel = cancel_rx.clone();
        set.spawn(async move {
            let _permit = tokio::select! {
                p = sem.acquire_owned() => match p {
                    Ok(permit) => permit,
                    Err(_) => return None,
                },
                _ = wait_cancel(&mut cancel) => return None,
            };
            if *cancel.borrow() {
                return None;
            }
            tokio::select! {
                out = probe_single_link(&client, &target) => Some(out),
                _ = wait_cancel(&mut cancel) => None,
            }
        });
    }
    let mut results = Vec::new();
    while let Some(res) = set.join_next().await {
        if let Ok(Some(outcome)) = res {
            results.push(outcome);
        }
    }
    results
}

async fn wait_cancel(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow() {
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn send_head_with_fallback(
    client: &Client,
    initial: Url,
) -> Result<reqwest::Response, CoreError> {
    let mut url = initial;
    let mut use_get_range = false;

    for _ in 0..=MAX_PROBE_REDIRECTS {
        let req = if use_get_range {
            client
                .get(url.clone())
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
                .header(reqwest::header::RANGE, "bytes=0-0")
        } else {
            client
                .head(url.clone())
                .header(reqwest::header::ACCEPT_ENCODING, "identity")
        };
        let resp = req.send().await.map_err(|e| CoreError::from_reqwest(&e))?;
        let status = resp.status();

        if status.is_redirection()
            && let Some(loc) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            && let Ok(next) = url.join(loc)
            && matches!(next.scheme(), "http" | "https")
        {
            url = next;
            continue;
        }

        if !use_get_range
            && matches!(
                status,
                StatusCode::METHOD_NOT_ALLOWED
                    | StatusCode::NOT_IMPLEMENTED
                    | StatusCode::FORBIDDEN
            )
        {
            use_get_range = true;
            continue;
        }

        return Ok(resp);
    }

    Err(CoreError::InvalidRequest("too many redirects".into()))
}

fn parse_total_size_from_headers(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(
        crate::http_parse::ContentRange::Range {
            total: Some(total), ..
        }
        | crate::http_parse::ContentRange::Unsatisfied { total },
    ) = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::http_parse::parse_content_range)
    {
        return Some(total);
    }
    headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Returns a redacted storage URL safe for SQLite `link_grabber_items.sanitized_url`.
pub fn safe_grabber_url(raw: &str) -> String {
    sanitize_url_for_storage(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_probe_server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    continue;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let resp = if first_line.starts_with("HEAD /ok") {
                    "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nContent-Type: application/zip\r\nContent-Disposition: attachment; filename=\"bundle.zip\"\r\nConnection: close\r\n\r\n"
                } else if first_line.starts_with("HEAD /nohead") {
                    "HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n"
                } else if first_line.starts_with("GET /nohead") {
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/8192\r\nContent-Length: 1\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\nx"
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn probes_online_offline_and_head_fallback() {
        let base = spawn_probe_server().await;
        let client = build_probe_client(None).unwrap();
        let (_tx, rx) = watch::channel(false);
        let outcomes = probe_links_batch(
            &client,
            vec![
                ProbeTarget {
                    id: 1,
                    url: format!("{base}/ok"),
                },
                ProbeTarget {
                    id: 2,
                    url: format!("{base}/nohead"),
                },
                ProbeTarget {
                    id: 3,
                    url: format!("{base}/missing"),
                },
            ],
            2,
            rx,
        )
        .await;

        let by_id = |id: u64| outcomes.iter().find(|o| o.id == id).unwrap();
        assert_eq!(by_id(1).availability, LinkAvailability::Online);
        assert_eq!(by_id(1).total_bytes, Some(4096));
        assert_eq!(by_id(1).filename.as_deref(), Some("bundle.zip"));

        assert_eq!(by_id(2).availability, LinkAvailability::Online);
        assert_eq!(by_id(2).total_bytes, Some(8192));

        assert_eq!(by_id(3).availability, LinkAvailability::Offline);
        assert_eq!(by_id(3).error_message.as_deref(), Some("HTTP 404"));
    }
}
