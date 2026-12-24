use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Structured error codes shared across engine, persistence, and upper layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    ExpiredLink,
    DiskFull,
    PermissionDenied,
    TlsError,
    RemoteChanged,
    NetworkTimeout,
    NotFound,
    InvalidRequest,
    DatabaseError,
    SchemaTooNew,
    EngineLocked,
    ChecksumMismatch,
    DrmUnsupported,
    ExtractorUnavailable,
    Internal,
}

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("expired download link (HTTP {status}): {message}")]
    ExpiredLink { status: u16, message: String },

    #[error("insufficient disk space: {0}")]
    DiskFull(String),

    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("TLS error: {0}")]
    TlsError(String),

    #[error("remote file changed: {0}")]
    RemoteChanged(String),

    #[error("network timeout: {0}")]
    NetworkTimeout(String),

    #[error("download not found: {0}")]
    NotFound(u64),

    #[error("invalid request: {0}")]
    InvalidRequest(String),

    #[error("database error: {0}")]
    Database(String),

    #[error("database schema version {found} is newer than supported version {supported}")]
    SchemaTooNew { found: u32, supported: u32 },

    #[error("another Afflux engine instance holds lock file {0}")]
    EngineLocked(String),

    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("DRM-protected media is not supported: {0}")]
    DrmUnsupported(String),

    #[error("media extractor unavailable: {0}")]
    ExtractorUnavailable(String),

    #[error("internal error: {0}")]
    Internal(String),
}

impl CoreError {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::ExpiredLink { .. } => ErrorCode::ExpiredLink,
            Self::DiskFull(_) => ErrorCode::DiskFull,
            Self::PermissionDenied(_) => ErrorCode::PermissionDenied,
            Self::TlsError(_) => ErrorCode::TlsError,
            Self::RemoteChanged(_) => ErrorCode::RemoteChanged,
            Self::NetworkTimeout(_) => ErrorCode::NetworkTimeout,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::InvalidRequest(_) => ErrorCode::InvalidRequest,
            Self::Database(_) => ErrorCode::DatabaseError,
            Self::SchemaTooNew { .. } => ErrorCode::SchemaTooNew,
            Self::EngineLocked(_) => ErrorCode::EngineLocked,
            Self::ChecksumMismatch { .. } => ErrorCode::ChecksumMismatch,
            Self::DrmUnsupported(_) => ErrorCode::DrmUnsupported,
            Self::ExtractorUnavailable(_) => ErrorCode::ExtractorUnavailable,
            Self::Internal(_) => ErrorCode::Internal,
        }
    }

    pub fn from_io(err: std::io::Error) -> Self {
        if err.kind() == std::io::ErrorKind::PermissionDenied {
            return Self::PermissionDenied(err.to_string());
        }
        if err.kind() == std::io::ErrorKind::StorageFull || is_enospc(&err) {
            return Self::DiskFull(err.to_string());
        }
        Self::Internal(err.to_string())
    }

    pub fn from_reqwest(err: &reqwest::Error) -> Self {
        if err.is_timeout() {
            return Self::NetworkTimeout("request timed out".into());
        }
        let msg = err.to_string();
        let lower = msg.to_ascii_lowercase();
        if lower.contains("tls")
            || lower.contains("ssl")
            || lower.contains("certificate")
            || lower.contains("handshake")
        {
            return Self::TlsError("TLS verification or handshake failed".into());
        }
        if let Some(status) = err.status()
            && matches!(status.as_u16(), 401 | 403 | 410)
        {
            return Self::ExpiredLink {
                status: status.as_u16(),
                message: "server rejected request".into(),
            };
        }
        Self::Internal(crate::redact::redact_urls_in_text(&msg))
    }
}

fn is_enospc(err: &std::io::Error) -> bool {
    match err.raw_os_error() {
        #[cfg(unix)]
        Some(28) => true, // ENOSPC
        #[cfg(windows)]
        Some(112) | Some(39) => true, // ERROR_DISK_FULL | ERROR_HANDLE_DISK_FULL
        _ => false,
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Database(err.to_string())
    }
}

impl From<std::io::Error> for CoreError {
    fn from(err: std::io::Error) -> Self {
        Self::from_io(err)
    }
}
