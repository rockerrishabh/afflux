#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use afflux_ipc::{
    AddDownloadRequest, AddMediaDownloadRequest, ClientKind, Command, DEFAULT_MAX_FRAME_SIZE,
    DaemonSettings, DownloadEvent, DownloadInfo, DownloadState, EnqueueMediaRequest, Envelope,
    ErrorCode, HandshakeRequest, IpcStream, ListDownloadsRequest, MediaSubtitleSpec,
    PROTOCOL_VERSION, QueueInfo, RecordLiveStreamRequest, RefreshDownloadUrlRequest,
    ResponsePayload, UpsertQueueRequest, default_endpoint, read_json, write_json,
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

use ui::{
    DownloadRow, FilterChipRow, MainWindow, MediaTrackRow, PlaylistItemRow, QueueManageRow,
    SegmentBar, SidecarRow, SubtitleOptionRow,
};

const SPARKLINE_LEN: usize = 40;
const MAX_BATCH_URLS: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UiPrefs {
    dark_mode: bool,
    #[serde(default)]
    theme_mode: String,
    #[serde(default)]
    compact_mode: bool,
    #[serde(default = "default_true")]
    show_details: bool,
}

fn default_true() -> bool {
    true
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            dark_mode: true,
            theme_mode: "dark".into(),
            compact_mode: false,
            show_details: true,
        }
    }
}

fn normalize_theme_mode(raw: &str, dark_fallback: bool) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dark" => "dark".into(),
        "amoled" => "amoled".into(),
        "light" => "light".into(),
        _ => {
            if dark_fallback {
                "dark".into()
            } else {
                "light".into()
            }
        }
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
        headers: BTreeMap<String, String>,
    },
    AddBatch(Vec<String>),
    AddMediaDownload {
        source_url: String,
        video_url: String,
        audio_url: Option<String>,
        filename: Option<String>,
        audio_only: bool,
        headers: BTreeMap<String, String>,
        audio_headers: BTreeMap<String, String>,
        save_as_mkv: bool,
        subtitles: Vec<MediaSubtitleSpec>,
        thumbnail_url: Option<String>,
    },
    EnqueueMediaBatch(Vec<String>),
    ExtractPlaylist(String),
    RecordLiveStream {
        url: String,
        max_secs: u64,
        max_bytes: u64,
    },
    Pause(u64),
    Resume(u64),
    Cancel(u64),
    Remove {
        id: u64,
        delete_file: bool,
    },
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
    SaveProxySecret(Option<String>),
    FetchQueues,
    CreateQueue(String),
    PauseQueue(u64),
    ResumeQueue(u64),
    DeleteQueue(u64),
    InstallSidecars,
    RemoveSidecars,
    CheckForUpdates,
    ExtractMedia(String),
}

#[derive(Clone)]
struct MediaTrackMeta {
    headers: BTreeMap<String, String>,
    kind: String,
    is_manifest: bool,
}

#[derive(Clone)]
struct MediaSubtitleChoice {
    language: String,
    label: String,
    url: String,
    ext: String,
    selected: bool,
}

#[derive(Clone)]
struct PlaylistChoice {
    id: String,
    title: String,
    url: String,
    duration: String,
    selected: bool,
}

#[derive(Clone)]
struct SharedViewState {
    downloads: BTreeMap<u64, DownloadInfo>,
    queues: Vec<QueueInfo>,
    media_track_meta: BTreeMap<String, MediaTrackMeta>,
    media_source_url: String,
    media_title: Option<String>,
    media_best_audio_url: Option<String>,
    media_thumbnail_url: Option<String>,
    media_subtitle_options: Vec<MediaSubtitleChoice>,
    playlist_items: Vec<PlaylistChoice>,
    speeds: VecDeque<u64>,
    selected_id: Option<u64>,
    active_filter: String,
    active_category: String,
    active_queue_id: Option<u64>,
    search_query: String,
    sort_column: String,
    sort_ascending: bool,
    max_per_host: u32,
}

