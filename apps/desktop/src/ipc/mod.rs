mod commands;
mod events;

use crate::models::refresh_ui_model;
use crate::state::{SPARKLINE_LEN, SharedViewState, UiCmd};
use crate::ui::MainWindow;
use afflux_ipc::{
    ClientKind, Command, DEFAULT_MAX_FRAME_SIZE, DownloadInfo, DownloadState, Envelope, ErrorCode,
    HandshakeRequest, IpcStream, ListDownloadsRequest, PROTOCOL_VERSION, ResponsePayload,
    default_endpoint, read_json, write_json,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub(crate) struct IpcSession {
    pub(crate) refresh_req_id: Option<u64>,
    pub(crate) extract_req_id: Option<u64>,
    pub(crate) playlist_req_id: Option<u64>,
    pub(crate) media_add_req_ids: std::collections::HashSet<u64>,
    pub(crate) sidecar_req_id: Option<u64>,
    pub(crate) update_req_id: Option<u64>,
    pub(crate) settings_save_req_id: Option<u64>,
    pub(crate) probe_grabber_req_id: Option<u64>,
    pub(crate) extract_archive_req: Option<(u64, u64)>,
    pub(crate) banner_deadline: Option<Instant>,
    pub(crate) staging_list: BTreeMap<u64, DownloadInfo>,
    pub(crate) list_req_id: Option<u64>,
    pub(crate) dirty: bool,
    pub(crate) last_speed_sample: u64,
    pub(crate) autostart_allowed: bool,
    pub(crate) next_id: u64,
}

pub(crate) enum CmdOutcome {
    Continue,
    Reconnect,
    Quit,
}

pub(crate) fn default_daemon_bin() -> PathBuf {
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

pub(crate) fn spawn_daemon_detached(daemon_bin: &Path, endpoint: &str) -> std::io::Result<()> {
    let mut cmd = std::process::Command::new(daemon_bin);
    cmd.arg("--endpoint")
        .arg(endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    #[allow(unsafe_code)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setsid()` is async-signal-safe and detaches affluxd into a new session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    let child = cmd.spawn()?;
    #[cfg(unix)]
    let _ = std::thread::Builder::new()
        .name("afflux-reap".into())
        .spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
    #[cfg(not(unix))]
    drop(child);

    Ok(())
}

pub(crate) async fn connect_with_autostart(
    endpoint: &str,
    allow_spawn: bool,
) -> Result<IpcStream, String> {
    if let Ok(s) = IpcStream::connect(endpoint).await {
        return Ok(s);
    }
    if !allow_spawn {
        return Err(
            "affluxd is not running (auto-start paused after the daemon was \
             shut down; press Retry to start it again)"
                .to_string(),
        );
    }
    let bin = default_daemon_bin();
    spawn_daemon_detached(&bin, endpoint)
        .map_err(|e| format!("Could not auto-start affluxd ({}): {e}", bin.display()))?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match IpcStream::connect(endpoint).await {
            Ok(s) => return Ok(s),
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => {
                return Err(format!("affluxd did not become ready: {e}"));
            }
        }
    }
}

pub(crate) async fn ipc_worker(
    weak: slint::Weak<MainWindow>,
    state: Arc<Mutex<SharedViewState>>,
    mut cmd_rx: mpsc::Receiver<UiCmd>,
) {
    let endpoint = default_endpoint();
    let mut next_id: u64 = 1;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    // Auto-start affluxd on first connect and on explicit Retry only. After a
    // successful connection, a later daemon exit (e.g. an explicit Shutdown)
    // must stick while this window stays open: reconnect attempts then only
    // try to connect, and the Retry button re-arms auto-start.
    let mut autostart_allowed = true;

    loop {
        if let Ok(mut g) = state.lock() {
            g.media_track_meta.clear();
            g.media_source_url.clear();
            g.media_title = None;
            g.media_best_audio_url = None;
            g.media_thumbnail_url = None;
            g.media_subtitle_options.clear();
            g.playlist_items.clear();
        }
        update_ui(&weak, |win| {
            win.set_connected(false);
            win.set_settings_loaded(false);
            win.set_media_loading(false);
            win.set_settings_sidecars_busy(false);
            win.set_connection_label("Connecting...".into());
        });

        let stream = match connect_with_autostart(&endpoint, autostart_allowed).await {
            Ok(s) => s,
            Err(err) => {
                update_ui(&weak, move |win| {
                    win.set_connected(false);
                    win.set_connection_label("Disconnected".into());
                    win.set_status_banner(err.into());
                });
                // Wait for explicit Retry button click or exit.
                loop {
                    match cmd_rx.recv().await {
                        Some(UiCmd::Reconnect) => {
                            autostart_allowed = true;
                            break;
                        }
                        Some(_) => {}
                        None => return,
                    }
                }
                continue;
            }
        };

        let (mut reader, mut writer) = tokio::io::split(stream);
        let (in_tx, mut in_rx) = mpsc::channel::<Envelope>(128);
        let reader_task = tokio::spawn(async move {
            while let Ok(Some(env)) =
                read_json::<_, Envelope>(&mut reader, DEFAULT_MAX_FRAME_SIZE).await
            {
                if in_tx.send(env).await.is_err() {
                    break;
                }
            }
        });

        // 1. Handshake
        let hs_id = next_id;
        next_id += 1;
        let hs = Envelope::Request {
            v: PROTOCOL_VERSION,
            id: hs_id,
            command: Command::Handshake(HandshakeRequest {
                protocol_version: PROTOCOL_VERSION,
                client: ClientKind::Desktop,
                client_version: env!("CARGO_PKG_VERSION").into(),
            }),
        };
        if write_json(&mut writer, &hs, DEFAULT_MAX_FRAME_SIZE)
            .await
            .is_err()
        {
            reader_task.abort();
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }
        match tokio::time::timeout(Duration::from_secs(5), in_rx.recv()).await {
            Ok(Some(Envelope::Response {
                payload: ResponsePayload::Handshake(_),
                ..
            })) => {
                autostart_allowed = false;
            }
            Ok(Some(Envelope::Response {
                payload: ResponsePayload::Error(err),
                ..
            })) if err.code == ErrorCode::VersionMismatch => {
                let msg = format!(
                    "Protocol version mismatch with affluxd: {}. Restart with matching versions.",
                    err.message
                );
                update_ui(&weak, move |win| {
                    win.set_connected(false);
                    win.set_version_mismatch(true);
                    win.set_connection_label("Version mismatch".into());
                    win.set_status_banner(msg.into());
                });
                reader_task.abort();
                return;
            }
            _ => {
                reader_task.abort();
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        }

        // 2. SubscribeEvents BEFORE paginated ListDownloads (prevents missing updates!).
        let sub_id = next_id;
        next_id += 1;
        if write_json(
            &mut writer,
            &Envelope::Request {
                v: PROTOCOL_VERSION,
                id: sub_id,
                command: Command::SubscribeEvents,
            },
            DEFAULT_MAX_FRAME_SIZE,
        )
        .await
        .is_err()
        {
            reader_task.abort();
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        // 3. Initial paginated ListDownloads + status + settings. Any failed
        // initial send means this connection is unusable: do not report
        // "Connected" for a half-initialized session.
        // Keep single latest-only slots for UI-state-owning requests so older replies
        // cannot overwrite newer modal state; keep HashSet only for additive media adds.
        let mut sess = IpcSession {
            refresh_req_id: None,
            extract_req_id: None,
            playlist_req_id: None,
            media_add_req_ids: std::collections::HashSet::new(),
            sidecar_req_id: None,
            update_req_id: None,
            settings_save_req_id: None,
            probe_grabber_req_id: None,
            extract_archive_req: None,
            banner_deadline: None,
            staging_list: BTreeMap::new(),
            list_req_id: None,
            dirty: false,
            last_speed_sample: 0,
            autostart_allowed,
            next_id,
        };
        sess.list_req_id = send_req(
            &mut writer,
            &mut sess.next_id,
            Command::ListDownloads(ListDownloadsRequest {
                cursor: None,
                limit: Some(200),
                filter: None,
                category: None,
                queue_id: None,
                search: None,
            }),
        )
        .await;
        let status_sent = send_req(&mut writer, &mut sess.next_id, Command::GetDaemonStatus).await;
        let settings_sent = send_req(&mut writer, &mut sess.next_id, Command::GetSettings).await;
        let _ = send_req(&mut writer, &mut sess.next_id, Command::ListQueues).await;
        let _ = send_req(&mut writer, &mut sess.next_id, Command::GetProxyStatus).await;
        let _ = send_req(&mut writer, &mut sess.next_id, Command::ListLinkGrabber).await;
        let _ = send_req(&mut writer, &mut sess.next_id, Command::ListPackages).await;
        let _ = send_req(&mut writer, &mut sess.next_id, Command::ListSchedules).await;
        let _ = send_req(&mut writer, &mut sess.next_id, Command::ListPackagizerRules).await;
        let _ = send_req(
            &mut writer,
            &mut sess.next_id,
            Command::GetArchivePasswordStatus,
        )
        .await;
        if sess.list_req_id.is_none() || status_sent.is_none() || settings_sent.is_none() {
            reader_task.abort();
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        update_ui(&weak, |win| {
            win.set_connected(true);
            win.set_version_mismatch(false);
            win.set_status_banner(slint::SharedString::default());
            win.set_connection_label("Connected to affluxd".into());
        });

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if sess.banner_deadline.is_some_and(|d| Instant::now() >= d) {
                        sess.banner_deadline = None;
                        update_ui(&weak, |win| {
                            if win.get_connected() {
                                win.set_status_banner(slint::SharedString::default());
                            }
                        });
                    }
                    let agg_speed = if let Ok(mut g) = state.lock() {
                        let sum: u64 = g
                            .downloads
                            .values()
                            .filter(|d| d.state == DownloadState::Downloading)
                            .map(|d| d.speed_bps)
                            .sum();
                        g.speeds.push_back(sum);
                        while g.speeds.len() > SPARKLINE_LEN {
                            g.speeds.pop_front();
                        }
                        sum
                    } else {
                        0
                    };
                    if sess.dirty || agg_speed != sess.last_speed_sample || agg_speed > 0 {
                        sess.last_speed_sample = agg_speed;
                        sess.dirty = false;
                        let st = state.clone();
                        update_ui(&weak, move |win| refresh_ui_model(win, &st));
                    }
                }
                maybe_env = in_rx.recv() => {
                    let Some(env) = maybe_env else {
                        break;
                    };
                    match env {
                        Envelope::Response { id, payload, .. } => {
                            events::handle_response(&mut sess, &mut writer, &weak, &state, id, payload).await;
                        }
                        Envelope::Event { event, .. } => {
                            events::handle_event(&mut sess, &mut writer, &weak, &state, event).await;
                        }
                        Envelope::Request { .. } => {}
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        reader_task.abort();
                        return;
                    };
                    match commands::handle_ui_cmd(&mut sess, &mut writer, &weak, &state, cmd).await {
                        CmdOutcome::Continue => {}
                        CmdOutcome::Reconnect => {
                            autostart_allowed = sess.autostart_allowed;
                            break;
                        }
                        CmdOutcome::Quit => {
                            reader_task.abort();
                            return;
                        }
                    }
                }
            }
            autostart_allowed = sess.autostart_allowed;
        }

        reader_task.abort();
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
}

pub(crate) async fn send_req(
    writer: &mut tokio::io::WriteHalf<IpcStream>,
    next_id: &mut u64,
    command: Command,
) -> Option<u64> {
    let id = *next_id;
    *next_id += 1;
    let env = Envelope::Request {
        v: PROTOCOL_VERSION,
        id,
        command,
    };
    write_json(writer, &env, DEFAULT_MAX_FRAME_SIZE)
        .await
        .ok()
        .map(|_| id)
}

pub(crate) fn update_ui<F: FnOnce(&MainWindow) + Send + 'static>(
    weak: &slint::Weak<MainWindow>,
    f: F,
) {
    let w = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = w.upgrade() {
            f(&win);
        }
    });
}
