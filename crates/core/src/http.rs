use crate::storage::{FencedWriter, OsFileTarget, WriterError};
use afflux_domain::http::{
    HttpRangeResponse, RepresentationIdentity, ResumeDecision, evaluate_ranged_response,
};
use afflux_domain::segment::partition_static;
use afflux_domain::{
    CollisionPolicy, DownloadId, FinalizationIntent, Generation, JobState, ReconciliationDecision,
    SegmentLease, reconcile_finalizing,
};
use afflux_store::{NewHttpJob, Store, StoreError};
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE,
    LAST_MODIFIED, RANGE,
};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Semaphore;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("writer error: {0}")]
    Writer(#[from] WriterError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("server representation invalidated: {0}")]
    RepresentationInvalidated(String),
    #[error("unexpected response status {0}")]
    UnexpectedStatus(u16),
    #[error("checksum mismatch")]
    ChecksumMismatch,
}

pub fn build_http1_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .http1_only()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .build()
}

fn parse_content_range(val: &str) -> Option<(u64, u64, u64)> {
    let rest = val.strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    Some((
        start_s.parse().ok()?,
        end_s.parse().ok()?,
        total_part.parse().ok()?,
    ))
}

fn extract_identity(
    headers: &reqwest::header::HeaderMap,
    content_range_total: Option<u64>,
) -> RepresentationIdentity {
    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let total_len = content_range_total.or_else(|| {
        headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
    });
    RepresentationIdentity {
        etag,
        last_modified,
        total_len,
    }
}

pub async fn probe_representation(
    client: &reqwest::Client,
    url: &str,
) -> Result<(RepresentationIdentity, bool), EngineError> {
    let resp = client
        .head(url)
        .header(ACCEPT_ENCODING, "identity")
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(EngineError::UnexpectedStatus(resp.status().as_u16()));
    }
    let accepts_ranges = resp
        .headers()
        .get(reqwest::header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
    let id = extract_identity(resp.headers(), None);
    Ok((id, accepts_ranges))
}

pub struct SegmentedDownloadRequest<'a> {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub url: &'a str,
    pub staging_path: &'a Path,
    pub destination_path: &'a Path,
    pub segments_count: u32,
    pub per_origin_limit: usize,
}

/// Phase 0 Gate 1–3 reference segmented downloader demonstrating strict validation,
/// fenced writer ownership, 4-cursor sync barrier, and atomic finalization intent.
pub async fn download_static_segmented(
    client: &reqwest::Client,
    store: &mut Store,
    req: &SegmentedDownloadRequest<'_>,
) -> Result<(), EngineError> {
    let (identity, accepts_ranges) = probe_representation(client, req.url).await?;
    let total_len = identity
        .total_len
        .ok_or_else(|| EngineError::RepresentationInvalidated("missing content-length".into()))?;

    let use_parts = if accepts_ranges && identity.has_trustworthy_range_validator() {
        req.segments_count.max(1)
    } else {
        1
    };
    let leases = partition_static(req.download_id, req.generation, total_len, use_parts);
    let staging_str = req.staging_path.to_string_lossy();
    let dest_str = req.destination_path.to_string_lossy();
    store.create_http_job(&NewHttpJob {
        download_id: req.download_id,
        generation: req.generation,
        url: req.url,
        identity: &identity,
        staging_path: &staging_str,
        destination_path: &dest_str,
        segments: &leases,
    })?;

    let target = OsFileTarget::open_or_create(req.staging_path, total_len)?;
    let writer = Arc::new(FencedWriter::spawn(
        req.download_id,
        leases.clone(),
        target,
        16 * 1024 * 1024,
    ));
    let origin_sem = Arc::new(Semaphore::new(req.per_origin_limit.max(1)));

    let mut handles = Vec::with_capacity(leases.len());
    for lease in leases {
        let c = client.clone();
        let u = req.url.to_owned();
        let id_ref = identity.clone();
        let w = Arc::clone(&writer);
        let sem = Arc::clone(&origin_sem);

        handles.push(tokio::spawn(async move {
            download_one_segment(c, &u, &id_ref, lease, w, sem).await
        }));
    }

    for h in handles {
        h.await
            .map_err(|e| EngineError::Io(std::io::Error::other(e)))??;
    }

    let durable_snap = writer.sync_barrier()?;
    store.commit_segment_cursors(req.download_id, req.generation, &durable_snap)?;
    drop(writer);

    let intent = FinalizationIntent {
        download_id: req.download_id,
        generation: req.generation,
        staging_path: staging_str.into_owned(),
        destination_path: dest_str.into_owned(),
        expected_len: total_len,
        sha256_hex: None,
        collision_policy: CollisionPolicy::FailOnConflict,
    };
    store.record_finalization_intent(&intent)?;
    finalize_intent(store, &intent)?;
    Ok(())
}

