use afflux_domain::{
    DownloadId, Generation, JobState, RepresentationIdentity, SegmentId, SegmentLease,
};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("stale generation for {download_id}: expected {expected:?}, got {actual:?}")]
    StaleGeneration {
        download_id: DownloadId,
        expected: Generation,
        actual: Generation,
    },
    #[error("cursor moved backwards for {download_id} {segment_id}: db={db}, incoming={incoming}")]
    BackwardCursor {
        download_id: DownloadId,
        segment_id: SegmentId,
        db: u64,
        incoming: u64,
    },
    #[error("missing segment {segment_id} for {download_id}")]
    MissingSegment {
        download_id: DownloadId,
        segment_id: SegmentId,
    },
    #[error("invalid state serialization: {0}")]
    InvalidState(String),
    #[error("secret decryption failed (fail-closed): {0}")]
    Secret(String),
}

/// `credentials.field_type` for sealed per-download request headers.
pub const HEADERS_FIELD_TYPE: &str = "request_headers";

/// `scheme://authority` origin of a URL (no path/query/userinfo), used to
/// scope credential records. Falls back to the raw URL when unparseable.
#[must_use]
pub fn origin_of_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{authority}")
}

pub(crate) fn now_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSummary {
    pub download_id: DownloadId,
    pub state: JobState,
    pub generation: Generation,
    pub url: String,
    pub total_len: Option<u64>,
    pub staging_path: String,
    pub destination_path: String,
    pub bytes_committed: u64,
    /// False after an explicit user pause: startup must not auto-resume.
    pub auto_resume: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredJob {
    pub download_id: DownloadId,
    pub state: JobState,
    pub generation: Generation,
    pub url: String,
    pub identity: RepresentationIdentity,
    /// Optional `(kind, hex)` expected content hash verified after download.
    pub expected_hash: Option<(String, String)>,
    pub staging_path: String,
    pub destination_path: String,
    pub segments: Vec<SegmentLease>,
}

pub struct NewHttpJob<'a> {
    pub download_id: DownloadId,
    pub generation: Generation,
    pub url: &'a str,
    pub identity: &'a RepresentationIdentity,
    pub expected_hash: Option<(&'a str, &'a str)>,
    pub staging_path: &'a str,
    pub destination_path: &'a str,
    pub segments: &'a [SegmentLease],
}
