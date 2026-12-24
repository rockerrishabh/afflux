#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use afflux_ipc::{
    AddDownloadRequest, ClientKind, Command, DEFAULT_MAX_FRAME_SIZE, DaemonSettings, DownloadEvent,
    DownloadInfo, DownloadState, Envelope, ErrorCode, HandshakeRequest, IpcStream,
    ListDownloadsRequest, PROTOCOL_VERSION, RefreshDownloadUrlRequest, ResponsePayload,
    default_endpoint, read_json, write_json,
};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

#[allow(clippy::todo)]
mod ui {
    slint::include_modules!();
}

use ui::{DownloadRow, MainWindow};

const SPARKLINE_LEN: usize = 40;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiPrefs {
    dark_mode: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self { dark_mode: true }
    }
}

fn prefs_path() -> PathBuf {
    ProjectDirs::from("io", "afflux", "afflux")
        .map(|p| p.config_dir().join("ui-prefs.json"))
        .unwrap_or_else(|| std::env::temp_dir().join("afflux-ui-prefs.json"))
}

fn load_prefs() -> UiPrefs {
    fs::read_to_string(prefs_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_prefs(prefs: &UiPrefs) {
    let path = prefs_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(prefs) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
}

enum UiCmd {
    Reconnect,
    AddDownload {
        url: String,
        filename: Option<String>,
    },
    Pause(u64),
    Resume(u64),
    Cancel(u64),
    PauseAll,
    ResumeAll,
    RefreshLink {
        id: u64,
        url: String,
        cookies: Option<String>,
        referer: Option<String>,
        user_agent: Option<String>,
    },
    FetchSettings,
    SaveSettings(DaemonSettings),
}

#[derive(Clone)]
struct SharedViewState {
    downloads: BTreeMap<u64, DownloadInfo>,
    speeds: VecDeque<u64>,
    selected_id: Option<u64>,
    active_filter: String,
    sort_column: String,
    sort_ascending: bool,
}

impl Default for SharedViewState {
    fn default() -> Self {
        Self {
            downloads: BTreeMap::new(),
            speeds: VecDeque::from(vec![0u64; SPARKLINE_LEN]),
            selected_id: None,
            active_filter: "all".into(),
            sort_column: "id".into(),
            sort_ascending: false,
        }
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

fn spawn_daemon_detached(daemon_bin: &Path, endpoint: &str) -> std::io::Result<()> {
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

fn main() {
    let prefs = load_prefs();
    let window = MainWindow::new().expect("create Slint MainWindow");
    window.set_dark_mode(prefs.dark_mode);

    let view_state = Arc::new(Mutex::new(SharedViewState::default()));
    let check_updates_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCmd>(64);

    let weak = window.as_weak();
    let state_for_worker = view_state.clone();
    let cu_for_worker = check_updates_flag.clone();
    std::thread::Builder::new()
        .name("afflux-desktop-ipc".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio current_thread runtime");
            rt.block_on(ipc_worker(weak, state_for_worker, cu_for_worker, cmd_rx));
        })
        .expect("spawn IPC worker thread");

    // Theme toggle
    {
        let w = window.as_weak();
        window.on_toggle_theme(move || {
            if let Some(win) = w.upgrade() {
                let next = !win.get_dark_mode();
                win.set_dark_mode(next);
                save_prefs(&UiPrefs { dark_mode: next });
            }
        });
    }

    // Retry connect
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_retry_connect(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::Reconnect, Some(&win));
            }
        });
    }

    // Filter tabs
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_filter_changed(move |filter| {
            if let Ok(mut g) = st.lock() {
                g.active_filter = filter.to_string();
            }
            if let Some(win) = w.upgrade() {
                win.set_active_filter(filter);
                refresh_ui_model(&win, &st);
            }
        });
    }

    // Sort columns
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_sort_changed(move |col| {
            let col_s = col.to_string();
            let asc = if let Ok(mut g) = st.lock() {
                if g.sort_column == col_s {
                    g.sort_ascending = !g.sort_ascending;
                } else {
                    g.sort_column = col_s.clone();
                    g.sort_ascending = true;
                }
                g.sort_ascending
            } else {
                false
            };
            if let Some(win) = w.upgrade() {
                win.set_sort_column(col);
                win.set_sort_ascending(asc);
                refresh_ui_model(&win, &st);
            }
        });
    }

    // Row selection
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_select_row(move |id| {
            if let Ok(mut g) = st.lock() {
                g.selected_id = id.trim().parse::<u64>().ok();
            }
            if let Some(win) = w.upgrade() {
                win.set_selected_id(id);
                refresh_ui_model(&win, &st);
            }
        });
    }

    // Add download
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_add_download(move |url, filename| {
            let u = url.trim().to_string();
            if u.is_empty() {
                return;
            }
            let f = {
                let t = filename.trim();
                (!t.is_empty()).then(|| t.to_string())
            };
            if let Some(win) = w.upgrade() {
                // While disconnected the worker would discard this command:
                // keep the typed URL in the field and say so, instead of
                // clearing it and silently losing the download.
                if !win.get_connected() {
                    win.set_status_banner(
                        "Not connected to affluxd — download not started. \
                         Use Retry to reconnect, then press Enter again."
                            .into(),
                    );
                    return;
                }
                // Only clear the input when the command was actually queued.
                if enqueue(
                    &tx,
                    UiCmd::AddDownload {
                        url: u,
                        filename: f,
                    },
                    Some(&win),
                ) {
                    win.set_add_url(SharedString::default());
                    win.set_add_filename(SharedString::default());
                }
            }
        });
    }

    // Pause / Resume / Cancel / PauseAll / ResumeAll
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_pause_selected(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
            {
                enqueue(&tx, UiCmd::Pause(id), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_resume_selected(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
            {
                enqueue(&tx, UiCmd::Resume(id), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_open_cancel_dialog(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
            {
                let label = st.lock().ok().and_then(|g| {
                    g.downloads
                        .get(&id)
                        .map(|info| format!("{} (#{id})", info.filename))
                });
                win.set_cancel_target_label(
                    label.unwrap_or_else(|| format!("download #{id}")).into(),
                );
                // Remember the target independently of the (filter-sensitive)
                // selection, so confirmation still hits the dialog's download
                // even if the filter changes while it is open.
                win.set_cancel_target_id(id.to_string().into());
                win.set_show_cancel_dialog(true);
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_confirm_cancel(move || {
            if let Some(win) = w.upgrade() {
                if !win.get_connected() {
                    // Keep the dialog open with an explicit failure instead of
                    // closing it as if the cancel had been sent.
                    win.set_status_banner(
                        "Not connected to affluxd — cancel not sent. Reconnect and try again."
                            .into(),
                    );
                    return;
                }
                let target = win.get_cancel_target_id().trim().parse::<u64>().ok();
                if let Some(id) = target {
                    // Close only once the command is actually queued; a full
                    // channel keeps the dialog (and the failure banner from
                    // enqueue) visible for a retry.
                    if enqueue(&tx, UiCmd::Cancel(id), Some(&win)) {
                        win.set_show_cancel_dialog(false);
                    }
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_pause_all(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::PauseAll, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_resume_all(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::ResumeAll, Some(&win));
            }
        });
    }

    // Refresh Expired Link modal
    {
        let w = window.as_weak();
        window.on_open_refresh_dialog(move || {
            if let Some(win) = w.upgrade()
                && parse_selected_id(&win).is_some()
            {
                win.set_refresh_url(SharedString::default());
                win.set_refresh_cookie(SharedString::default());
                win.set_refresh_referer(SharedString::default());
                win.set_refresh_user_agent(SharedString::default());
                win.set_refresh_error(SharedString::default());
                win.set_show_refresh_dialog(true);
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_submit_refresh(move |url, cookie, referer, ua| {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
            {
                enqueue(
                    &tx,
                    UiCmd::RefreshLink {
                        id,
                        url: url.trim().to_string(),
                        cookies: non_empty(cookie.as_str()),
                        referer: non_empty(referer.as_str()),
                        user_agent: non_empty(ua.as_str()),
                    },
                    Some(&win),
                );
            }
        });
    }

    // Settings modal
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_open_settings_dialog(move || {
            if let Some(win) = w.upgrade() {
                win.set_settings_note(SharedString::default());
                win.set_show_settings_dialog(true);
                enqueue(&tx, UiCmd::FetchSettings, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let cu = check_updates_flag.clone();
        window.on_save_settings(move |dir, speed_kbps, proxy, max_conc, conns| {
            let kbps = match parse_speed_kbps(&speed_kbps) {
                Some(v) => v,
                None => {
                    if let Some(win) = w.upgrade() {
                        win.set_settings_note(format!(
                            "Invalid speed limit \"{}\": use a number like 500, 500k or 2m (KB/s), or leave empty for unlimited.",
                            speed_kbps.trim()
                        ).into());
                    }
                    return;
                }
            };
            let max_concurrent = max_conc.trim().parse::<u32>().unwrap_or(3).max(1);
            let default_connections = conns.trim().parse::<u8>().unwrap_or(4).clamp(1, 16);
            if let Some(win) = w.upgrade() {
                win.set_settings_note("Saving…".into());
                if !enqueue(
                    &tx,
                    UiCmd::SaveSettings(DaemonSettings {
                        default_download_dir: dir.trim().to_string(),
                        global_speed_limit_bps: kbps.saturating_mul(1024),
                        proxy_url: non_empty(proxy.as_str()),
                        max_concurrent,
                        default_connections,
                        check_updates_enabled: cu.load(std::sync::atomic::Ordering::Relaxed),
                    }),
                    Some(&win),
                ) {
                    win.set_settings_note("Save failed: command queue full.".into());
                }
            }
        });
    }

    window.run().expect("run Slint event loop");
}

/// Enqueues a worker command, reporting a dropped action instead of silently
/// losing it when the bounded command channel is full or closed.
fn enqueue(tx: &mpsc::Sender<UiCmd>, cmd: UiCmd, win: Option<&MainWindow>) -> bool {
    match tx.try_send(cmd) {
        Ok(()) => true,
        Err(_) => {
            if let Some(win) = win {
                win.set_status_banner("Command queue full — action not sent, please retry.".into());
            }
            false
        }
    }
}

fn parse_selected_id(win: &MainWindow) -> Option<u64> {
    win.get_selected_id().trim().parse::<u64>().ok()
}

/// Parses the settings speed-limit field (KB/s) into KB/s. Accepts a plain
/// number ("500"), suffixed forms ("500k", "2m", "1gb" — multipliers are
/// KB-based), and empty as 0 (unlimited). Anything else is `None` so the
/// caller can refuse the save instead of silently treating garbage as 0
/// (which would remove the limit the user meant to set).
fn parse_speed_kbps(text: &str) -> Option<u64> {
    let t = text.trim().to_ascii_lowercase();
    if t.is_empty() {
        return Some(0);
    }
    let split = t.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(t.len());
    let (digits, suffix) = t.split_at(split);
    let multiplier: u64 = match suffix {
        "" | "k" | "kb" | "kbps" | "kib" | "kibps" => 1,
        "m" | "mb" | "mbps" | "mib" | "mibps" => 1024,
        "g" | "gb" | "gbps" | "gib" | "gibps" => 1024 * 1024,
        _ => return None,
    };
    // Checked multiplication (suffix conversion AND the later KB/s -> B/s
    // conversion by the caller): an overflowing value is rejected as invalid
    // input instead of saturating into an enormous effective limit.
    digits
        .parse::<u64>()
        .ok()
        .and_then(|v| v.checked_mul(multiplier))
        .filter(|kbps| kbps.checked_mul(1024).is_some())
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

async fn connect_with_autostart(endpoint: &str, allow_spawn: bool) -> Result<IpcStream, String> {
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

async fn ipc_worker(
    weak: slint::Weak<MainWindow>,
    state: Arc<Mutex<SharedViewState>>,
    check_updates_flag: Arc<std::sync::atomic::AtomicBool>,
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
        update_ui(&weak, |win| {
            win.set_connected(false);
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
                while let Some(cmd) = cmd_rx.recv().await {
                    if matches!(cmd, UiCmd::Reconnect) {
                        autostart_allowed = true;
                        break;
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
        let mut refresh_req_id: Option<u64> = None;
        let mut settings_save_pending = false;
        let mut banner_deadline: Option<Instant> = None;
        let mut staging_list = BTreeMap::<u64, DownloadInfo>::new();
        let mut list_req_id = send_req(
            &mut writer,
            &mut next_id,
            Command::ListDownloads(ListDownloadsRequest {
                cursor: None,
                limit: Some(200),
                filter: None,
            }),
        )
        .await;
        let status_sent = send_req(&mut writer, &mut next_id, Command::GetDaemonStatus).await;
        let settings_sent = send_req(&mut writer, &mut next_id, Command::GetSettings).await;
        if list_req_id.is_none() || status_sent.is_none() || settings_sent.is_none() {
            reader_task.abort();
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        }

        update_ui(&weak, |win| {
            win.set_connected(true);
            win.set_version_mismatch(false);
            win.set_status_banner(SharedString::default());
            win.set_connection_label("Connected to affluxd".into());
        });

        let mut dirty = false;
        let mut last_speed_sample: u64 = 0;

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if banner_deadline.is_some_and(|d| Instant::now() >= d) {
                        banner_deadline = None;
                        update_ui(&weak, |win| {
                            if win.get_connected() {
                                win.set_status_banner(SharedString::default());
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
                    if dirty || agg_speed != last_speed_sample {
                        last_speed_sample = agg_speed;
                        dirty = false;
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
                            match payload {
                                ResponsePayload::DownloadList { downloads, next_cursor } => {
                                    if list_req_id == Some(id) {
                                        for d in downloads {
                                            staging_list.insert(d.id, d);
                                        }
                                        if let Some(next) = next_cursor {
                                            list_req_id = send_req(
                                                &mut writer,
                                                &mut next_id,
                                                Command::ListDownloads(ListDownloadsRequest {
                                                    cursor: Some(next),
                                                    limit: Some(200),
                                                    filter: None,
                                                }),
                                            ).await;
                                        } else {
                                            if let Ok(mut g) = state.lock() {
                                                g.downloads = std::mem::take(&mut staging_list);
                                            }
                                            list_req_id = None;
                                            dirty = true;
                                        }
                                    }
                                }
                                ResponsePayload::Download(info) => {
                                    if let Ok(mut g) = state.lock() {
                                        g.downloads.insert(info.id, info);
                                    }
                                    dirty = true;
                                }
                                ResponsePayload::DaemonStatus(st_info) => {
                                    let warning = if st_info.session_only_auth {
                                        st_info
                                            .session_only_notice
                                            .clone()
                                            .unwrap_or_else(|| "OS keyring unavailable; running in session-only credential mode.".into())
                                    } else {
                                        String::new()
                                    };
                                    let kr_label = if st_info.key_corrupt {
                                        "Corrupt (session-only fallback active)".to_string()
                                    } else if st_info.session_only_auth {
                                        "Unavailable (session-only RAM mode)".to_string()
                                    } else {
                                        "Active (encrypted at rest)".to_string()
                                    };
                                    let restart_note = if st_info.proxy_restart_required {
                                        "Proxy or concurrency change takes effect after restarting affluxd.".to_string()
                                    } else {
                                        String::new()
                                    };
                                    update_ui(&weak, move |win| {
                                        win.set_keyring_warning(warning.into());
                                        win.set_settings_keyring_status(kr_label.into());
                                        if !restart_note.is_empty() {
                                            win.set_settings_note(restart_note.into());
                                        }
                                    });
                                }
                                ResponsePayload::Settings(cfg) => {
                                    let was_save = settings_save_pending;
                                    settings_save_pending = false;
                                    check_updates_flag.store(
                                        cfg.check_updates_enabled,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );
                                    update_ui(&weak, move |win| {
                                        win.set_settings_download_dir(cfg.default_download_dir.into());
                                        win.set_settings_speed_kbps((cfg.global_speed_limit_bps / 1024).to_string().into());
                                        win.set_settings_proxy(cfg.proxy_url.unwrap_or_default().into());
                                        win.set_settings_max_concurrent(cfg.max_concurrent.to_string().into());
                                        win.set_settings_connections(cfg.default_connections.to_string().into());
                                        if was_save {
                                            win.set_settings_note("Settings saved.".into());
                                        }
                                    });
                                    if was_save {
                                        let _ = send_req(&mut writer, &mut next_id, Command::GetDaemonStatus).await;
                                    }
                                }
                                ResponsePayload::Ok => {
                                    if refresh_req_id == Some(id) {
                                        refresh_req_id = None;
                                        update_ui(&weak, |win| {
                                            win.set_show_refresh_dialog(false);
                                            win.set_refresh_error(SharedString::default());
                                        });
                                    }
                                }
                                ResponsePayload::Error(err) => {
                                    let msg = err.message;
                                    if settings_save_pending {
                                        settings_save_pending = false;
                                        update_ui(&weak, move |win| {
                                            win.set_settings_note(format!("Save failed: {msg}").into());
                                        });
                                    } else if refresh_req_id == Some(id) {
                                        refresh_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_refresh_error(msg.into());
                                        });
                                    } else {
                                        // Routine per-request error: the connection is
                                        // still alive, so show a transient banner (no
                                        // Retry affordance - see main.slint) that the
                                        // tick handler clears after a few seconds.
                                        banner_deadline = Some(Instant::now() + Duration::from_secs(5));
                                        update_ui(&weak, move |win| {
                                            win.set_status_banner(msg.into());
                                        });
                                    }
                                }
                                ResponsePayload::Handshake(_)
                                | ResponsePayload::Pong
                                | ResponsePayload::SidecarStatus(_)
                                | ResponsePayload::UpdateCheck(_)
                                | ResponsePayload::MediaInfo(_) => {}
                            }
                        }
                        Envelope::Event { event, .. } => match event {
                            DownloadEvent::Added { download } => {
                                if let Ok(mut g) = state.lock() {
                                    // While a paginated list is in flight, events must
                                    // land in the staging snapshot; the final page
                                    // replaces the live map with it wholesale.
                                    let map = if list_req_id.is_some() {
                                        &mut staging_list
                                    } else {
                                        &mut g.downloads
                                    };
                                    map.insert(download.id, download);
                                }
                                dirty = true;
                            }
                            DownloadEvent::Progress {
                                id,
                                state: st_val,
                                downloaded_bytes,
                                total_bytes,
                                speed_bps,
                            } => {
                                if let Ok(mut g) = state.lock() {
                                    let map = if list_req_id.is_some() {
                                        &mut staging_list
                                    } else {
                                        &mut g.downloads
                                    };
                                    if let Some(row) = map.get_mut(&id) {
                                        row.state = st_val;
                                        row.downloaded_bytes = downloaded_bytes;
                                        row.total_bytes = total_bytes;
                                        row.speed_bps = speed_bps;
                                        dirty = true;
                                    }
                                }
                            }
                            DownloadEvent::StateChanged {
                                id,
                                state: st_val,
                                error_code,
                                error,
                            } => {
                                if let Ok(mut g) = state.lock() {
                                    let map = if list_req_id.is_some() {
                                        &mut staging_list
                                    } else {
                                        &mut g.downloads
                                    };
                                    if let Some(row) = map.get_mut(&id) {
                                        row.state = st_val;
                                        row.error_code = error_code;
                                        row.error = error;
                                        if st_val != DownloadState::Downloading {
                                            row.speed_bps = 0;
                                        }
                                        dirty = true;
                                    }
                                }
                            }
                            DownloadEvent::Completed { id, total_bytes } => {
                                if let Ok(mut g) = state.lock() {
                                    let map = if list_req_id.is_some() {
                                        &mut staging_list
                                    } else {
                                        &mut g.downloads
                                    };
                                    if let Some(row) = map.get_mut(&id) {
                                        row.state = DownloadState::Completed;
                                        row.total_bytes = Some(total_bytes);
                                        row.downloaded_bytes = total_bytes;
                                        row.speed_bps = 0;
                                        dirty = true;
                                    }
                                }
                            }
                            DownloadEvent::ResyncRequired { .. } => {
                                staging_list.clear();
                                list_req_id = send_req(
                                    &mut writer,
                                    &mut next_id,
                                    Command::ListDownloads(ListDownloadsRequest {
                                        cursor: None,
                                        limit: Some(200),
                                        filter: None,
                                    }),
                                ).await;
                            }
                        },
                        Envelope::Request { .. } => {}
                    }
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(cmd) = maybe_cmd else {
                        reader_task.abort();
                        return;
                    };
                    match cmd {
                        UiCmd::Reconnect => {
                            autostart_allowed = true;
                            break;
                        }
                        UiCmd::AddDownload { url, filename } => {
                            let _ = send_req(&mut writer, &mut next_id, Command::AddDownload(AddDownloadRequest {
                                url,
                                output_dir: None,
                                filename,
                                connections: None,
                                overwrite_mode: None,
                                post_action: None,
                                headers: BTreeMap::new(),
                                cookies: None,
                                referer: None,
                                user_agent: None,
                            })).await;
                        }
                        UiCmd::Pause(id) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::PauseDownload { id }).await;
                        }
                        UiCmd::Resume(id) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ResumeDownload { id }).await;
                        }
                        UiCmd::Cancel(id) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::CancelDownload { id }).await;
                        }
                        UiCmd::PauseAll => {
                            let _ = send_req(&mut writer, &mut next_id, Command::PauseAll).await;
                        }
                        UiCmd::ResumeAll => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ResumeAll).await;
                        }
                        UiCmd::RefreshLink { id, url, cookies, referer, user_agent } => {
                            refresh_req_id = send_req(&mut writer, &mut next_id, Command::RefreshDownloadUrl(RefreshDownloadUrlRequest {
                                id,
                                url,
                                headers: BTreeMap::new(),
                                cookies,
                                referer,
                                user_agent,
                            })).await;
                        }
                        UiCmd::FetchSettings => {
                            let _ = send_req(&mut writer, &mut next_id, Command::GetSettings).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::GetDaemonStatus).await;
                        }
                        UiCmd::SaveSettings(cfg) => {
                            // "Saved" is only reported once the daemon's Settings
                            // response (or its error) comes back.
                            settings_save_pending = send_req(&mut writer, &mut next_id, Command::UpdateSettings(cfg)).await.is_some();
                            if !settings_save_pending {
                                banner_deadline = Some(Instant::now() + Duration::from_secs(5));
                                update_ui(&weak, |win| {
                                    win.set_settings_note("Save failed: daemon unreachable.".into());
                                });
                            }
                        }
                    }
                }
            }
        }

        reader_task.abort();
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
}

async fn send_req(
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

fn update_ui<F: FnOnce(&MainWindow) + Send + 'static>(weak: &slint::Weak<MainWindow>, f: F) {
    let w = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(win) = w.upgrade() {
            f(&win);
        }
    });
}

fn state_key(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Queued => "queued",
        DownloadState::Probing => "probing",
        DownloadState::Downloading => "downloading",
        DownloadState::Paused => "paused",
        DownloadState::Completed => "completed",
        DownloadState::Failed => "failed",
        DownloadState::Canceled => "canceled",
        DownloadState::RemoteChanged => "remote_changed",
    }
}

fn state_label(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Queued => "Queued",
        DownloadState::Probing => "Probing...",
        DownloadState::Downloading => "Downloading",
        DownloadState::Paused => "Paused",
        DownloadState::Completed => "Completed",
        DownloadState::Failed => "Failed",
        DownloadState::Canceled => "Canceled",
        DownloadState::RemoteChanged => "Changed",
    }
}

fn matches_filter(info: &DownloadInfo, filter: &str) -> bool {
    match filter {
        "downloading" => matches!(
            info.state,
            DownloadState::Downloading | DownloadState::Probing
        ),
        "queued" => info.state == DownloadState::Queued,
        "paused" => info.state == DownloadState::Paused,
        "completed" => info.state == DownloadState::Completed,
        "failed" => matches!(
            info.state,
            DownloadState::Failed | DownloadState::RemoteChanged
        ),
        _ => true,
    }
}

fn refresh_ui_model(win: &MainWindow, state: &Arc<Mutex<SharedViewState>>) {
    let Ok(mut guard) = state.lock() else {
        return;
    };

    let mut filtered: Vec<&DownloadInfo> = guard
        .downloads
        .values()
        .filter(|d| matches_filter(d, &guard.active_filter))
        .collect();

    filtered.sort_by(|a, b| {
        let ord = match guard.sort_column.as_str() {
            "filename" => a
                .filename
                .to_ascii_lowercase()
                .cmp(&b.filename.to_ascii_lowercase()),
            "host" => a
                .host
                .to_ascii_lowercase()
                .cmp(&b.host.to_ascii_lowercase()),
            "state" => state_key(a.state).cmp(state_key(b.state)),
            "progress" => {
                let pa = progress_ratio(a);
                let pb = progress_ratio(b);
                pa.total_cmp(&pb)
            }
            "size" => a.total_bytes.unwrap_or(0).cmp(&b.total_bytes.unwrap_or(0)),
            "speed" => a.speed_bps.cmp(&b.speed_bps),
            _ => a.id.cmp(&b.id),
        };
        if guard.sort_ascending {
            ord
        } else {
            ord.reverse()
        }
    });

    // A selection hidden by the active filter must not stay actionable:
    // toolbar shortcuts would otherwise target an invisible download. The
    // guard itself is cleared after the rows are built (filtered borrows it).
    let selected_hidden = guard
        .selected_id
        .is_some_and(|sel| !filtered.iter().any(|d| d.id == sel));
    let effective_selected = if selected_hidden {
        None
    } else {
        guard.selected_id
    };

    let rows: Vec<DownloadRow> = filtered
        .into_iter()
        .map(|info| {
            let ratio = progress_ratio(info);
            let progress_text = match info.total_bytes {
                Some(0) if info.state == DownloadState::Completed => "100%".into(),
                Some(_) => format!("{:.0}%", ratio * 100.0),
                None => format_bytes(info.downloaded_bytes),
            };
            DownloadRow {
                id: info.id.to_string().into(),
                filename: info.filename.clone().into(),
                host: info.host.clone().into(),
                status_label: state_label(info.state).into(),
                state_key: state_key(info.state).into(),
                progress_percent: ratio,
                progress_text: progress_text.into(),
                size_text: info
                    .total_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "Unknown".into())
                    .into(),
                speed_text: if info.state == DownloadState::Downloading && info.speed_bps > 0 {
                    format_speed(info.speed_bps).into()
                } else {
                    "—".into()
                },
                error_text: info.error.clone().unwrap_or_default().into(),
                selected: effective_selected == Some(info.id),
            }
        })
        .collect();

    if selected_hidden {
        guard.selected_id = None;
        win.set_selected_id(SharedString::default());
    }

    // Incremental path: when the row identity/order is unchanged (the common
    // periodic-refresh case), update only changed rows in place instead of
    // rebuilding and rematerializing the whole model every tick.
    let existing = win.get_rows();
    let model = existing.as_any().downcast_ref::<VecModel<DownloadRow>>();
    let same_shape = model.is_some_and(|m| {
        m.row_count() == rows.len()
            && (0..rows.len()).all(|i| m.row_data(i).map(|r| r.id == rows[i].id).unwrap_or(false))
    });
    match (model, same_shape) {
        (Some(model), true) => {
            for (i, row) in rows.into_iter().enumerate() {
                if model.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        }
        _ => win.set_rows(ModelRc::from(Rc::new(VecModel::from(rows)))),
    }

    let active_count = guard
        .downloads
        .values()
        .filter(|d| d.state == DownloadState::Downloading)
        .count();
    let total_count = guard.downloads.len();
    win.set_counts_text(format!("{active_count} active · {total_count} total").into());

    let agg_speed: u64 = guard
        .downloads
        .values()
        .filter(|d| d.state == DownloadState::Downloading)
        .map(|d| d.speed_bps)
        .sum();
    win.set_aggregate_speed_text(format_speed(agg_speed).into());

    let max_speed = guard.speeds.iter().copied().max().unwrap_or(1).max(1) as f32;
    let bars: Vec<f32> = guard.speeds.iter().map(|&v| v as f32 / max_speed).collect();
    win.set_speed_bars(ModelRc::from(Rc::new(VecModel::from(bars))));
}

fn progress_ratio(info: &DownloadInfo) -> f32 {
    match info.total_bytes {
        Some(0) => {
            if info.state == DownloadState::Completed {
                1.0
            } else {
                0.0
            }
        }
        Some(t) => (info.downloaded_bytes as f64 / t as f64).clamp(0.0, 1.0) as f32,
        None => 0.0,
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn format_speed(bps: u64) -> String {
    format!("{}/s", format_bytes(bps))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_and_speed() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_speed(1024 * 1024), "1.0 MB/s");
    }

    #[test]
    fn parse_speed_limit_accepts_suffixes_and_rejects_garbage() {
        assert_eq!(parse_speed_kbps("500"), Some(500));
        assert_eq!(parse_speed_kbps("500k"), Some(500));
        assert_eq!(parse_speed_kbps("500KB"), Some(500));
        assert_eq!(parse_speed_kbps("2m"), Some(2048));
        assert_eq!(parse_speed_kbps("1gb"), Some(1024 * 1024));
        assert_eq!(parse_speed_kbps(" 42 "), Some(42));
        assert_eq!(parse_speed_kbps(""), Some(0));
        assert_eq!(parse_speed_kbps("abc"), None);
        assert_eq!(parse_speed_kbps("12x"), None);
        assert_eq!(parse_speed_kbps("-5"), None);
        assert_eq!(parse_speed_kbps("1.5m"), None);
        assert_eq!(parse_speed_kbps("18446744073709551615g"), None);
        assert_eq!(parse_speed_kbps("18446744073709551615"), None);
    }

    #[test]
    fn filter_matching_groups_related_states() {
        let base = DownloadInfo {
            id: 1,
            host: "example.com".into(),
            filename: "a.bin".into(),
            state: DownloadState::Probing,
            total_bytes: None,
            downloaded_bytes: 0,
            speed_bps: 0,
            supports_range: false,
            connections: 1,
            etag: None,
            last_modified: None,
            error_code: None,
            error: None,
            segments: vec![],
        };
        assert!(matches_filter(&base, "downloading"));
        assert!(matches_filter(&base, "all"));
        assert!(!matches_filter(&base, "completed"));
    }
}
