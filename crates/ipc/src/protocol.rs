use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: u32 = 6;
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("ipc frame length {0} exceeds maximum {MAX_IPC_FRAME_BYTES}")]
    FrameTooLarge(usize),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Handshake {
        protocol_version: u32,
    },
    Ping,
    SubmitCapture {
        handoff_id: String,
        url: String,
        filename: Option<String>,
        referrer: Option<String>,
        user_agent: Option<String>,
    },
    AbortProvisional {
        handoff_id: String,
    },
    AddDownload {
        url: String,
        dir: Option<String>,
        name: Option<String>,
        segments: u32,
        rate_limit_bps: Option<u64>,
        hash_kind: Option<String>,
        hash_value: Option<String>,
        /// Per-download request headers `[name, value]` pairs. The daemon
        /// seals them at rest (keychain/file master key) and purges on
        /// completion/removal; never echoed back in job views.
        headers: Vec<(String, String)>,
    },
    ListDownloads,
    PauseDownload {
        id: u64,
    },
    ResumeDownload {
        id: u64,
        rate_limit_bps: Option<u64>,
        hash_kind: Option<String>,
        hash_value: Option<String>,
        url: Option<String>,
    },
    RemoveDownload {
        id: u64,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcJobView {
    pub id: u64,
    pub state: String,
    pub generation: u64,
    pub url: String,
    pub total_len: Option<u64>,
    pub bytes_committed: u64,
    pub staging_path: String,
    pub destination_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    HandshakeOk {
        protocol_version: u32,
    },
    HandshakeRejected {
        expected_version: u32,
        actual_version: u32,
    },
    Pong,
    CaptureAccepted {
        handoff_id: String,
    },
    CaptureRejected {
        handoff_id: String,
        reason: String,
    },
    Aborted {
        handoff_id: String,
    },
    ServiceJob {
        job: IpcJobView,
    },
    ServiceJobList {
        jobs: Vec<IpcJobView>,
    },
    ServiceError {
        reason: String,
    },
    ShutdownOk,
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    msg: &T,
) -> Result<(), CodecError> {
    let payload = serde_json::to_vec(msg)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(CodecError::FrameTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<T, CodecError> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(CodecError::FrameTooLarge(len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}
