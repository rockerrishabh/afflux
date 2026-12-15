use afflux_ipc::{IpcEndpoint, IpcRequest, IpcResponse, PROTOCOL_VERSION};
use afflux_native_host::{
    BrowserMessage, HostReply, forward_with_autolaunch, read_native_message,
    validate_capture_message, write_native_message,
};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

fn probe_executable_sibling() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = if cfg!(windows) {
        "affluxd-probe.exe"
    } else {
        "affluxd-probe"
    };
    let candidate = exe.with_file_name(name);
    candidate.is_file().then_some(candidate)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    let data_dir = std::env::temp_dir().join("afflux-phase0-probe");
    let data_dir_str = data_dir.to_string_lossy().into_owned();
    let endpoint = IpcEndpoint::for_data_dir(&data_dir, "phase0");
    let probe_exe = probe_executable_sibling();

    while let Ok(Some(msg)) = read_native_message(&mut reader) {
        let reply = match msg {
            BrowserMessage::Ping => HostReply::Pong {
                protocol_version: PROTOCOL_VERSION,
            },
            BrowserMessage::Capture {
                ref handoff_id,
                ref url,
                ref filename,
                ref referrer,
                ref user_agent,
                ..
            } => match validate_capture_message(&msg) {
                Ok(()) => {
                    if let Some(exe) = probe_exe.as_deref() {
                        let req = IpcRequest::SubmitCapture {
                            handoff_id: handoff_id.clone(),
                            url: url.clone(),
                            filename: filename.clone(),
                            referrer: referrer.clone(),
                            user_agent: user_agent.clone(),
                        };
                        match forward_with_autolaunch(
                            &endpoint,
                            Some(exe),
                            &[
                                "--data-dir",
                                &data_dir_str,
                                "--instance",
                                "phase0",
                                "--max-secs",
                                "30",
                            ],
                            &req,
                            Duration::from_secs(8),
                        )
                        .await
                        {
                            Ok(IpcResponse::CaptureAccepted { handoff_id }) => {
                                HostReply::Accepted { handoff_id }
                            }
                            Ok(IpcResponse::CaptureRejected { handoff_id, reason }) => {
                                HostReply::Rejected { handoff_id, reason }
                            }
                            Ok(_) => HostReply::Rejected {
                                handoff_id: handoff_id.clone(),
                                reason: "unexpected IPC reply".to_owned(),
                            },
                            Err(reason) => HostReply::Rejected {
                                handoff_id: handoff_id.clone(),
                                reason,
                            },
                        }
                    } else {
                        HostReply::Accepted {
                            handoff_id: handoff_id.clone(),
                        }
                    }
                }
                Err(e) => HostReply::Rejected {
                    handoff_id: handoff_id.clone(),
                    reason: e.to_string(),
                },
            },
            BrowserMessage::AbortProvisional { handoff_id } => HostReply::Aborted { handoff_id },
        };
        if write_native_message(&mut writer, &reply).is_err() {
            break;
        }
    }
}
