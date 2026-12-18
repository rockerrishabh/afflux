pub mod install;

use afflux_ipc::{IpcEndpoint, IpcRequest, IpcResponse, client_roundtrip};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use thiserror::Error;
use url::Url;

pub const MAX_NATIVE_MSG_BYTES: usize = 1024 * 1024;

#[derive(Debug, Error)]
pub enum NativeHostError {
    #[error("io error: {0}")]
    Io(#[from] io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("native message too large: {0}")]
    MessageTooLarge(usize),
    #[error("rejected capture message: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BrowserMessage {
    Ping,
    Capture {
        handoff_id: String,
        url: String,
        method: String,
        filename: Option<String>,
        referrer: Option<String>,
        user_agent: Option<String>,
    },
    AbortProvisional {
        handoff_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostReply {
    Pong { protocol_version: u32 },
    Accepted { handoff_id: String },
    Rejected { handoff_id: String, reason: String },
    Aborted { handoff_id: String },
}

pub fn validate_capture_message(msg: &BrowserMessage) -> Result<(), NativeHostError> {
    if let BrowserMessage::Capture {
        handoff_id,
        url,
        method,
        ..
    } = msg
    {
        if handoff_id.is_empty() || handoff_id.len() > 128 {
            return Err(NativeHostError::Validation("invalid handoff_id".into()));
        }
        let m = method.to_ascii_uppercase();
        if m != "GET" && m != "HEAD" {
            return Err(NativeHostError::Validation(format!(
                "unsupported method: {m}"
            )));
        }
        let parsed =
            Url::parse(url).map_err(|_| NativeHostError::Validation("invalid URL".into()))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(NativeHostError::Validation(format!(
                "unsupported scheme: {}",
                parsed.scheme()
            )));
        }
    }
    Ok(())
}

pub fn read_native_message<R: Read>(
    reader: &mut R,
) -> Result<Option<BrowserMessage>, NativeHostError> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(NativeHostError::Io(e)),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_NATIVE_MSG_BYTES {
        return Err(NativeHostError::MessageTooLarge(len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let msg: BrowserMessage = serde_json::from_slice(&buf)?;
    Ok(Some(msg))
}

pub fn write_native_message<W: Write>(
    writer: &mut W,
    reply: &HostReply,
) -> Result<(), NativeHostError> {
    let payload = serde_json::to_vec(reply)?;
    if payload.len() > MAX_NATIVE_MSG_BYTES {
        return Err(NativeHostError::MessageTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(&payload)?;
    writer.flush()?;
    Ok(())
}

/// Launches the desktop app hidden in the tray. On Windows, tries `CREATE_BREAKAWAY_FROM_JOB`
/// first and falls back cleanly if the parent Job Object denies breakaway (P1-03).
pub fn spawn_hidden_app(executable: &Path, args: &[&str]) -> io::Result<Child> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let attempt = Command::new(executable)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_BREAKAWAY_FROM_JOB | CREATE_NO_WINDOW)
            .spawn();
        match attempt {
            Ok(child) => Ok(child),
            Err(_) => Command::new(executable)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn(),
        }
    }
    #[cfg(not(windows))]
    {
        Command::new(executable)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }
}

/// Forwards an IPC request, auto-launching `affluxd` if no IPC server is reachable.
pub async fn forward_with_autolaunch(
    endpoint: &IpcEndpoint,
    app_executable: Option<&Path>,
    launch_args: &[&str],
    req: &IpcRequest,
    timeout: Duration,
) -> Result<IpcResponse, String> {
    if let Ok(resp) = client_roundtrip(endpoint, req).await {
        return Ok(resp);
    }

    let exe = app_executable.ok_or_else(|| {
        "no Afflux IPC server reachable and no affluxd executable found next to the native host"
            .to_owned()
    })?;
    if !exe.is_file() {
        return Err(format!(
            "desktop application not found at {}",
            exe.display()
        ));
    }

    let _child = spawn_hidden_app(exe, launch_args)
        .map_err(|e| format!("failed to launch desktop application: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(resp) = client_roundtrip(endpoint, req).await {
            return Ok(resp);
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for Afflux IPC startup".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_framing_and_schema_validation() {
        let capture = BrowserMessage::Capture {
            handoff_id: "h-42".into(),
            url: "https://example.com/archive.tar.gz".into(),
            method: "GET".into(),
            filename: Some("archive.tar.gz".into()),
            referrer: None,
            user_agent: None,
        };
        assert!(validate_capture_message(&capture).is_ok());

        let post = BrowserMessage::Capture {
            handoff_id: "h-43".into(),
            url: "https://example.com/export".into(),
            method: "POST".into(),
            filename: None,
            referrer: None,
            user_agent: None,
        };
        assert!(validate_capture_message(&post).is_err());

        let file_url = BrowserMessage::Capture {
            handoff_id: "h-44".into(),
            url: "file:///C:/Windows/win.ini".into(),
            method: "GET".into(),
            filename: None,
            referrer: None,
            user_agent: None,
        };
        assert!(validate_capture_message(&file_url).is_err());

        // Frame round-trip
        let mut buf = Vec::new();
        write_native_message(
            &mut buf,
            &HostReply::Pong {
                protocol_version: 1,
            },
        )
        .unwrap();
        let len = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        assert_eq!(len + 4, buf.len());
    }
}