async fn download_one_segment(
    client: reqwest::Client,
    url: &str,
    prior: &RepresentationIdentity,
    lease: SegmentLease,
    writer: Arc<FencedWriter>,
    origin_sem: Arc<Semaphore>,
) -> Result<(), EngineError> {
    let _permit = origin_sem
        .acquire()
        .await
        .map_err(|e| EngineError::Io(std::io::Error::other(e)))?;

    let mut req = client.get(url).header(ACCEPT_ENCODING, "identity");
    let ranged = prior.has_trustworthy_range_validator() && lease.end_exclusive > lease.start;
    if ranged {
        req = req.header(
            RANGE,
            format!(
                "bytes={}-{}",
                lease.committed_cursor,
                lease.end_exclusive - 1
            ),
        );
        if let Some(if_range) = prior.if_range_value() {
            req = req.header(IF_RANGE, if_range);
        }
    }

    let mut resp = req.send().await?;
    let status = resp.status().as_u16();
    let content_encoding = resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let parsed_cr = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_range);
    let resp_id = extract_identity(resp.headers(), parsed_cr.map(|(_, _, t)| t));

    if ranged {
        let check = HttpRangeResponse {
            status,
            content_range_start: parsed_cr.map(|(s, _, _)| s),
            content_range_end_inclusive: parsed_cr.map(|(_, e, _)| e),
            content_range_total: parsed_cr.map(|(_, _, t)| t),
            content_encoding,
            identity: resp_id,
        };
        match evaluate_ranged_response(
            prior,
            lease.committed_cursor,
            Some(lease.end_exclusive),
            &check,
        ) {
            ResumeDecision::AcceptPartial => {}
            other => {
                return Err(EngineError::RepresentationInvalidated(format!(
                    "ranged response rejected: {other:?} (status {status})"
                )));
            }
        }
    } else if status != 200 {
        return Err(EngineError::UnexpectedStatus(status));
    }

    let mut cursor = lease.committed_cursor;
    while let Some(chunk) = resp.chunk().await? {
        if cursor >= lease.end_exclusive {
            break;
        }
        let allowed = ((lease.end_exclusive - cursor) as usize).min(chunk.len());
        let slice = chunk[..allowed].to_vec();
        cursor = writer.write_chunk(lease.generation, lease.segment_id, cursor, slice)?;
    }

    if cursor != lease.end_exclusive {
        return Err(EngineError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!(
                "premature EOF at {cursor}, expected {}",
                lease.end_exclusive
            ),
        )));
    }
    Ok(())
}

pub fn finalize_intent(store: &mut Store, intent: &FinalizationIntent) -> Result<(), EngineError> {
    let staging = Path::new(&intent.staging_path);
    let dest = Path::new(&intent.destination_path);

    let partial_exists = staging.exists();
    let dest_exists = dest.exists();
    let dest_matches = if dest_exists {
        verify_file(dest, intent.expected_len, intent.sha256_hex.as_deref())?
    } else {
        false
    };

    match reconcile_finalizing(partial_exists, dest_exists, dest_matches) {
        ReconciliationDecision::RetryFinalization => {
            if !verify_file(staging, intent.expected_len, intent.sha256_hex.as_deref())? {
                store.set_job_state(intent.download_id, intent.generation, JobState::Failed)?;
                return Err(EngineError::ChecksumMismatch);
            }
            std::fs::rename(staging, dest)?;
            store.set_job_state(intent.download_id, intent.generation, JobState::Complete)?;
        }
        ReconciliationDecision::MarkComplete => {
            store.set_job_state(intent.download_id, intent.generation, JobState::Complete)?;
        }
        ReconciliationDecision::EnterDestinationConflict => {
            store.set_job_state(
                intent.download_id,
                intent.generation,
                JobState::DestinationConflict,
            )?;
        }
        ReconciliationDecision::InvestigateOrFail | ReconciliationDecision::MarkMissingOrFailed => {
            store.set_job_state(intent.download_id, intent.generation, JobState::Failed)?;
        }
    }
    Ok(())
}

fn verify_file(path: &Path, expected_len: u64, sha256_hex: Option<&str>) -> std::io::Result<bool> {
    let meta = std::fs::metadata(path)?;
    if meta.len() != expected_len {
        return Ok(false);
    }
    if let Some(expected_hex) = sha256_hex {
        let bytes = std::fs::read(path)?;
        let digest = Sha256::digest(&bytes);
        let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        return Ok(actual.eq_ignore_ascii_case(expected_hex));
    }
    Ok(true)
}
