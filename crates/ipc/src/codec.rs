use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Maximum frame size accepted on the daemon IPC pipe/socket (4 MiB).
pub const DEFAULT_MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;

/// Maximum frame size allowed from `afflux-nmh` to the browser (kept safely below Chrome's 1 MiB cap).
pub const NMH_MAX_RESPONSE_SIZE: usize = 1024 * 1024 - 1024;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame size {len} exceeds maximum allowed {max}")]
    FrameTooLarge { len: usize, max: usize },
    #[error("unexpected EOF while reading frame")]
    UnexpectedEof,
}

/// Reads a single 4-byte little-endian length-prefixed frame.
/// Returns `Ok(None)` on clean EOF before the first byte of the length prefix.
/// Returns `Err(CodecError::UnexpectedEof)` if EOF occurs mid-header or mid-payload.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_len: usize,
) -> Result<Option<Vec<u8>>, CodecError> {
    let mut header = [0u8; 4];
    if reader.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    match reader.read_exact(&mut header[1..]).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(CodecError::UnexpectedEof);
        }
        Err(e) => return Err(CodecError::Io(e)),
    }

    let len = u32::from_le_bytes(header) as usize;
    if len > max_len {
        return Err(CodecError::FrameTooLarge { len, max: max_len });
    }

    let mut buf = vec![0u8; len];
    match reader.read_exact(&mut buf).await {
        Ok(_) => Ok(Some(buf)),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(CodecError::UnexpectedEof),
        Err(e) => Err(CodecError::Io(e)),
    }
}

/// Writes a single 4-byte little-endian length-prefixed frame and flushes.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    payload: &[u8],
    max_len: usize,
) -> Result<(), CodecError> {
    if payload.len() > max_len {
        return Err(CodecError::FrameTooLarge {
            len: payload.len(),
            max: max_len,
        });
    }
    let header = (payload.len() as u32).to_le_bytes();
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a JSON message framed with a 4-byte little-endian length prefix.
pub async fn read_json<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    max_len: usize,
) -> Result<Option<T>, CodecError> {
    match read_frame(reader, max_len).await? {
        Some(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        None => Ok(None),
    }
}

/// Writes a JSON message framed with a 4-byte little-endian length prefix.
pub async fn write_json<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
    max_len: usize,
) -> Result<(), CodecError> {
    let bytes = serde_json::to_vec(value)?;
    write_frame(writer, &bytes, max_len).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{DownloadInfo, DownloadState, Envelope, ResponsePayload};
    use std::io::Cursor;

    #[tokio::test]
    async fn roundtrip_little_endian_json() {
        let env = Envelope::response_ok(1, ResponsePayload::Pong);
        let mut buf = Vec::new();
        write_json(&mut buf, &env, 1024).await.unwrap();

        let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(len, buf.len() - 4);

        let mut cursor = Cursor::new(buf);
        let decoded: Envelope = read_json(&mut cursor, 1024).await.unwrap().unwrap();
        assert!(matches!(
            decoded,
            Envelope::Response {
                id: 1,
                payload: ResponsePayload::Pong,
                ..
            }
        ));

        let eof: Option<Envelope> = read_json(&mut cursor, 1024).await.unwrap();
        assert!(eof.is_none());
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let len = (2048u32).to_le_bytes();
        let mut cursor = Cursor::new(len.to_vec());
        let err = read_frame(&mut cursor, 1024).await.unwrap_err();
        assert!(matches!(
            err,
            CodecError::FrameTooLarge {
                len: 2048,
                max: 1024
            }
        ));
    }

    #[tokio::test]
    async fn rejects_truncated_header() {
        for partial_len in 1..=3usize {
            let mut cursor = Cursor::new(vec![0x10u8; partial_len]);
            let err = read_frame(&mut cursor, 1024).await.unwrap_err();
            assert!(
                matches!(err, CodecError::UnexpectedEof),
                "expected UnexpectedEof for {partial_len}-byte header, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_truncated_frame() {
        let mut buf = (100u32).to_le_bytes().to_vec();
        buf.extend_from_slice(b"short");
        let mut cursor = Cursor::new(buf);
        let err = read_frame(&mut cursor, 1024).await.unwrap_err();
        assert!(matches!(err, CodecError::UnexpectedEof));
    }

    #[tokio::test]
    async fn download_response_has_no_duplicate_id_field() {
        let env = Envelope::response_ok(
            42,
            ResponsePayload::Download(Box::new(DownloadInfo {
                id: 7,
                host: "example.com".into(),
                filename: "file.bin".into(),
                state: DownloadState::Queued,
                total_bytes: Some(1024),
                downloaded_bytes: 0,
                speed_bps: 0,
                supports_range: true,
                connections: 4,
                etag: None,
                last_modified: None,
                error_code: None,
                error: None,
                segments: vec![],
                category: "General".into(),
                queue_id: 1,
                post_action: None,
                priority: 0,
                output_dir: "/tmp".into(),
                final_path: None,
                source_kind: "http".into(),
                speed_limit_bps: 0,
                has_auth_data: false,
                package_id: None,
                created_at_ms: 0,
                updated_at_ms: 0,
            })),
        );

        let mut buf = Vec::new();
        write_json(&mut buf, &env, 4096).await.unwrap();
        let mut cursor = Cursor::new(buf);
        let decoded: Envelope = read_json(&mut cursor, 4096).await.unwrap().unwrap();
        match decoded {
            Envelope::Response {
                id,
                payload: ResponsePayload::Download(info),
                ..
            } => {
                assert_eq!(id, 42);
                assert_eq!(info.id, 7);
            }
            other => panic!("unexpected envelope: {other:?}"),
        }
    }
}
