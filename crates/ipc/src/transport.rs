use crate::protocol::{
    CodecError, IpcRequest, IpcResponse, PROTOCOL_VERSION, read_frame, write_frame,
};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("codec error: {0}")]
    Codec(#[from] CodecError),
    #[error("protocol mismatch: expected v{expected}, got v{actual}")]
    ProtocolMismatch { expected: u32, actual: u32 },
}

#[derive(Debug, Clone)]
pub enum IpcEndpoint {
    #[cfg(windows)]
    NamedPipe(String),
    #[cfg(unix)]
    UnixSocket(PathBuf),
}

impl IpcEndpoint {
    #[must_use]
    pub fn for_data_dir(data_dir: &Path, instance_tag: &str) -> Self {
        let clean: String = instance_tag
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(24)
            .collect();
        #[cfg(windows)]
        {
            let _ = data_dir;
            Self::NamedPipe(format!(r"\\.\pipe\afflux-{clean}"))
        }
        #[cfg(unix)]
        {
            Self::UnixSocket(data_dir.join(format!("afflux-{clean}.sock")))
        }
    }
}

async fn handshake<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
) -> Result<(), TransportError> {
    let first: IpcRequest = read_frame(stream).await?;
    match first {
        IpcRequest::Handshake { protocol_version } if protocol_version == PROTOCOL_VERSION => {
            write_frame(
                stream,
                &IpcResponse::HandshakeOk {
                    protocol_version: PROTOCOL_VERSION,
                },
            )
            .await?;
        }
        IpcRequest::Handshake { protocol_version } => {
            write_frame(
                &mut *stream,
                &IpcResponse::HandshakeRejected {
                    expected_version: PROTOCOL_VERSION,
                    actual_version: protocol_version,
                },
            )
            .await?;
            return Err(TransportError::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                actual: protocol_version,
            });
        }
        _ => {
            return Err(TransportError::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                actual: 0,
            });
        }
    }
    Ok(())
}

pub async fn handle_ipc_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
) -> Result<(), TransportError> {
    handshake(&mut stream).await?;
    while let Ok(req) = read_frame::<_, IpcRequest>(&mut stream).await {
        let resp = match req {
            IpcRequest::Ping => IpcResponse::Pong,
            IpcRequest::SubmitCapture {
                handoff_id, url, ..
            } => {
                if url.starts_with("http://") || url.starts_with("https://") {
                    IpcResponse::CaptureAccepted { handoff_id }
                } else {
                    IpcResponse::CaptureRejected {
                        handoff_id,
                        reason: "unsupported URL scheme".to_owned(),
                    }
                }
            }
            IpcRequest::AbortProvisional { handoff_id } => IpcResponse::Aborted { handoff_id },
            IpcRequest::Handshake { .. } => IpcResponse::HandshakeOk {
                protocol_version: PROTOCOL_VERSION,
            },
            IpcRequest::AddDownload { .. }
            | IpcRequest::ListDownloads
            | IpcRequest::PauseDownload { .. }
            | IpcRequest::ResumeDownload { .. }
            | IpcRequest::RemoveDownload { .. }
            | IpcRequest::Shutdown => IpcResponse::ServiceError {
                reason: "service commands not supported by probe daemon".to_owned(),
            },
        };
        write_frame(&mut stream, &resp).await?;
    }
    Ok(())
}

pub type ServiceHandler = std::sync::Arc<
    dyn Fn(IpcRequest) -> std::pin::Pin<Box<dyn std::future::Future<Output = IpcResponse> + Send>>
        + Send
        + Sync,
>;

pub async fn handle_service_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    handler: ServiceHandler,
) -> Result<(), TransportError> {
    handshake(&mut stream).await?;
    while let Ok(req) = read_frame::<_, IpcRequest>(&mut stream).await {
        let resp = handler(req).await;
        write_frame(&mut stream, &resp).await?;
    }
    Ok(())
}

