use afflux_ipc::{
    BrowserErrorPayload, BrowserEvent, BrowserResponsePayload, ClientKind, Command,
    DEFAULT_MAX_FRAME_SIZE, Envelope, ErrorCode, HandshakeRequest, IpcStream,
    NMH_MAX_RESPONSE_SIZE, PROTOCOL_VERSION, default_endpoint, is_allowed_for_nmh, read_json,
    sanitize_browser_add_request, write_json,
};
use clap::Parser;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{WriteHalf, stdin, stdout};
use tokio::sync::mpsc;

#[derive(Debug, Parser)]
#[command(
    name = "afflux-nmh",
    version,
    about = "Browser Native Messaging host relay for Afflux"
)]
struct Args {
    /// Override the IPC endpoint used to reach affluxd.
    #[arg(long)]
    endpoint: Option<String>,

    /// Override the path to the affluxd binary for auto-start.
    #[arg(long)]
    daemon_bin: Option<PathBuf>,

    /// Optional extra args forwarded when auto-starting affluxd (used by tests).
    #[arg(long = "daemon-arg", allow_hyphen_values = true)]
    daemon_args: Vec<String>,

    /// Trailing args passed automatically by browsers (e.g. `chrome-extension://<id>/`,
    /// `--parent-window=<hwnd>`, or Firefox manifest path + extension ID).
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    _browser_args: Vec<String>,
}

/// Wire envelope emitted back to the browser extension (strictly browser-safe DTOs!).
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BrowserEnvelope {
    Response {
        v: u32,
        id: u64,
        payload: BrowserResponsePayload,
    },
    Event {
        v: u32,
        event: BrowserEvent,
    },
}

impl BrowserEnvelope {
    fn error(id: u64, code: ErrorCode) -> Self {
        Self::Response {
            v: PROTOCOL_VERSION,
            id,
            payload: BrowserResponsePayload::Error(BrowserErrorPayload::from(code)),
        }
    }
}

enum FrameOutcome {
    Ok,
    DaemonDisconnected,
    BrowserClosed,
}

struct DaemonConn {
    writer: WriteHalf<IpcStream>,
    rx: mpsc::Receiver<Envelope>,
    reader_task: tokio::task::JoinHandle<()>,
}

impl Drop for DaemonConn {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}

fn split_daemon_conn(stream: IpcStream) -> DaemonConn {
    let (mut reader, writer) = tokio::io::split(stream);
    let (tx, rx) = mpsc::channel::<Envelope>(64);
    let reader_task = tokio::spawn(async move {
        while let Ok(Some(env)) =
            read_json::<_, Envelope>(&mut reader, DEFAULT_MAX_FRAME_SIZE).await
        {
            if tx.send(env).await.is_err() {
                break;
            }
        }
    });
    DaemonConn {
        writer,
        rx,
        reader_task,
    }
}

fn log_line(msg: &str) {
    let dir = ProjectDirs::from("io", "afflux", "afflux")
        .map(|p| p.data_local_dir().join("logs"))
        .unwrap_or_else(|| std::env::temp_dir().join("afflux-logs"));
    let _ = fs::create_dir_all(&dir);
    let path = dir.join("afflux-nmh.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{msg}");
    }
}

fn default_daemon_bin() -> PathBuf {
    let name = if cfg!(windows) {
        "affluxd.exe"
    } else {
        "affluxd"
    };
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

/// Spawns `affluxd` detached from the browser's lifetime with **null stdio** so nothing
/// can ever corrupt Native Messaging's framed stdout.
///
/// On Windows, uses `CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NO_WINDOW`.
/// If the browser's job object refuses breakaway, returns a clear error rather than
/// starting a daemon that will be killed when the browser closes.
fn spawn_daemon_detached(
    daemon_bin: &Path,
    endpoint: &str,
    extra_args: &[String],
) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(daemon_bin);
    cmd.arg("--endpoint")
        .arg(endpoint)
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    #[allow(unsafe_code)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches the child into a new session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let child = cmd.spawn().map_err(|err| {
        if cfg!(windows) && err.raw_os_error() == Some(5) {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "browser job object refused CREATE_BREAKAWAY_FROM_JOB; start affluxd manually or via afflux-tray",
            )
        } else {
            std::io::Error::new(
                err.kind(),
                format!("failed to start affluxd detached: {err}"),
            )
        }
    })?;

    // Reap exited daemon on Unix so it never becomes a zombie while afflux-nmh stays open.
    #[cfg(unix)]
    let _ = std::thread::Builder::new()
        .name("afflux-nmh-reap".into())
        .spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
    #[cfg(not(unix))]
    drop(child);

    Ok(())
}