impl Default for SharedViewState {
    fn default() -> Self {
        Self {
            downloads: BTreeMap::new(),
            queues: Vec::new(),
            media_track_meta: BTreeMap::new(),
            media_source_url: String::new(),
            media_title: None,
            media_best_audio_url: None,
            media_thumbnail_url: None,
            media_subtitle_options: Vec::new(),
            playlist_items: Vec::new(),
            speeds: VecDeque::from(vec![0u64; SPARKLINE_LEN]),
            selected_id: None,
            active_filter: "all".into(),
            active_category: String::new(),
            active_queue_id: None,
            search_query: String::new(),
            sort_column: "id".into(),
            sort_ascending: false,
            max_per_host: 4,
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
    let initial_theme = normalize_theme_mode(&prefs.theme_mode, prefs.dark_mode);
    let window = MainWindow::new().expect("create Slint MainWindow");
    window.set_theme_mode(initial_theme.clone().into());
    window.set_dark_mode(initial_theme != "light");
    window.set_compact_mode(prefs.compact_mode);
    window.set_show_details(prefs.show_details);
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    window.set_protocol_version_label(format!("IPC v{PROTOCOL_VERSION}").into());

    let view_state = Arc::new(Mutex::new(SharedViewState::default()));
    let (cmd_tx, cmd_rx) = mpsc::channel::<UiCmd>(64);

    let weak = window.as_weak();
    let state_for_worker = view_state.clone();
    std::thread::Builder::new()
        .name("afflux-desktop-ipc".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio current_thread runtime");
            rt.block_on(ipc_worker(weak, state_for_worker, cmd_rx));
        })
        .expect("spawn IPC worker thread");

    // Theme (Dark -> AMOLED -> Light), density & details drawer toggles (persisted in ui-prefs.json)
    {
        let w = window.as_weak();
        window.on_toggle_theme(move || {
            if let Some(win) = w.upgrade() {
                let next = match win.get_theme_mode().as_str() {
                    "dark" => "amoled",
                    "amoled" => "light",
                    _ => "dark",
                };
                let is_dark = next != "light";
                win.set_theme_mode(next.into());
                win.set_dark_mode(is_dark);
                save_prefs(&UiPrefs {
                    dark_mode: is_dark,
                    theme_mode: next.into(),
                    compact_mode: win.get_compact_mode(),
                    show_details: win.get_show_details(),
                });
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_set_theme_mode(move |mode| {
            if let Some(win) = w.upgrade() {
                let next = normalize_theme_mode(mode.as_str(), true);
                let is_dark = next != "light";
                win.set_theme_mode(next.clone().into());
                win.set_dark_mode(is_dark);
                save_prefs(&UiPrefs {
                    dark_mode: is_dark,
                    theme_mode: next,
                    compact_mode: win.get_compact_mode(),
                    show_details: win.get_show_details(),
                });
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_toggle_compact(move || {
            if let Some(win) = w.upgrade() {
                let next = !win.get_compact_mode();
                win.set_compact_mode(next);
                let mode = win.get_theme_mode().to_string();
                save_prefs(&UiPrefs {
                    dark_mode: mode != "light",
                    theme_mode: mode,
                    compact_mode: next,
                    show_details: win.get_show_details(),
                });
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_toggle_details(move || {
            if let Some(win) = w.upgrade() {
                let next = !win.get_show_details();
                win.set_show_details(next);
                let mode = win.get_theme_mode().to_string();
                save_prefs(&UiPrefs {
                    dark_mode: mode != "light",
                    theme_mode: mode,
                    compact_mode: win.get_compact_mode(),
                    show_details: next,
                });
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
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_category_changed(move |cat| {
            if let Ok(mut g) = st.lock() {
                g.active_category = cat.to_string();
            }
            if let Some(win) = w.upgrade() {
                win.set_active_category(cat);
                refresh_ui_model(&win, &st);
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_queue_filter_changed(move |qid| {
            if let Ok(mut g) = st.lock() {
                g.active_queue_id = qid.trim().parse::<u64>().ok();
            }
            if let Some(win) = w.upgrade() {
                win.set_active_queue_id(qid);
                refresh_ui_model(&win, &st);
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_search_changed(move |q| {
            if let Ok(mut g) = st.lock() {
                g.search_query = q.to_string();
            }
            if let Some(win) = w.upgrade() {
                refresh_ui_model(&win, &st);
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_move_selection(move |delta| {
            if let Some(win) = w.upgrade() {
                let rows = win.get_rows();
                let count = rows.row_count();
                if count == 0 {
                    return;
                }
                let cur_id = win.get_selected_id();
                let cur_idx =
                    (0..count).find(|&i| rows.row_data(i).is_some_and(|r| r.id == cur_id));
                let next_idx = match cur_idx {
                    Some(i) if delta > 0 => (i + 1).min(count - 1),
                    Some(i) if delta < 0 => i.saturating_sub(1),
                    Some(i) => i,
                    None => 0,
                };
                if let Some(row) = rows.row_data(next_idx) {
                    if let Ok(mut g) = st.lock() {
                        g.selected_id = row.id.parse::<u64>().ok();
                    }
                    win.set_selected_id(row.id);
                    refresh_ui_model(&win, &st);
                    win.invoke_ensure_row_visible(next_idx as i32);
                }
            }
        });
    }
    // Batch import preview & submit
    {
        let w = window.as_weak();
        window.on_preview_batch(move |raw| {
            if let Some(win) = w.upgrade() {
                let expanded = expand_batch_urls(raw.as_str(), MAX_BATCH_URLS);
                let msg = if expanded.is_empty() {
                    "No valid http:// or https:// URLs found.".into()
                } else if expanded.len() >= MAX_BATCH_URLS {
                    format!(
                        "Preview: {} URLs (capped at {MAX_BATCH_URLS})",
                        expanded.len()
                    )
                } else {
                    format!("Preview: {} URL(s) ready to add", expanded.len())
                };
                win.set_batch_preview_text(msg.into());
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_submit_batch(move |raw| {
            let expanded = expand_batch_urls(raw.as_str(), MAX_BATCH_URLS);
            if let Some(win) = w.upgrade() {
                if expanded.is_empty() {
                    win.set_batch_preview_text("No valid http:// or https:// URLs found.".into());
                    return;
                }
                if !win.get_connected() {
                    win.set_batch_preview_text("Not connected to affluxd — batch not sent.".into());
                    return;
                }
                let count = expanded.len();
                if enqueue(&tx, UiCmd::AddBatch(expanded), Some(&win)) {
                    win.set_show_batch_dialog(false);
                    win.set_batch_input(SharedString::default());
                    win.set_status_banner(
                        format!("Queued {count} download(s) from batch import.").into(),
                    );
                } else {
                    win.set_batch_preview_text(
                        "Command queue full — batch not sent. Please retry.".into(),
                    );
                }
            }
        });
    }
    // Open file / Open folder / Remove confirmation
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_open_selected_file(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
                && let Some(path) = st
                    .lock()
                    .ok()
                    .and_then(|g| g.downloads.get(&id).and_then(|d| d.final_path.clone()))
                && let Err(err) = open_local_path(Path::new(&path))
            {
                win.set_status_banner(format!("Could not open file: {err}").into());
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_open_selected_folder(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
                && let Some(folder) = st.lock().ok().and_then(|g| {
                    let d = g.downloads.get(&id)?;
                    if let Some(ref fp) = d.final_path {
                        Path::new(fp)
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                    } else {
                        Some(d.output_dir.clone())
                    }
                })
                && let Err(err) = open_local_path(Path::new(&folder))
            {
                win.set_status_banner(format!("Could not open folder: {err}").into());
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_open_remove_dialog(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
            {
                let label = st
                    .lock()
                    .ok()
                    .and_then(|g| {
                        g.downloads
                            .get(&id)
                            .map(|d| format!("#{} — {}", d.id, d.filename))
                    })
                    .unwrap_or_else(|| format!("#{id}"));
                win.set_remove_target_id(id.to_string().into());
                win.set_remove_target_label(label.into());
                win.set_remove_error(SharedString::default());
                win.set_remove_delete_file(false);
                win.set_show_remove_dialog(true);
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_confirm_remove(move |delete_file| {
            if let Some(win) = w.upgrade() {
                if !win.get_connected() {
                    win.set_remove_error("Not connected to affluxd — could not remove.".into());
                    return;
                }
                let Ok(id) = win.get_remove_target_id().trim().parse::<u64>() else {
                    win.set_remove_error("No target download selected.".into());
                    return;
                };
                if enqueue(&tx, UiCmd::Remove { id, delete_file }, Some(&win)) {
                    win.set_remove_target_id(SharedString::default());
                    win.set_remove_error(SharedString::default());
                    win.set_show_remove_dialog(false);
                } else {
                    win.set_remove_error("Command queue full — please retry.".into());
                }
            }
        });
    }
    // Proxy secret & queue management callbacks
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_save_proxy_secret(move |secret| {
            if let Some(win) = w.upgrade() {
                enqueue(
                    &tx,
                    UiCmd::SaveProxySecret(non_empty(secret.as_str())),
                    Some(&win),
                );
                win.set_settings_proxy_secret(SharedString::default());
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_clear_proxy_secret(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::SaveProxySecret(None), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_create_queue(move |name| {
            if let Some(win) = w.upgrade() {
                let trimmed = name.trim().to_string();
                if !trimmed.is_empty() {
                    enqueue(&tx, UiCmd::CreateQueue(trimmed), Some(&win));
                    win.set_new_queue_name(SharedString::default());
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_pause_queue(move |qid| {
            if let Some(win) = w.upgrade()
                && let Ok(id) = qid.parse::<u64>()
            {
                enqueue(&tx, UiCmd::PauseQueue(id), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_resume_queue(move |qid| {
            if let Some(win) = w.upgrade()
                && let Ok(id) = qid.parse::<u64>()
            {
                enqueue(&tx, UiCmd::ResumeQueue(id), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_delete_queue(move |qid| {
            if let Some(win) = w.upgrade()
                && let Ok(id) = qid.parse::<u64>()
            {
                enqueue(&tx, UiCmd::DeleteQueue(id), Some(&win));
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
                        headers: BTreeMap::new(),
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

    // Refresh Expired Link modal (pin target ID when opened so row switches can't retarget it)
    let refresh_target_id: Rc<std::cell::Cell<Option<u64>>> = Rc::new(std::cell::Cell::new(None));
    {
        let w = window.as_weak();
        let target = refresh_target_id.clone();
        window.on_open_refresh_dialog(move || {
            if let Some(win) = w.upgrade()
                && let Some(id) = parse_selected_id(&win)
            {
                target.set(Some(id));
                win.set_refresh_target_id(id.to_string().into());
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
        let target = refresh_target_id.clone();
        window.on_submit_refresh(move |url, cookie, referer, ua| {
            if let Some(win) = w.upgrade()
                && let Some(id) = target.get()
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

    // Media Quality / Subtitle Picker modal
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_open_media_dialog(move |prefill_url| {
            if let Ok(mut g) = st.lock() {
                g.media_track_meta.clear();
                g.media_source_url.clear();
                g.media_title = None;
                g.media_best_audio_url = None;
                g.media_thumbnail_url = None;
                g.media_subtitle_options.clear();
            }
            if let Some(win) = w.upgrade() {
                let trimmed = prefill_url.trim().to_string();
                win.set_media_url(trimmed.clone().into());
                win.set_media_error(SharedString::default());
                win.set_media_title(SharedString::default());
                win.set_media_meta(SharedString::default());
                win.set_media_subtitles(SharedString::default());
                win.set_media_is_live(false);
                win.set_media_has_thumbnail(false);
                win.set_media_save_mkv(false);
                win.set_media_embed_thumbnail(false);
                win.set_media_show_live_controls(false);
                win.set_media_subtitle_options(ModelRc::from(Rc::new(VecModel::default())));
                win.set_media_tracks(ModelRc::from(Rc::new(VecModel::default())));
                win.set_media_loading(false);
                win.set_show_media_dialog(true);
                if !trimmed.is_empty() && win.get_connected() {
                    win.set_media_loading(true);
                    if !enqueue(&tx, UiCmd::ExtractMedia(trimmed), Some(&win)) {
                        win.set_media_loading(false);
                        win.set_media_error("Command queue full — please retry.".into());
                    }
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_extract_media(move |url| {
            let trimmed = url.trim().to_string();
            if trimmed.is_empty() {
                return;
            }
            if let Ok(mut g) = st.lock() {
                g.media_track_meta.clear();
                g.media_source_url.clear();
                g.media_title = None;
                g.media_best_audio_url = None;
                g.media_thumbnail_url = None;
                g.media_subtitle_options.clear();
            }
            if let Some(win) = w.upgrade() {
                win.set_media_error(SharedString::default());
                win.set_media_title(SharedString::default());
                win.set_media_meta(SharedString::default());
                win.set_media_subtitles(SharedString::default());
                win.set_media_is_live(false);
                win.set_media_has_thumbnail(false);
                win.set_media_subtitle_options(ModelRc::from(Rc::new(VecModel::default())));
                win.set_media_tracks(ModelRc::from(Rc::new(VecModel::default())));
                win.set_media_loading(true);
                if !enqueue(&tx, UiCmd::ExtractMedia(trimmed), Some(&win)) {
                    win.set_media_loading(false);
                    win.set_media_error("Command queue full — please retry.".into());
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_toggle_media_subtitle(move |idx| {
            let rows = if let Ok(mut g) = st.lock() {
                if let Some(item) = g.media_subtitle_options.get_mut(idx as usize) {
                    item.selected = !item.selected;
                }
                g.media_subtitle_options
                    .iter()
                    .map(|s| SubtitleOptionRow {
                        language: s.language.clone().into(),
                        label: s.label.clone().into(),
                        url: s.url.clone().into(),
                        ext: s.ext.clone().into(),
                        selected: s.selected,
                    })
                    .collect::<Vec<_>>()
            } else {
                return;
            };
            if let Some(win) = w.upgrade() {
                win.set_media_subtitle_options(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_record_live_stream(move |url, max_mins, max_gib| {
            let trimmed = url.trim().to_string();
            if trimmed.is_empty() {
                return;
            }
            if let Some(win) = w.upgrade() {
                if !win.get_connected() {
                    win.set_media_error("Not connected to affluxd.".into());
                    return;
                }
                let mins = max_mins
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(120)
                    .clamp(1, 24 * 60);
                let gib = max_gib.trim().parse::<u64>().unwrap_or(10).clamp(1, 100);
                if enqueue(
                    &tx,
                    UiCmd::RecordLiveStream {
                        url: trimmed,
                        max_secs: mins.saturating_mul(60),
                        max_bytes: gib.saturating_mul(1024 * 1024 * 1024),
                    },
                    Some(&win),
                ) {
                    win.set_show_media_dialog(false);
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_load_playlist(move |url| {
            let trimmed = url.trim().to_string();
            if trimmed.is_empty() {
                return;
            }
            if let Ok(mut g) = st.lock() {
                g.playlist_items.clear();
            }
            if let Some(win) = w.upgrade() {
                win.set_playlist_error(SharedString::default());
                win.set_playlist_title(SharedString::default());
                win.set_playlist_items(ModelRc::from(Rc::new(VecModel::default())));
                win.set_playlist_loading(true);
                win.set_show_playlist_dialog(true);
                if !enqueue(&tx, UiCmd::ExtractPlaylist(trimmed), Some(&win)) {
                    win.set_playlist_loading(false);
                    win.set_playlist_error("Command queue full — please retry.".into());
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_toggle_playlist_item(move |idx| {
            let rows = if let Ok(mut g) = st.lock() {
                if let Some(it) = g.playlist_items.get_mut(idx as usize) {
                    it.selected = !it.selected;
                }
                g.playlist_items
                    .iter()
                    .map(|p| PlaylistItemRow {
                        id: p.id.clone().into(),
                        title: p.title.clone().into(),
                        url: p.url.clone().into(),
                        duration: p.duration.clone().into(),
                        selected: p.selected,
                    })
                    .collect::<Vec<_>>()
            } else {
                return;
            };
            if let Some(win) = w.upgrade() {
                win.set_playlist_items(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_set_all_playlist_items(move |selected| {
            let rows = if let Ok(mut g) = st.lock() {
                for it in &mut g.playlist_items {
                    it.selected = selected;
                }
                g.playlist_items
                    .iter()
                    .map(|p| PlaylistItemRow {
                        id: p.id.clone().into(),
                        title: p.title.clone().into(),
                        url: p.url.clone().into(),
                        duration: p.duration.clone().into(),
                        selected: p.selected,
                    })
                    .collect::<Vec<_>>()
            } else {
                return;
            };
            if let Some(win) = w.upgrade() {
                win.set_playlist_items(ModelRc::from(Rc::new(VecModel::from(rows))));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_queue_selected_playlist(move || {
            let urls: Vec<String> = st
                .lock()
                .ok()
                .map(|g| {
                    g.playlist_items
                        .iter()
                        .filter(|p| p.selected)
                        .map(|p| p.url.clone())
                        .collect()
                })
                .unwrap_or_default();
            if urls.is_empty() {
                return;
            }
            if let Some(win) = w.upgrade() {
                if !enqueue(&tx, UiCmd::EnqueueMediaBatch(urls), Some(&win)) {
                    win.set_playlist_error("Command queue full — please retry.".into());
                    return;
                }
                win.set_show_playlist_dialog(false);
                win.set_show_media_dialog(false);
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_download_media_track(move |track_url| {
            let u = track_url.trim().to_string();
            if u.is_empty() {
                return;
            }
            if let Some(win) = w.upgrade() {
                if !win.get_connected() {
                    win.set_media_error("Not connected to affluxd.".into());
                    return;
                }
                let save_as_mkv = win.get_media_save_mkv();
                let embed_thumb = win.get_media_embed_thumbnail();
                let (
                    meta_opt,
                    source_url,
                    title,
                    best_audio,
                    best_audio_headers,
                    selected_subs,
                    thumb_url,
                ) = st
                    .lock()
                    .ok()
                    .map(|g| {
                        let ba = g.media_best_audio_url.clone();
                        let bh = ba
                            .as_ref()
                            .and_then(|au| g.media_track_meta.get(au.trim()))
                            .map(|m| m.headers.clone())
                            .unwrap_or_default();
                        let subs: Vec<MediaSubtitleSpec> = g
                            .media_subtitle_options
                            .iter()
                            .filter(|s| s.selected)
                            .map(|s| MediaSubtitleSpec {
                                language: s.language.clone(),
                                url: s.url.clone(),
                                ext: s.ext.clone(),
                            })
                            .collect();
                        (
                            g.media_track_meta.get(&u).cloned(),
                            g.media_source_url.clone(),
                            g.media_title.clone(),
                            ba,
                            bh,
                            subs,
                            g.media_thumbnail_url.clone(),
                        )
                    })
                    .unwrap_or((
                        None,
                        String::new(),
                        None,
                        None,
                        BTreeMap::new(),
                        Vec::new(),
                        None,
                    ));
                let has_extras = save_as_mkv
                    || !selected_subs.is_empty()
                    || (embed_thumb && thumb_url.is_some());
                let needs_mux = has_extras
                    || meta_opt
                        .as_ref()
                        .is_some_and(|m| m.is_manifest || m.kind == "video");
                let headers = meta_opt
                    .as_ref()
                    .map(|m| m.headers.clone())
                    .unwrap_or_default();
                let cmd = if needs_mux {
                    let is_video_only = meta_opt.as_ref().is_some_and(|m| m.kind == "video");
                    let is_audio_manifest = meta_opt
                        .as_ref()
                        .is_some_and(|m| m.is_manifest && m.kind == "audio");
                    UiCmd::AddMediaDownload {
                        source_url: if source_url.is_empty() {
                            u.clone()
                        } else {
                            source_url
                        },
                        video_url: u,
                        audio_url: is_video_only.then_some(best_audio).flatten(),
                        filename: title,
                        audio_only: is_audio_manifest,
                        headers,
                        audio_headers: if is_video_only {
                            best_audio_headers
                        } else {
                            BTreeMap::new()
                        },
                        save_as_mkv,
                        subtitles: selected_subs,
                        thumbnail_url: if embed_thumb { thumb_url } else { None },
                    }
                } else {
                    UiCmd::AddDownload {
                        url: u,
                        filename: None,
                        headers,
                    }
                };
                if enqueue(&tx, cmd, Some(&win)) {
                    win.set_show_media_dialog(false);
                }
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
                win.set_settings_update_status(SharedString::default());
                win.set_settings_loaded(false);
                win.set_show_settings_dialog(true);
                enqueue(&tx, UiCmd::FetchSettings, Some(&win));
                enqueue(&tx, UiCmd::FetchQueues, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_install_sidecars(move || {
            if let Some(win) = w.upgrade() {
                win.set_settings_sidecars_busy(true);
                win.set_settings_sidecar_summary("Downloading and verifying sidecars...".into());
                if !enqueue(&tx, UiCmd::InstallSidecars, Some(&win)) {
                    win.set_settings_sidecars_busy(false);
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_remove_sidecars(move || {
            if let Some(win) = w.upgrade() {
                win.set_settings_sidecars_busy(true);
                win.set_settings_sidecar_summary("Removing Afflux-managed sidecars...".into());
                if !enqueue(&tx, UiCmd::RemoveSidecars, Some(&win)) {
                    win.set_settings_sidecars_busy(false);
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_check_for_updates(move || {
            if let Some(win) = w.upgrade() {
                win.set_settings_update_status("Checking GitHub Releases...".into());
                enqueue(&tx, UiCmd::CheckForUpdates, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st_save = view_state.clone();
        window.on_save_settings(
            move |dir, speed_kbps, proxy, max_conc, max_host, conns, check_upd| {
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
                let max_concurrent = match max_conc.trim().parse::<u32>() {
                    Ok(v) if v >= 1 => v,
                    _ => {
                        if let Some(win) = w.upgrade() {
                            win.set_settings_note(
                                format!(
                                    "Invalid max concurrent \"{}\": enter a whole number >= 1.",
                                    max_conc.trim()
                                )
                                .into(),
                            );
                        }
                        return;
                    }
                };
                let max_per_host = match max_host.trim().parse::<u32>() {
                    Ok(v) if v >= 1 => v,
                    _ => {
                        if let Some(win) = w.upgrade() {
                            win.set_settings_note(
                                format!(
                                    "Invalid max per host \"{}\": enter a whole number >= 1.",
                                    max_host.trim()
                                )
                                .into(),
                            );
                        }
                        return;
                    }
                };
                let default_connections = match conns.trim().parse::<u8>() {
                    Ok(v) if (1..=16).contains(&v) => v,
                    _ => {
                        if let Some(win) = w.upgrade() {
                            win.set_settings_note(
                                format!(
                                    "Invalid connections \"{}\": enter a whole number from 1 to 16.",
                                    conns.trim()
                                )
                                .into(),
                            );
                        }
                        return;
                    }
                };
                if let Some(win) = w.upgrade() {
                    if !win.get_settings_loaded() {
                        win.set_settings_note("Waiting for current settings to load...".into());
                        return;
                    }
                    win.set_settings_note("Saving…".into());
                    let _ = st_save.lock().map(|mut g| g.max_per_host = max_per_host);
                    if !enqueue(
                        &tx,
                        UiCmd::SaveSettings(DaemonSettings {
                            default_download_dir: dir.trim().to_string(),
                            global_speed_limit_bps: kbps.saturating_mul(1024),
                            proxy_url: non_empty(proxy.as_str()),
                            max_concurrent,
                            max_per_host,
                            default_connections,
                            check_updates_enabled: check_upd,
                        }),
                        Some(&win),
                    ) {
                        win.set_settings_note("Save failed: command queue full.".into());
                    }
                }
            },
        );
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
        let mut refresh_req_id: Option<u64> = None;
        let mut extract_req_id: Option<u64> = None;
        let mut playlist_req_id: Option<u64> = None;
        let mut media_add_req_ids = std::collections::HashSet::<u64>::new();
        let mut sidecar_req_id: Option<u64> = None;
        let mut update_req_id: Option<u64> = None;
        let mut settings_save_req_id: Option<u64> = None;
        let mut banner_deadline: Option<Instant> = None;
        let mut staging_list = BTreeMap::<u64, DownloadInfo>::new();
        let mut list_req_id = send_req(
            &mut writer,
            &mut next_id,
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
        let status_sent = send_req(&mut writer, &mut next_id, Command::GetDaemonStatus).await;
        let settings_sent = send_req(&mut writer, &mut next_id, Command::GetSettings).await;
        let _ = send_req(&mut writer, &mut next_id, Command::ListQueues).await;
        let _ = send_req(&mut writer, &mut next_id, Command::GetProxyStatus).await;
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
                    if dirty || agg_speed != last_speed_sample || agg_speed > 0 {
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
                                                    category: None,
                                                    queue_id: None,
                                                    search: None,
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
                                    let is_media_add = media_add_req_ids.remove(&id);
                                    if is_media_add {
                                        banner_deadline = Some(Instant::now() + Duration::from_secs(5));
                                    }
                                    let dl_id = info.id;
                                    let dl_name = info.filename.clone();
                                    if let Ok(mut g) = state.lock() {
                                        g.downloads.insert(dl_id, *info);
                                    }
                                    dirty = true;
                                    if is_media_add {
                                        update_ui(&weak, move |win| {
                                            win.set_selected_id(dl_id.to_string().into());
                                            win.set_status_banner(
                                                format!("Queued adaptive download: {dl_name}").into(),
                                            );
                                        });
                                    }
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
                                    let was_save = settings_save_req_id == Some(id);
                                    if was_save {
                                        settings_save_req_id = None;
                                    }
                                    if let Ok(mut g) = state.lock() {
                                        g.max_per_host = cfg.max_per_host.max(1);
                                    }
                                    update_ui(&weak, move |win| {
                                        win.set_settings_download_dir(cfg.default_download_dir.clone().into());
                                        win.set_settings_speed_kbps((cfg.global_speed_limit_bps / 1024).to_string().into());
                                        win.set_settings_proxy(cfg.proxy_url.unwrap_or_default().into());
                                        win.set_settings_max_concurrent(cfg.max_concurrent.to_string().into());
                                        win.set_settings_max_per_host(cfg.max_per_host.to_string().into());
                                        win.set_settings_connections(cfg.default_connections.to_string().into());
                                        win.set_settings_check_updates(cfg.check_updates_enabled);
                                        win.set_diagnostics_text(
                                            format!("Download dir: {}", cfg.default_download_dir).into(),
                                        );
                                        win.set_settings_loaded(true);
                                        if was_save {
                                            win.set_settings_note("Settings saved.".into());
                                        }
                                    });
                                    if was_save {
                                        let _ = send_req(&mut writer, &mut next_id, Command::GetDaemonStatus).await;
                                        let _ = send_req(&mut writer, &mut next_id, Command::GetProxyStatus).await;
                                    }
                                }
                                ResponsePayload::QueueList(list) => {
                                    if let Ok(mut g) = state.lock() {
                                        g.queues = list;
                                    }
                                    dirty = true;
                                }
                                ResponsePayload::Queue(_) => {
                                    let _ = send_req(&mut writer, &mut next_id, Command::ListQueues).await;
                                }
                                ResponsePayload::ProxyStatus(ps) => {
                                    let summary = if ps.configured_in_keyring {
                                        format!(
                                            "OS Keyring ({}://{}{})",
                                            ps.scheme.unwrap_or_else(|| "proxy".into()),
                                            ps.host.unwrap_or_else(|| "configured".into()),
                                            if ps.restart_required {
                                                " — restart affluxd to apply"
                                            } else {
                                                ""
                                            }
                                        )
                                    } else if let Some(host) = ps.host {
                                        format!(
                                            "{}://{host} (settings.json, no creds)",
                                            ps.scheme.unwrap_or_else(|| "proxy".into())
                                        )
                                    } else {
                                        "Not configured (system proxy)".into()
                                    };
                                    update_ui(&weak, move |win| {
                                        win.set_settings_proxy_status(summary.into());
                                    });
                                }
                                ResponsePayload::Ok => {
                                    if media_add_req_ids.remove(&id) {
                                        banner_deadline = Some(Instant::now() + Duration::from_secs(6));
                                        update_ui(&weak, |win| {
                                            win.set_status_banner(
                                                "Adaptive media download started — muxing with ffmpeg into your downloads folder.".into(),
                                            );
                                        });
                                    } else if refresh_req_id == Some(id) {
                                        refresh_req_id = None;
                                        update_ui(&weak, |win| {
                                            win.set_show_refresh_dialog(false);
                                            win.set_refresh_error(SharedString::default());
                                        });
                                    }
                                }
                                ResponsePayload::Error(err) => {
                                    let msg = err.message;
                                    if settings_save_req_id == Some(id) {
                                        settings_save_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_settings_note(format!("Save failed: {msg}").into());
                                        });
                                    } else if refresh_req_id == Some(id) {
                                        refresh_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_refresh_error(msg.into());
                                        });
                                    } else if extract_req_id == Some(id) {
                                        extract_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_media_loading(false);
                                            win.set_media_error(msg.into());
                                        });
                                    } else if playlist_req_id == Some(id) {
                                        playlist_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_playlist_loading(false);
                                            win.set_playlist_error(msg.into());
                                        });
                                    } else if sidecar_req_id == Some(id) {
                                        sidecar_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_settings_sidecars_busy(false);
                                            win.set_settings_sidecar_summary(format!("Failed: {msg}").into());
                                        });
                                    } else if update_req_id == Some(id) {
                                        update_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_settings_update_status(format!("Update check failed: {msg}").into());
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
                                ResponsePayload::SidecarStatus(sc) => {
                                    if sidecar_req_id != Some(id) {
                                        continue;
                                    }
                                    sidecar_req_id = None;
                                    let summary = if sc.ready {
                                        format!("Ready · pair {}", sc.yt_dlp_pair_tag)
                                    } else {
                                        format!(
                                            "Not installed / needs update · pair {}",
                                            sc.yt_dlp_pair_tag
                                        )
                                    };
                                    let items: Vec<SidecarRow> = sc
                                        .items
                                        .into_iter()
                                        .map(|it| {
                                            let version = if let Some(sys_v) = &it.system_version {
                                                format!("{} (system: {})", it.version, sys_v)
                                            } else if let Some(iv) = &it.installed_version {
                                                if iv != &it.version {
                                                    format!("{} → {}", iv, it.version)
                                                } else {
                                                    it.version.clone()
                                                }
                                            } else {
                                                it.version.clone()
                                            };
                                            let status = if it.verified {
                                                "Verified".into()
                                            } else if it.update_available {
                                                "Update available".into()
                                            } else if it.installed {
                                                "Outdated / Unverified".into()
                                            } else if it.system_path.is_some() {
                                                "On PATH (unverified)".into()
                                            } else {
                                                "Missing".into()
                                            };
                                            SidecarRow {
                                                name: it.kind.into(),
                                                version: version.into(),
                                                status,
                                                verified: it.verified,
                                            }
                                        })
                                        .collect();
                                    update_ui(&weak, move |win| {
                                        win.set_settings_sidecars_busy(false);
                                        win.set_settings_sidecar_summary(summary.into());
                                        win.set_settings_sidecars(ModelRc::from(Rc::new(
                                            VecModel::from(items),
                                        )));
                                    });
                                }
                                ResponsePayload::UpdateCheck(info) => {
                                    if update_req_id != Some(id) {
                                        continue;
                                    }
                                    update_req_id = None;
                                    let text = if info.skipped {
                                        "Update check skipped (disabled).".into()
                                    } else if info.update_available {
                                        format!(
                                            "Update available: {} → {} ({})",
                                            info.current_version,
                                            info.latest_version,
                                            info.release_url
                                        )
                                    } else {
                                        format!("Up to date ({}).", info.current_version)
                                    };
                                    update_ui(&weak, move |win| {
                                        win.set_settings_update_status(text.into());
                                    });
                                }
                                ResponsePayload::MediaInfo(info) => {
                                    if extract_req_id != Some(id) {
                                        continue;
                                    }
                                    extract_req_id = None;
                                    let title = info
                                        .title
                                        .clone()
                                        .unwrap_or_else(|| "Untitled media".into());
                                    let dur = info
                                        .duration_ms
                                        .map(|ms| {
                                            let s = ms / 1000;
                                            format!("{}:{:02}", s / 60, s % 60)
                                        })
                                        .unwrap_or_else(|| if info.is_live { "LIVE".into() } else { "—".into() });
                                    let uploader = info
                                        .uploader
                                        .unwrap_or_else(|| "Unknown".into());
                                    let meta = format!("{uploader} · {dur}");
                                    let subs = info.subtitle_languages.join(", ");
                                    let best_audio_url = info
                                        .audio_tracks
                                        .iter()
                                        .max_by_key(|t| t.bandwidth_bps.unwrap_or(0))
                                        .map(|t| t.url.clone());
                                    let mut tracks = Vec::new();
                                    let mut track_meta = BTreeMap::new();
                                    for t in info.video_tracks.into_iter().chain(info.audio_tracks) {
                                        let trimmed_url = t.url.trim().to_string();
                                        let lower_url = t.url.to_ascii_lowercase();
                                        let url_path = lower_url
                                            .split(['?', '#'])
                                            .next()
                                            .unwrap_or(&lower_url);
                                        let is_manifest = url_path.ends_with(".m3u8") || url_path.ends_with(".mpd");
                                        let is_video_only = t.kind == "video";
                                        track_meta.insert(
                                            trimmed_url,
                                            MediaTrackMeta {
                                                headers: t.headers,
                                                kind: t.kind.clone(),
                                                is_manifest,
                                            },
                                        );
                                        let queueable = true;
                                        let res = match (t.width, t.height) {
                                            (Some(w), Some(h)) => format!("{w}×{h}"),
                                            _ => String::new(),
                                        };
                                        let br = t
                                            .bandwidth_bps
                                            .map(|b| format!("{} kbps", b / 1000))
                                            .unwrap_or_default();
                                        let codec = t.codecs.unwrap_or_default();
                                        let note = if is_manifest {
                                            "adaptive (ffmpeg mux)"
                                        } else if is_video_only {
                                            "video + best audio (ffmpeg mux)"
                                        } else {
                                            ""
                                        };
                                        let parts: Vec<String> = [res, br, codec, note.to_string()]
                                            .into_iter()
                                            .filter(|s| !s.is_empty())
                                            .collect();
                                        tracks.push(MediaTrackRow {
                                            id: t.id.into(),
                                            kind: t.kind.to_ascii_uppercase().into(),
                                            label: t.label.into(),
                                            meta: parts.join(" · ").into(),
                                            url: t.url.into(),
                                            queueable,
                                        });
                                    }
                                    let is_live = info.is_live;
                                    let has_thumb = info.thumbnail_url.is_some();
                                    let sub_choices: Vec<MediaSubtitleChoice> = info
                                        .subtitle_tracks
                                        .into_iter()
                                        .map(|s| {
                                            let label = s
                                                .name
                                                .filter(|n| !n.trim().is_empty())
                                                .map(|n| format!("{} ({})", n, s.language))
                                                .unwrap_or_else(|| s.language.clone());
                                            MediaSubtitleChoice {
                                                language: s.language,
                                                label,
                                                url: s.url,
                                                ext: s.ext,
                                                selected: false,
                                            }
                                        })
                                        .collect();
                                    let sub_rows: Vec<SubtitleOptionRow> = sub_choices
                                        .iter()
                                        .map(|s| SubtitleOptionRow {
                                            language: s.language.clone().into(),
                                            label: s.label.clone().into(),
                                            url: s.url.clone().into(),
                                            ext: s.ext.clone().into(),
                                            selected: s.selected,
                                        })
                                        .collect();
                                    if let Ok(mut g) = state.lock() {
                                        g.media_track_meta = track_meta;
                                        g.media_source_url = info.source_url;
                                        g.media_title = info.title;
                                        g.media_best_audio_url = best_audio_url;
                                        g.media_thumbnail_url = info.thumbnail_url;
                                        g.media_subtitle_options = sub_choices;
                                    }
                                    update_ui(&weak, move |win| {
                                        win.set_media_loading(false);
                                        win.set_media_title(title.into());
                                        win.set_media_meta(meta.into());
                                        win.set_media_subtitles(subs.into());
                                        win.set_media_is_live(is_live);
                                        win.set_media_has_thumbnail(has_thumb);
                                        win.set_media_subtitle_options(ModelRc::from(Rc::new(
                                            VecModel::from(sub_rows),
                                        )));
                                        win.set_media_tracks(ModelRc::from(Rc::new(
                                            VecModel::from(tracks),
                                        )));
                                    });
                                }
                                ResponsePayload::PlaylistInfo(pl) => {
                                    if playlist_req_id != Some(id) {
                                        continue;
                                    }
                                    playlist_req_id = None;
                                    let pl_title = pl
                                        .title
                                        .unwrap_or_else(|| "Playlist Checklist".into());
                                    let choices: Vec<PlaylistChoice> = pl
                                        .items
                                        .into_iter()
                                        .map(|it| {
                                            let dur = it
                                                .duration_ms
                                                .map(|ms| {
                                                    let s = ms / 1000;
                                                    format!("{}:{:02}", s / 60, s % 60)
                                                })
                                                .unwrap_or_default();
                                            PlaylistChoice {
                                                id: it.id,
                                                title: it.title.unwrap_or_else(|| it.url.clone()),
                                                url: it.url,
                                                duration: dur,
                                                selected: true,
                                            }
                                        })
                                        .collect();
                                    let rows: Vec<PlaylistItemRow> = choices
                                        .iter()
                                        .map(|p| PlaylistItemRow {
                                            id: p.id.clone().into(),
                                            title: p.title.clone().into(),
                                            url: p.url.clone().into(),
                                            duration: p.duration.clone().into(),
                                            selected: p.selected,
                                        })
                                        .collect();
                                    if let Ok(mut g) = state.lock() {
                                        g.playlist_items = choices;
                                    }
                                    update_ui(&weak, move |win| {
                                        win.set_playlist_loading(false);
                                        win.set_playlist_title(pl_title.into());
                                        win.set_playlist_items(ModelRc::from(Rc::new(
                                            VecModel::from(rows),
                                        )));
                                    });
                                }
                                ResponsePayload::Handshake(_)
                                | ResponsePayload::Pong
                                | ResponsePayload::Schedule(_)
                                | ResponsePayload::ScheduleList(_)
                                | ResponsePayload::Category(_)
                                | ResponsePayload::CategoryList(_)
                                | ResponsePayload::Package(_)
                                | ResponsePayload::PackageList(_)
                                | ResponsePayload::ArchiveExtracted(_)
                                | ResponsePayload::LinkGrabberList(_)
                                | ResponsePayload::PackagizerRule(_)
                                | ResponsePayload::PackagizerRuleList(_)
                                | ResponsePayload::ArchivePasswordStatus(_)
                                | ResponsePayload::Count(_) => {}
                            }
                        }
                        Envelope::Event { event, .. } => match event {
                            DownloadEvent::Added { download } => {
                                let info = *download;
                                if let Ok(mut g) = state.lock() {
                                    // While a paginated list is in flight, events must
                                    // land in the staging snapshot; the final page
                                    // replaces the live map with it wholesale.
                                    let map = if list_req_id.is_some() {
                                        &mut staging_list
                                    } else {
                                        &mut g.downloads
                                    };
                                    map.insert(info.id, info);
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
                            DownloadEvent::Warning { id, message } => {
                                banner_deadline = Some(Instant::now() + Duration::from_secs(7));
                                update_ui(&weak, move |win| {
                                    win.set_status_banner(format!("#{id}: {message}").into());
                                });
                            }
                            DownloadEvent::Removed { id } => {
                                if let Ok(mut g) = state.lock() {
                                    g.downloads.remove(&id);
                                }
                                staging_list.remove(&id);
                                dirty = true;
                            }
                            DownloadEvent::PowerCountdown {
                                id,
                                action,
                                seconds,
                            } => {
                                banner_deadline = Some(Instant::now() + Duration::from_secs(seconds));
                                update_ui(&weak, move |win| {
                                    win.set_status_banner(
                                        format!(
                                            "#{id} completed: {action} scheduled in {seconds}s (run `afflux cancel-power` to abort)"
                                        )
                                        .into(),
                                    );
                                });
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
                                        category: None,
                                        queue_id: None,
                                        search: None,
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
                        UiCmd::AddDownload {
                            url,
                            filename,
                            headers,
                        } => {
                            let _ = send_req(&mut writer, &mut next_id, Command::AddDownload(AddDownloadRequest {
                                url,
                                output_dir: None,
                                filename,
                                connections: None,
                                overwrite_mode: None,
                                post_action: None,
                                expected_checksum: None,
                                speed_limit_bps: 0,
                                category: None,
                                queue_id: None,
                                priority: 0,
                                headers,
                                cookies: None,
                                referer: None,
                                user_agent: None,
                            })).await;
                        }
                        UiCmd::AddMediaDownload {
                            source_url,
                            video_url,
                            audio_url,
                            filename,
                            audio_only,
                            headers,
                            audio_headers,
                            save_as_mkv,
                            subtitles,
                            thumbnail_url,
                        } => {
                            if let Some(req_id) = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::AddMediaDownload(AddMediaDownloadRequest {
                                    source_url,
                                    video_url,
                                    audio_url,
                                    filename,
                                    audio_only,
                                    headers,
                                    audio_headers,
                                    cookies: None,
                                    referer: None,
                                    user_agent: None,
                                    save_as_mkv,
                                    subtitles,
                                    thumbnail_url,
                                }),
                            )
                            .await
                            {
                                media_add_req_ids.insert(req_id);
                            }
                        }
                        UiCmd::EnqueueMediaBatch(urls) => {
                            for url in urls {
                                let _ = send_req(
                                    &mut writer,
                                    &mut next_id,
                                    Command::EnqueueMedia(EnqueueMediaRequest {
                                        url,
                                        cookies: None,
                                        referer: None,
                                        user_agent: None,
                                    }),
                                )
                                .await;
                            }
                        }
                        UiCmd::ExtractPlaylist(url) => {
                            playlist_req_id = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::ExtractPlaylist { url },
                            )
                            .await;
                            if playlist_req_id.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_playlist_loading(false);
                                    win.set_playlist_error("Failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::RecordLiveStream {
                            url,
                            max_secs,
                            max_bytes,
                        } => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::RecordLiveStream(RecordLiveStreamRequest {
                                    url,
                                    filename: None,
                                    max_secs: Some(max_secs),
                                    max_bytes: Some(max_bytes),
                                    referer: None,
                                    user_agent: None,
                                }),
                            )
                            .await;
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
                            if sidecar_req_id.is_none() {
                                sidecar_req_id = send_req(&mut writer, &mut next_id, Command::GetSidecarStatus).await;
                            }
                        }
                        UiCmd::InstallSidecars => {
                            sidecar_req_id = send_req(&mut writer, &mut next_id, Command::InstallSidecars).await;
                            if sidecar_req_id.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_settings_sidecars_busy(false);
                                    win.set_settings_sidecar_summary("Failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::RemoveSidecars => {
                            sidecar_req_id = send_req(&mut writer, &mut next_id, Command::RemoveSidecars).await;
                            if sidecar_req_id.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_settings_sidecars_busy(false);
                                    win.set_settings_sidecar_summary("Failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::CheckForUpdates => {
                            update_req_id = send_req(&mut writer, &mut next_id, Command::CheckForUpdates { force: true }).await;
                            if update_req_id.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_settings_update_status("Failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::ExtractMedia(url) => {
                            extract_req_id = send_req(&mut writer, &mut next_id, Command::ExtractMedia { url }).await;
                            if extract_req_id.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_media_loading(false);
                                    win.set_media_error("Failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::SaveSettings(cfg) => {
                            // "Saved" is only reported once the daemon's Settings
                            // response (or its error) comes back for this request ID.
                            settings_save_req_id = send_req(&mut writer, &mut next_id, Command::UpdateSettings(cfg)).await;
                            if settings_save_req_id.is_none() {
                                banner_deadline = Some(Instant::now() + Duration::from_secs(5));
                                update_ui(&weak, |win| {
                                    win.set_settings_note("Save failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::Remove { id, delete_file } => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::RemoveDownload { id, delete_file },
                            )
                            .await;
                        }
                        UiCmd::SaveProxySecret(proxy_url) => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::SetProxySecret { proxy_url },
                            )
                            .await;
                            let _ = send_req(&mut writer, &mut next_id, Command::GetProxyStatus).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::GetDaemonStatus).await;
                        }
                        UiCmd::FetchQueues => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ListQueues).await;
                        }
                        UiCmd::CreateQueue(name) => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::UpsertQueue(UpsertQueueRequest {
                                    id: None,
                                    name,
                                    max_concurrent: 3,
                                    speed_limit_bps: 0,
                                    enabled: true,
                                    post_action: None,
                                }),
                            )
                            .await;
                        }
                        UiCmd::AddBatch(urls) => {
                            for url in urls {
                                let _ = send_req(
                                    &mut writer,
                                    &mut next_id,
                                    Command::AddDownload(AddDownloadRequest {
                                        url,
                                        output_dir: None,
                                        filename: None,
                                        connections: None,
                                        overwrite_mode: None,
                                        post_action: None,
                                        expected_checksum: None,
                                        speed_limit_bps: 0,
                                        category: None,
                                        queue_id: None,
                                        priority: 0,
                                        headers: BTreeMap::new(),
                                        cookies: None,
                                        referer: None,
                                        user_agent: None,
                                    }),
                                )
                                .await;
                            }
                        }
                        UiCmd::PauseQueue(queue_id) => {
                            let existing = state
                                .lock()
                                .ok()
                                .and_then(|g| g.queues.iter().find(|q| q.id == queue_id).cloned());
                            if let Some(q) = existing {
                                let _ = send_req(
                                    &mut writer,
                                    &mut next_id,
                                    Command::UpsertQueue(UpsertQueueRequest {
                                        id: Some(q.id),
                                        name: q.name,
                                        max_concurrent: q.max_concurrent,
                                        speed_limit_bps: q.speed_limit_bps,
                                        enabled: false,
                                        post_action: q.post_action,
                                    }),
                                )
                                .await;
                            }
                            let _ = send_req(&mut writer, &mut next_id, Command::PauseQueue { queue_id }).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListQueues).await;
                        }
                        UiCmd::ResumeQueue(queue_id) => {
                            let existing = state
                                .lock()
                                .ok()
                                .and_then(|g| g.queues.iter().find(|q| q.id == queue_id).cloned());
                            if let Some(q) = existing {
                                let _ = send_req(
                                    &mut writer,
                                    &mut next_id,
                                    Command::UpsertQueue(UpsertQueueRequest {
                                        id: Some(q.id),
                                        name: q.name,
                                        max_concurrent: q.max_concurrent,
                                        speed_limit_bps: q.speed_limit_bps,
                                        enabled: true,
                                        post_action: q.post_action,
                                    }),
                                )
                                .await;
                            }
                            let _ = send_req(&mut writer, &mut next_id, Command::ResumeQueue { queue_id }).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListQueues).await;
                        }
                        UiCmd::DeleteQueue(id) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::DeleteQueue { id }).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListQueues).await;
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

    let search_lower = guard.search_query.trim().to_ascii_lowercase();
    let mut filtered: Vec<&DownloadInfo> = guard
        .downloads
        .values()
        .filter(|d| {
            if !matches_filter(d, &guard.active_filter) {
                return false;
            }
            if !guard.active_category.is_empty()
                && !d.category.eq_ignore_ascii_case(&guard.active_category)
            {
                return false;
            }
            if let Some(qid) = guard.active_queue_id
                && d.queue_id != qid
            {
                return false;
            }
            if !search_lower.is_empty() {
                let hay_name = d.filename.to_ascii_lowercase();
                let hay_host = d.host.to_ascii_lowercase();
                let hay_cat = d.category.to_ascii_lowercase();
                if !hay_name.contains(&search_lower)
                    && !hay_host.contains(&search_lower)
                    && !hay_cat.contains(&search_lower)
                {
                    return false;
                }
            }
            true
        })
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
        .filter(|d| matches!(d.state, DownloadState::Downloading | DownloadState::Probing))
        .count();
    let queued_count = guard
        .downloads
        .values()
        .filter(|d| d.state == DownloadState::Queued)
        .count();
    let paused_count = guard
        .downloads
        .values()
        .filter(|d| d.state == DownloadState::Paused)
        .count();
    let completed_count = guard
        .downloads
        .values()
        .filter(|d| d.state == DownloadState::Completed)
        .count();
    let failed_count = guard
        .downloads
        .values()
        .filter(|d| {
            matches!(
                d.state,
                DownloadState::Failed | DownloadState::RemoteChanged
            )
        })
        .count();
    let total_count = guard.downloads.len();
    win.set_counts_text(format!("{active_count} active · {total_count} total").into());
    win.set_count_all(total_count.to_string().into());
    win.set_count_downloading(active_count.to_string().into());
    win.set_count_queued(queued_count.to_string().into());
    win.set_count_paused(paused_count.to_string().into());
    win.set_count_completed(completed_count.to_string().into());
    win.set_count_failed(failed_count.to_string().into());

    // Build dynamic category & queue sidebar filters + settings queue manager rows.
    let mut cat_counts = BTreeMap::<String, usize>::new();
    let mut q_counts = BTreeMap::<u64, usize>::new();
    for d in guard.downloads.values() {
        if !d.category.trim().is_empty() {
            *cat_counts.entry(d.category.clone()).or_insert(0) += 1;
        }
        *q_counts.entry(d.queue_id).or_insert(0) += 1;
    }
    let cat_rows: Vec<FilterChipRow> = cat_counts
        .into_iter()
        .map(|(name, cnt)| FilterChipRow {
            key: name.clone().into(),
            label: name.into(),
            count: cnt.to_string().into(),
        })
        .collect();
    win.set_category_filters(ModelRc::from(Rc::new(VecModel::from(cat_rows))));

    let q_filter_rows: Vec<FilterChipRow> = guard
        .queues
        .iter()
        .map(|q| FilterChipRow {
            key: q.id.to_string().into(),
            label: q.name.clone().into(),
            count: q_counts.get(&q.id).copied().unwrap_or(0).to_string().into(),
        })
        .collect();
    win.set_queue_filters(ModelRc::from(Rc::new(VecModel::from(q_filter_rows))));

    let q_manage_rows: Vec<QueueManageRow> = guard
        .queues
        .iter()
        .map(|q| {
            let cap = if q.speed_limit_bps > 0 {
                format_speed(q.speed_limit_bps)
            } else {
                "unlimited".into()
            };
            QueueManageRow {
                id: q.id.to_string().into(),
                name: q.name.clone().into(),
                meta: format!(
                    "max {} · {} · {}",
                    q.max_concurrent,
                    cap,
                    if q.enabled { "enabled" } else { "paused" }
                )
                .into(),
                enabled: q.enabled,
            }
        })
        .collect();
    win.set_queue_manage_rows(ModelRc::from(Rc::new(VecModel::from(q_manage_rows))));

    let q_count = guard.queues.len().max(1);
    let agg_speed_kpi: u64 = guard
        .downloads
        .values()
        .filter(|d| d.state == DownloadState::Downloading)
        .map(|d| d.speed_bps)
        .sum();
    win.set_kpi_summary_text(
        format!(
            "Active: {active_count}  ·  Speed: {}  ·  Queued: {queued_count}  ·  Completed: {completed_count}  ·  Queues: {q_count}",
            format_speed(agg_speed_kpi)
        )
        .into(),
    );

    // Populate right-hand details drawer for the active selection.
    if let Some(info) = effective_selected.and_then(|id| guard.downloads.get(&id)) {
        let ratio = progress_ratio(info);
        let prog_txt = match info.total_bytes {
            Some(0) if info.state == DownloadState::Completed => "100%".into(),
            Some(t) => format!(
                "{:.1}% ({} / {})",
                ratio * 100.0,
                format_bytes(info.downloaded_bytes),
                format_bytes(t)
            ),
            None => format_bytes(info.downloaded_bytes),
        };
        let segs: Vec<SegmentBar> = info
            .segments
            .iter()
            .map(|s| {
                let len = s.end.map(|e| e.saturating_sub(s.start).saturating_add(1));
                let pct = match len {
                    Some(0) if s.completed => 1.0,
                    Some(total) if total > 0 => {
                        (s.downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32
                    }
                    _ if s.completed => 1.0,
                    _ => 0.0,
                };
                SegmentBar {
                    percent: pct,
                    completed: s.completed,
                }
            })
            .collect();
        win.set_detail_filename(info.filename.clone().into());
        win.set_detail_host(info.host.clone().into());
        win.set_detail_state_label(state_label(info.state).into());
        win.set_detail_state_key(state_key(info.state).into());
        win.set_detail_progress_text(prog_txt.into());
        win.set_detail_size_text(
            info.total_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "Unknown".into())
                .into(),
        );
        win.set_detail_speed_text(
            if info.state == DownloadState::Downloading && info.speed_bps > 0 {
                format_speed(info.speed_bps).into()
            } else {
                "—".into()
            },
        );
        win.set_detail_eta_text(format_eta(info).into());
        win.set_detail_category_text(info.category.clone().into());
        let queue_name = guard
            .queues
            .iter()
            .find(|q| q.id == info.queue_id)
            .map(|q| q.name.clone())
            .unwrap_or_else(|| {
                if info.queue_id == 1 {
                    "Main Queue".into()
                } else {
                    format!("Queue #{}", info.queue_id)
                }
            });
        win.set_detail_queue_text(queue_name.into());
        win.set_detail_path_text(
            info.final_path
                .clone()
                .unwrap_or_else(|| info.output_dir.clone())
                .into(),
        );
        win.set_detail_auth_text(
            if info.has_auth_data {
                "Encrypted (keyring/RAM)"
            } else {
                ""
            }
            .into(),
        );
        win.set_detail_connections_text(info.connections.to_string().into());
        win.set_detail_range_text(
            if info.supports_range {
                "Supported"
            } else {
                "Single stream"
            }
            .into(),
        );
        let err_txt = match (&info.error_code, &info.error) {
            (Some(code), Some(msg)) => format!("{code:?}: {msg}"),
            (Some(code), None) => format!("{code:?}"),
            (None, Some(msg)) => msg.clone(),
            (None, None) => String::new(),
        };
        win.set_detail_error_text(err_txt.into());
        win.set_detail_segments(ModelRc::from(Rc::new(VecModel::from(segs))));
    } else {
        win.set_detail_filename(SharedString::default());
        win.set_detail_host(SharedString::default());
        win.set_detail_state_label(SharedString::default());
        win.set_detail_state_key(SharedString::default());
        win.set_detail_progress_text(SharedString::default());
        win.set_detail_size_text(SharedString::default());
        win.set_detail_speed_text(SharedString::default());
        win.set_detail_eta_text("—".into());
        win.set_detail_category_text(SharedString::default());
        win.set_detail_queue_text(SharedString::default());
        win.set_detail_path_text(SharedString::default());
        win.set_detail_auth_text(SharedString::default());
        win.set_detail_connections_text(SharedString::default());
        win.set_detail_range_text(SharedString::default());
        win.set_detail_error_text(SharedString::default());
        win.set_detail_segments(ModelRc::from(Rc::new(VecModel::default())));
    }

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

pub fn format_eta(info: &DownloadInfo) -> String {
    if info.state != DownloadState::Downloading || info.speed_bps == 0 {
        return "—".into();
    }
    let Some(total) = info.total_bytes else {
        return "—".into();
    };
    let remaining = total.saturating_sub(info.downloaded_bytes);
    if remaining == 0 {
        return "0s".into();
    }
    let secs = remaining / info.speed_bps;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Expands multi-URL input (whitespace/comma separated) including numeric wildcard
/// ranges like `https://example.com/part[01-10].zip`, capped at `max_urls`.
pub fn expand_batch_urls(raw: &str, max_urls: usize) -> Vec<String> {
    let mut out = Vec::new();
    for token in raw.split(|c: char| c.is_whitespace() || c == ',') {
        let trimmed = token.trim();
        if trimmed.is_empty() || out.len() >= max_urls {
            continue;
        }
        if let Some((prefix, rest)) = trimmed.split_once('[')
            && let Some((range_spec, suffix)) = rest.split_once(']')
            && let Some((start_s, end_s)) = range_spec.split_once('-')
            && let (Ok(start), Ok(end)) = (start_s.parse::<u32>(), end_s.parse::<u32>())
            && start <= end
        {
            let width = start_s.len().max(end_s.len());
            for n in start..=end {
                if out.len() >= max_urls {
                    break;
                }
                let candidate = format!("{prefix}{n:0width$}{suffix}");
                if candidate.starts_with("http://") || candidate.starts_with("https://") {
                    out.push(candidate);
                }
            }
            continue;
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn open_local_path(path: &Path) -> std::io::Result<()> {
    let mut cmd = if cfg!(windows) {
        std::process::Command::new("explorer.exe")
    } else {
        std::process::Command::new("xdg-open")
    };
    cmd.arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let child = cmd.spawn()?;
    #[cfg(unix)]
    let _ = std::thread::Builder::new()
        .name("afflux-reap-open".into())
        .spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
    #[cfg(not(unix))]
    drop(child);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_light_mode_pref_stays_light() {
        let prefs: UiPrefs = serde_json::from_str(r#"{"dark_mode":false}"#).unwrap();
        assert_eq!(
            normalize_theme_mode(&prefs.theme_mode, prefs.dark_mode),
            "light"
        );
        assert_eq!(UiPrefs::default().theme_mode, "dark");
    }

    #[test]
    fn batch_import_expands_ranges_and_enforces_cap() {
        let urls = expand_batch_urls(
            "https://example.com/part[01-03].zip ftp://ignored.example/x https://example.com/b.iso",
            10,
        );
        assert_eq!(
            urls,
            vec![
                "https://example.com/part01.zip",
                "https://example.com/part02.zip",
                "https://example.com/part03.zip",
                "https://example.com/b.iso",
            ]
        );
        let capped = expand_batch_urls("https://example.com/f[1-50].bin", 5);
        assert_eq!(capped.len(), 5);
    }

    #[test]
    fn eta_formats_cleanly() {
        let mut info = DownloadInfo {
            id: 1,
            host: "example.com".into(),
            filename: "a.bin".into(),
            state: DownloadState::Downloading,
            total_bytes: Some(125_000),
            downloaded_bytes: 0,
            speed_bps: 1_000,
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
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        assert_eq!(format_eta(&info), "2m 05s");
        info.speed_bps = 10_000;
        assert_eq!(format_eta(&info), "12s");
        info.state = DownloadState::Paused;
        assert_eq!(format_eta(&info), "—");
    }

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
            category: "General".into(),
            queue_id: 1,
            post_action: None,
            priority: 0,
            output_dir: "/tmp".into(),
            final_path: None,
            source_kind: "http".into(),
            speed_limit_bps: 0,
            has_auth_data: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        assert!(matches_filter(&base, "downloading"));
        assert!(matches_filter(&base, "all"));
        assert!(!matches_filter(&base, "completed"));
    }
}