/// Serves `handler` on `endpoint` forever (until accept fails or the future is dropped).
pub async fn serve_ipc_endpoint(
    endpoint: &IpcEndpoint,
    handler: ServiceHandler,
) -> Result<(), TransportError> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ServerOptions;
        let IpcEndpoint::NamedPipe(name) = endpoint;
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(name)?;
        loop {
            server.connect().await?;
            let next = ServerOptions::new().create(name)?;
            let conn = std::mem::replace(&mut server, next);
            let handler = std::sync::Arc::clone(&handler);
            tokio::spawn(async move {
                let _ = handle_service_stream(conn, handler).await;
            });
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let IpcEndpoint::UnixSocket(path) = endpoint;
        let _ = std::fs::remove_file(path);
        let listener = tokio::net::UnixListener::bind(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        loop {
            let (conn, _) = listener.accept().await?;
            let handler = std::sync::Arc::clone(&handler);
            tokio::spawn(async move {
                let _ = handle_service_stream(conn, handler).await;
            });
        }
    }
}

pub async fn client_roundtrip(
    endpoint: &IpcEndpoint,
    req: &IpcRequest,
) -> Result<IpcResponse, TransportError> {
    client_roundtrip_with_version(endpoint, PROTOCOL_VERSION, req).await
}

pub async fn client_roundtrip_with_version(
    endpoint: &IpcEndpoint,
    protocol_version: u32,
    req: &IpcRequest,
) -> Result<IpcResponse, TransportError> {
    #[cfg(windows)]
    let mut stream = match endpoint {
        IpcEndpoint::NamedPipe(name) => {
            tokio::net::windows::named_pipe::ClientOptions::new().open(name)?
        }
    };

    #[cfg(unix)]
    let mut stream = match endpoint {
        IpcEndpoint::UnixSocket(path) => tokio::net::UnixStream::connect(path).await?,
    };

    write_frame(&mut stream, &IpcRequest::Handshake { protocol_version }).await?;
    match read_frame::<_, IpcResponse>(&mut stream).await? {
        IpcResponse::HandshakeOk { .. } => {}
        IpcResponse::HandshakeRejected {
            expected_version,
            actual_version,
        } => {
            return Err(TransportError::ProtocolMismatch {
                expected: expected_version,
                actual: actual_version,
            });
        }
        _ => {
            return Err(TransportError::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                actual: 0,
            });
        }
    }

    write_frame(&mut stream, req).await?;
    Ok(read_frame(&mut stream).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::DataDirLock;
    use tempfile::tempdir;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn gate4_local_ipc_handshake_and_capture_roundtrip() {
        let dir = tempdir().unwrap();
        let _lock = DataDirLock::try_acquire(dir.path()).unwrap();
        let tag = format!("test-{}", std::process::id());
        let endpoint = IpcEndpoint::for_data_dir(dir.path(), &tag);
        let (ready_tx, ready_rx) = oneshot::channel();

        let server_ep = endpoint.clone();
        let srv = tokio::spawn(async move {
            #[cfg(windows)]
            {
                use tokio::net::windows::named_pipe::ServerOptions;
                let IpcEndpoint::NamedPipe(name) = server_ep;
                let mut server = ServerOptions::new()
                    .first_pipe_instance(true)
                    .create(&name)
                    .unwrap();
                let _ = ready_tx.send(());
                for _ in 0..2 {
                    server.connect().await.unwrap();
                    let next = ServerOptions::new().create(&name).unwrap();
                    let conn = std::mem::replace(&mut server, next);
                    tokio::spawn(async move {
                        let _ = handle_ipc_stream(conn).await;
                    });
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let IpcEndpoint::UnixSocket(path) = server_ep;
                let listener = tokio::net::UnixListener::bind(&path).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                let _ = ready_tx.send(());
                for _ in 0..2 {
                    let (conn, _) = listener.accept().await.unwrap();
                    tokio::spawn(async move {
                        let _ = handle_ipc_stream(conn).await;
                    });
                }
            }
        });

        ready_rx.await.unwrap();

        // Version mismatch rejected
        let mismatch = client_roundtrip_with_version(&endpoint, 99, &IpcRequest::Ping).await;
        assert!(matches!(
            mismatch,
            Err(TransportError::ProtocolMismatch { .. })
        ));

        // Valid handshake + capture accepted
        let resp = client_roundtrip(
            &endpoint,
            &IpcRequest::SubmitCapture {
                handoff_id: "h-1".to_owned(),
                url: "https://example.com/file.zip".to_owned(),
                filename: Some("file.zip".to_owned()),
                referrer: None,
                user_agent: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            resp,
            IpcResponse::CaptureAccepted {
                handoff_id: "h-1".to_owned()
            }
        );

        let _ = srv.await;
    }
}