async fn connect_or_autostart_daemon(
    endpoint: &str,
    daemon_bin: &Path,
    extra_args: &[String],
) -> std::io::Result<IpcStream> {
    if let Ok(stream) = IpcStream::connect(endpoint).await {
        return Ok(stream);
    }

    spawn_daemon_detached(daemon_bin, endpoint, extra_args)?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match IpcStream::connect(endpoint).await {
            Ok(stream) => return Ok(stream),
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(err) => {
                return Err(std::io::Error::new(
                    err.kind(),
                    format!("affluxd did not become ready on IPC endpoint: {err}"),
                ));
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args = Args::parse();
    let endpoint = args.endpoint.unwrap_or_else(default_endpoint);
    let daemon_bin = args.daemon_bin.unwrap_or_else(default_daemon_bin);

    let mut browser_in = stdin();
    let (browser_tx, mut browser_rx) = mpsc::channel::<Envelope>(32);
    // Dedicated stdin reader task ensures `read_json` is NEVER dropped mid-frame inside `select!`.
    let stdin_task = tokio::spawn(async move {
        while let Ok(Some(env)) =
            read_json::<_, Envelope>(&mut browser_in, DEFAULT_MAX_FRAME_SIZE).await
        {
            if browser_tx.send(env).await.is_err() {
                break;
            }
        }
    });

    let mut browser_out = stdout();
    let mut daemon: Option<DaemonConn> = None;
    let mut handshake_sent = false;

    loop {
        if let Some(ref mut d_conn) = daemon {
            tokio::select! {
                incoming = browser_rx.recv() => {
                    match incoming {
                        Some(env) => {
                            match handle_browser_frame(
                                env,
                                &mut d_conn.writer,
                                &mut browser_out,
                                &mut handshake_sent,
                            ).await {
                                FrameOutcome::Ok => {}
                                FrameOutcome::DaemonDisconnected => {
                                    daemon = None;
                                    handshake_sent = false;
                                }
                                FrameOutcome::BrowserClosed => break,
                            }
                        }
                        None => break,
                    }
                }
                from_daemon = d_conn.rx.recv() => {
                    match from_daemon {
                        Some(env) => {
                            let Some(projected) = project_to_browser(env) else {
                                continue;
                            };
                            if write_json(&mut browser_out, &projected, NMH_MAX_RESPONSE_SIZE)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        None => {
                            daemon = None;
                            handshake_sent = false;
                        }
                    }
                }
            }
        } else {
            let Some(env) = browser_rx.recv().await else {
                break;
            };

            let req_id = match env {
                Envelope::Request { id, .. } => id,
                _ => continue,
            };

            if let Envelope::Request { ref command, .. } = env
                && !is_allowed_for_nmh(command)
            {
                let _ = write_json(
                    &mut browser_out,
                    &BrowserEnvelope::error(req_id, ErrorCode::Forbidden),
                    NMH_MAX_RESPONSE_SIZE,
                )
                .await;
                continue;
            }

            let mut d_stream = match connect_or_autostart_daemon(
                &endpoint,
                &daemon_bin,
                &args.daemon_args,
            )
            .await
            {
                Ok(s) => s,
                Err(err) => {
                    log_line(&format!("daemon connect/start failed: {err}"));
                    let _ = write_json(
                        &mut browser_out,
                        &BrowserEnvelope::error(req_id, ErrorCode::Internal),
                        NMH_MAX_RESPONSE_SIZE,
                    )
                    .await;
                    continue;
                }
            };

            // Automatically perform NMH handshake with affluxd if the first browser message isn't one.
            if !matches!(
                env,
                Envelope::Request {
                    command: Command::Handshake(_),
                    ..
                }
            ) {
                let hs = Envelope::Request {
                    v: PROTOCOL_VERSION,
                    id: 0,
                    command: Command::Handshake(HandshakeRequest {
                        protocol_version: PROTOCOL_VERSION,
                        client: ClientKind::Nmh,
                        client_version: env!("CARGO_PKG_VERSION").into(),
                    }),
                };
                if write_json(&mut d_stream, &hs, DEFAULT_MAX_FRAME_SIZE)
                    .await
                    .is_err()
                {
                    let _ = write_json(
                        &mut browser_out,
                        &BrowserEnvelope::error(req_id, ErrorCode::Internal),
                        NMH_MAX_RESPONSE_SIZE,
                    )
                    .await;
                    continue;
                }
                let hs_resp = tokio::time::timeout(
                    Duration::from_secs(5),
                    read_json::<_, Envelope>(&mut d_stream, DEFAULT_MAX_FRAME_SIZE),
                )
                .await;
                match hs_resp {
                    Ok(Ok(Some(Envelope::Response {
                        payload: afflux_ipc::ResponsePayload::Handshake(_),
                        ..
                    }))) => {
                        handshake_sent = true;
                    }
                    Ok(Ok(Some(Envelope::Response {
                        payload: afflux_ipc::ResponsePayload::Error(err),
                        ..
                    }))) if err.code == ErrorCode::VersionMismatch => {
                        let _ = write_json(
                            &mut browser_out,
                            &BrowserEnvelope::error(req_id, ErrorCode::VersionMismatch),
                            NMH_MAX_RESPONSE_SIZE,
                        )
                        .await;
                        continue;
                    }
                    _ => {
                        let _ = write_json(
                            &mut browser_out,
                            &BrowserEnvelope::error(req_id, ErrorCode::Internal),
                            NMH_MAX_RESPONSE_SIZE,
                        )
                        .await;
                        continue;
                    }
                }
            }

            let mut d_conn = split_daemon_conn(d_stream);
            match handle_browser_frame(
                env,
                &mut d_conn.writer,
                &mut browser_out,
                &mut handshake_sent,
            )
            .await
            {
                FrameOutcome::Ok => daemon = Some(d_conn),
                FrameOutcome::DaemonDisconnected => {
                    handshake_sent = false;
                    let _ = write_json(
                        &mut browser_out,
                        &BrowserEnvelope::error(req_id, ErrorCode::Internal),
                        NMH_MAX_RESPONSE_SIZE,
                    )
                    .await;
                }
                FrameOutcome::BrowserClosed => break,
            }
        }
    }

    stdin_task.abort();
}

async fn handle_browser_frame(
    env: Envelope,
    daemon: &mut WriteHalf<IpcStream>,
    browser_out: &mut tokio::io::Stdout,
    handshake_sent: &mut bool,
) -> FrameOutcome {
    let Envelope::Request { v, id, command } = env else {
        return FrameOutcome::Ok;
    };

    if v != PROTOCOL_VERSION {
        return if write_json(
            browser_out,
            &BrowserEnvelope::error(id, ErrorCode::VersionMismatch),
            NMH_MAX_RESPONSE_SIZE,
        )
        .await
        .is_ok()
        {
            FrameOutcome::Ok
        } else {
            FrameOutcome::BrowserClosed
        };
    }

    if !is_allowed_for_nmh(&command) {
        return if write_json(
            browser_out,
            &BrowserEnvelope::error(id, ErrorCode::Forbidden),
            NMH_MAX_RESPONSE_SIZE,
        )
        .await
        .is_ok()
        {
            FrameOutcome::Ok
        } else {
            FrameOutcome::BrowserClosed
        };
    }

    let safe_cmd = match command {
        Command::Handshake(mut hs) => {
            hs.client = ClientKind::Nmh;
            *handshake_sent = true;
            Command::Handshake(hs)
        }
        Command::AddDownload(req) => Command::AddDownload(sanitize_browser_add_request(req)),
        other => other,
    };

    if !*handshake_sent {
        return if write_json(
            browser_out,
            &BrowserEnvelope::error(id, ErrorCode::HandshakeRequired),
            NMH_MAX_RESPONSE_SIZE,
        )
        .await
        .is_ok()
        {
            FrameOutcome::Ok
        } else {
            FrameOutcome::BrowserClosed
        };
    }

    let forwarded = Envelope::Request {
        v: PROTOCOL_VERSION,
        id,
        command: safe_cmd,
    };
    if write_json(daemon, &forwarded, DEFAULT_MAX_FRAME_SIZE)
        .await
        .is_ok()
    {
        FrameOutcome::Ok
    } else {
        FrameOutcome::DaemonDisconnected
    }
}

fn project_to_browser(env: Envelope) -> Option<BrowserEnvelope> {
    match env {
        Envelope::Response { v, id, payload } => Some(BrowserEnvelope::Response {
            v,
            id,
            payload: BrowserResponsePayload::from(&payload),
        }),
        Envelope::Event { v, event } => Some(BrowserEnvelope::Event {
            v,
            event: BrowserEvent::from(&event),
        }),
        Envelope::Request { .. } => None,
    }
}
