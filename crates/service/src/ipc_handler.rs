//! Bridges the IPC protocol onto a [`ServiceHandle`]: the request/response
//! handler served by whichever process currently owns the data dir — the
//! `affluxd` daemon or the desktop app's embedded service — so the CLI and
//! the browser native host can reach the same single owner.

use crate::handle::ServiceHandle;
use crate::policy::AddSpec;
use afflux_ipc::{IpcRequest, IpcResponse, ServiceHandler};
use std::path::PathBuf;
use std::sync::Arc;

pub fn ipc_handler(handle: ServiceHandle) -> ServiceHandler {
    Arc::new(move |req| {
        let handle = handle.clone();
        Box::pin(async move {
            match req {
                IpcRequest::Ping => IpcResponse::Pong,
                IpcRequest::Handshake { .. } => IpcResponse::HandshakeOk {
                    protocol_version: afflux_ipc::PROTOCOL_VERSION,
                },
                IpcRequest::AddDownload {
                    url,
                    dir,
                    name,
                    segments,
                    rate_limit_bps,
                    hash_kind,
                    hash_value,
                    headers,
                } => match handle
                    .add(AddSpec {
                        url,
                        dir: dir.map(PathBuf::from),
                        name,
                        segments,
                        rate_limit_bps,
                        expected_hash: match (hash_kind, hash_value) {
                            (Some(kind), Some(hex)) => Some((kind, hex)),
                            _ => None,
                        },
                        request_headers: headers,
                    })
                    .await
                {
                    Ok(job) => IpcResponse::ServiceJob { job },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::ListDownloads => match handle.list().await {
                    Ok(jobs) => IpcResponse::ServiceJobList { jobs },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::PauseDownload { id } => match handle.pause(id).await {
                    Ok(job) => IpcResponse::ServiceJob { job },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::ResumeDownload {
                    id,
                    rate_limit_bps,
                    hash_kind,
                    hash_value,
                    url,
                } => {
                    match handle
                        .resume(
                            id,
                            rate_limit_bps,
                            match (hash_kind, hash_value) {
                                (Some(kind), Some(hex)) => Some((kind, hex)),
                                _ => None,
                            },
                            url,
                        )
                        .await
                    {
                        Ok(job) => IpcResponse::ServiceJob { job },
                        Err(reason) => IpcResponse::ServiceError { reason },
                    }
                }
                IpcRequest::RemoveDownload { id } => match handle.remove(id).await {
                    Ok(job) => IpcResponse::ServiceJob { job },
                    Err(reason) => IpcResponse::ServiceError { reason },
                },
                IpcRequest::Shutdown => {
                    handle.shutdown().await;
                    IpcResponse::ShutdownOk
                }
                IpcRequest::SubmitCapture {
                    handoff_id,
                    url,
                    filename,
                    ..
                } => {
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        IpcResponse::CaptureRejected {
                            handoff_id,
                            reason: "unsupported URL scheme".to_owned(),
                        }
                    } else {
                        match handle.capture(url, filename).await {
                            Ok(_) => IpcResponse::CaptureAccepted { handoff_id },
                            Err(reason) => IpcResponse::CaptureRejected { handoff_id, reason },
                        }
                    }
                }
                IpcRequest::AbortProvisional { handoff_id } => IpcResponse::Aborted { handoff_id },
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use afflux_ipc::DataDirLock;

    #[tokio::test(flavor = "multi_thread")]
    async fn handler_answers_ping_list_and_rejects_bad_capture_scheme() {
        let data = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let lock = DataDirLock::try_acquire(data.path()).unwrap();
        let service = ServiceHandle::start(
            data.path().to_path_buf(),
            downloads.path().to_path_buf(),
            lock,
        )
        .await
        .unwrap();
        let handler = ipc_handler(service);

        assert_eq!(handler(IpcRequest::Ping).await, IpcResponse::Pong);
        assert_eq!(
            handler(IpcRequest::ListDownloads).await,
            IpcResponse::ServiceJobList { jobs: Vec::new() }
        );
        assert_eq!(
            handler(IpcRequest::SubmitCapture {
                handoff_id: "h-1".to_owned(),
                url: "ftp://example.com/file.zip".to_owned(),
                filename: None,
                referrer: None,
                user_agent: None,
            })
            .await,
            IpcResponse::CaptureRejected {
                handoff_id: "h-1".to_owned(),
                reason: "unsupported URL scheme".to_owned(),
            }
        );
        assert_eq!(handler(IpcRequest::Shutdown).await, IpcResponse::ShutdownOk);
    }
}
