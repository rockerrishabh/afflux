#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use afflux_ipc::{
    DaemonSettings, MediaSubtitleSpec, PROTOCOL_VERSION, PackagizerRuleInfo, UpsertScheduleRequest,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[allow(clippy::todo)]
mod ui {
    slint::include_modules!();
}

mod ipc;
mod models;
mod prefs;
mod state;

use ipc::ipc_worker;
use models::{
    build_schedule_request, expand_batch_urls, non_empty, open_local_path, parse_hhmm,
    parse_selected_id, parse_speed_kbps, refresh_grabber_model, refresh_packages_model,
    refresh_scheduler_model, refresh_ui_model,
};
use prefs::{UiPrefs, load_prefs, normalize_theme_mode, save_prefs};
use state::{MAX_BATCH_URLS, SharedViewState, UiCmd};
use ui::{MainWindow, PlaylistItemRow, SubtitleOptionRow};

fn main() {
    let prefs = load_prefs();
    let initial_theme = normalize_theme_mode(&prefs.theme_mode, prefs.dark_mode);
    let window = MainWindow::new().expect("create Slint MainWindow");
    window.set_theme_mode(initial_theme.clone().into());
    window.set_dark_mode(initial_theme != "light");
    window.set_compact_mode(prefs.compact_mode);
    window.set_show_details(prefs.show_details);
    window.set_keep_original_archive(prefs.keep_original_archive);
    window.set_external_archive_tool_path(prefs.external_archive_tool_path.clone().into());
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
                    external_archive_tool_path: win.get_external_archive_tool_path().to_string(),
                    keep_original_archive: win.get_keep_original_archive(),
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
                    external_archive_tool_path: win.get_external_archive_tool_path().to_string(),
                    keep_original_archive: win.get_keep_original_archive(),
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
                    external_archive_tool_path: win.get_external_archive_tool_path().to_string(),
                    keep_original_archive: win.get_keep_original_archive(),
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
                    external_archive_tool_path: win.get_external_archive_tool_path().to_string(),
                    keep_original_archive: win.get_keep_original_archive(),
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
        window.on_send_playlist_to_linkgrabber(move || {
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
                if !enqueue(&tx, UiCmd::GrabLinks(urls), Some(&win)) {
                    win.set_playlist_error("Command queue full — please retry.".into());
                    return;
                }
                win.set_show_playlist_dialog(false);
                win.set_show_media_dialog(false);
                win.set_active_workspace("linkgrabber".into());
                win.set_grabber_note("Sent playlist entries to LinkGrabber.".into());
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_workspace_changed(move |ws| {
            if let Some(win) = w.upgrade() {
                win.set_active_workspace(ws.clone());
                match ws.as_str() {
                    "linkgrabber" => {
                        refresh_grabber_model(&win, &st);
                        enqueue(&tx, UiCmd::RefreshGrabber, Some(&win));
                    }
                    "packages" => {
                        refresh_packages_model(&win, &st);
                        enqueue(&tx, UiCmd::RefreshPackages, Some(&win));
                        enqueue(&tx, UiCmd::FetchArchiveSettings, Some(&win));
                    }
                    "scheduler" => {
                        refresh_scheduler_model(&win, &st);
                        enqueue(&tx, UiCmd::FetchQueues, Some(&win));
                        enqueue(&tx, UiCmd::RefreshScheduler, Some(&win));
                    }
                    _ => {}
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_grab_links(move |raw| {
            let urls = expand_batch_urls(raw.as_str(), MAX_BATCH_URLS);
            if urls.is_empty() {
                if let Some(win) = w.upgrade() {
                    win.set_grabber_note("Enter at least one valid HTTP/HTTPS URL.".into());
                }
                return;
            }
            if let Some(win) = w.upgrade() {
                win.set_grabber_input_urls(SharedString::default());
                win.set_grabber_note(format!("Grabbing {} link(s)…", urls.len()).into());
                enqueue(&tx, UiCmd::GrabLinks(urls), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_probe_grabber(move || {
            if let Some(win) = w.upgrade() {
                win.set_grabber_busy(true);
                win.set_grabber_note("Probing availability…".into());
                if !enqueue(&tx, UiCmd::ProbeGrabber, Some(&win)) {
                    win.set_grabber_busy(false);
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_toggle_grabber_item(move |id_str, selected| {
            if let Ok(id) = id_str.trim().parse::<u64>()
                && let Some(win) = w.upgrade()
            {
                enqueue(
                    &tx,
                    UiCmd::SetGrabberSelected {
                        ids: vec![id],
                        selected,
                    },
                    Some(&win),
                );
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_toggle_grabber_group(move |group_name, selected| {
            let ids: Vec<u64> = st
                .lock()
                .ok()
                .map(|g| {
                    g.grabber_items
                        .iter()
                        .filter(|it| it.package_name == group_name.as_str())
                        .map(|it| it.id)
                        .collect()
                })
                .unwrap_or_default();
            if !ids.is_empty()
                && let Some(win) = w.upgrade()
            {
                enqueue(&tx, UiCmd::SetGrabberSelected { ids, selected }, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_toggle_grabber_group_expanded(move |group_name| {
            if let Ok(mut g) = st.lock() {
                let key = group_name.to_string();
                if !g.expanded_grabber_groups.remove(&key) {
                    g.expanded_grabber_groups.insert(key);
                }
            }
            if let Some(win) = w.upgrade() {
                refresh_grabber_model(&win, &st);
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_start_grabber_selected(move || {
            if let Some(win) = w.upgrade() {
                win.set_grabber_note("Starting selected links…".into());
                enqueue(&tx, UiCmd::StartGrabberSelected, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_remove_grabber_offline(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::RemoveGrabberOffline, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_clear_grabber(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::ClearGrabber, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_refresh_packages(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::RefreshPackages, Some(&win));
                enqueue(&tx, UiCmd::FetchArchiveSettings, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let st = view_state.clone();
        window.on_toggle_package_expanded(move |id_str| {
            if let Ok(id) = id_str.trim().parse::<u64>() {
                if let Ok(mut g) = st.lock()
                    && !g.expanded_packages.remove(&id)
                {
                    g.expanded_packages.insert(id);
                }
                if let Some(win) = w.upgrade() {
                    refresh_packages_model(&win, &st);
                }
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_extract_archive(move |id_str, delete_after| {
            if let Ok(download_id) = id_str.trim().parse::<u64>()
                && let Some(win) = w.upgrade()
            {
                let ext_path = non_empty(win.get_external_archive_tool_path().as_str());
                win.set_packages_busy(true);
                win.set_packages_note(format!("Extracting #{download_id}…").into());
                if !enqueue(
                    &tx,
                    UiCmd::ExtractArchive {
                        download_id,
                        delete_after,
                        external_tool_path: ext_path,
                    },
                    Some(&win),
                ) {
                    win.set_packages_busy(false);
                }
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_open_archive_output(move |dir| {
            let p = PathBuf::from(dir.as_str());
            if p.exists()
                && let Err(e) = open_local_path(&p)
                && let Some(win) = w.upgrade()
            {
                win.set_packages_note(format!("Failed to open output folder: {e}").into());
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_toggle_keep_original_archive(move |keep| {
            if let Some(win) = w.upgrade() {
                let mode = win.get_theme_mode().to_string();
                save_prefs(&UiPrefs {
                    dark_mode: mode != "light",
                    theme_mode: mode,
                    compact_mode: win.get_compact_mode(),
                    show_details: win.get_show_details(),
                    external_archive_tool_path: win.get_external_archive_tool_path().to_string(),
                    keep_original_archive: keep,
                });
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_refresh_scheduler(move || {
            if let Some(win) = w.upgrade() {
                enqueue(&tx, UiCmd::FetchQueues, Some(&win));
                enqueue(&tx, UiCmd::RefreshScheduler, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_add_schedule(
            move |name, qid_str, start_str, end_str, speed_str, days_mask, pause_on_end| {
                let Some(win) = w.upgrade() else { return };
                let name = name.trim().to_string();
                if name.is_empty() {
                    win.set_scheduler_note("Enter a schedule name.".into());
                    return;
                }
                let Some(start_minute) = parse_hhmm(start_str.as_str()) else {
                    win.set_scheduler_note("Start time must be HH:MM (00:00–23:59).".into());
                    return;
                };
                let Some(end_minute) = parse_hhmm(end_str.as_str()) else {
                    win.set_scheduler_note("End time must be HH:MM (00:00–23:59).".into());
                    return;
                };
                let Some(speed_kbps) = parse_speed_kbps(speed_str.as_str()) else {
                    win.set_scheduler_note("Invalid speed cap (KB/s).".into());
                    return;
                };
                let queue_id = if qid_str.trim().is_empty() {
                    None
                } else {
                    qid_str.trim().parse::<u64>().ok()
                };
                let dm = (days_mask.clamp(0, 127)) as u8;
                if dm == 0 {
                    win.set_scheduler_note("Select at least one day of the week.".into());
                    return;
                }
                enqueue(
                    &tx,
                    UiCmd::UpsertSchedule(build_schedule_request(
                        queue_id,
                        name,
                        start_minute,
                        end_minute,
                        dm,
                        speed_kbps,
                        pause_on_end,
                    )),
                    Some(&win),
                );
                win.set_scheduler_note("Saving schedule…".into());
            },
        );
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st = view_state.clone();
        window.on_toggle_schedule(move |id_str, enabled| {
            let Ok(id) = id_str.trim().parse::<u64>() else {
                return;
            };
            let existing = st
                .lock()
                .ok()
                .and_then(|g| g.schedules.iter().find(|s| s.id == id).cloned());
            if let (Some(s), Some(win)) = (existing, w.upgrade()) {
                enqueue(
                    &tx,
                    UiCmd::UpsertSchedule(UpsertScheduleRequest {
                        id: Some(s.id),
                        queue_id: s.queue_id,
                        name: s.name,
                        enabled,
                        start_minute: s.start_minute,
                        end_minute: s.end_minute,
                        days_mask: s.days_mask,
                        speed_limit_bps: s.speed_limit_bps,
                        action_on_start: s.action_on_start,
                        action_on_end: s.action_on_end,
                    }),
                    Some(&win),
                );
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_delete_schedule(move |id_str| {
            if let Ok(id) = id_str.trim().parse::<u64>()
                && let Some(win) = w.upgrade()
            {
                enqueue(&tx, UiCmd::DeleteSchedule(id), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_save_archive_passwords(move |raw| {
            let passwords: Vec<String> = raw
                .split([',', '\n', ';'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            if passwords.is_empty() {
                return;
            }
            if let Some(win) = w.upgrade() {
                win.set_archive_passwords_input(SharedString::default());
                win.set_archive_settings_note("Saving archive passwords to OS keyring…".into());
                enqueue(&tx, UiCmd::SetArchivePasswords(passwords), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_clear_archive_passwords(move || {
            if let Some(win) = w.upgrade() {
                win.set_archive_settings_note("Clearing stored archive passwords…".into());
                enqueue(&tx, UiCmd::ClearArchivePasswords, Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_save_external_archive_tool(move |raw_path| {
            if let Some(win) = w.upgrade() {
                let p = raw_path.trim().to_string();
                if !p.is_empty() && !Path::new(&p).is_absolute() {
                    win.set_archive_settings_note(
                        "External RAR tool must be an absolute path (never PATH).".into(),
                    );
                    return;
                }
                let mode = win.get_theme_mode().to_string();
                save_prefs(&UiPrefs {
                    dark_mode: mode != "light",
                    theme_mode: mode,
                    compact_mode: win.get_compact_mode(),
                    show_details: win.get_show_details(),
                    external_archive_tool_path: p.clone(),
                    keep_original_archive: win.get_keep_original_archive(),
                });
                win.set_archive_settings_note(if p.is_empty() {
                    "Cleared external RAR tool path.".into()
                } else {
                    "Saved external RAR tool path.".into()
                });
            }
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_add_packagizer_rule(move |name, host, ext, cat, auto_extract| {
            let Some(win) = w.upgrade() else { return };
            let name = name.trim().to_string();
            if name.is_empty() {
                win.set_archive_settings_note("Rule name is required.".into());
                return;
            }
            let rule = PackagizerRuleInfo {
                id: 0,
                name,
                enabled: true,
                priority: 0,
                host_pattern: non_empty(host.as_str()),
                glob_pattern: None,
                extension: non_empty(ext.trim().trim_start_matches('.')),
                mime_prefix: None,
                min_size_bytes: None,
                target_category: non_empty(cat.as_str()),
                target_dir: None,
                target_queue_id: None,
                target_priority: None,
                auto_extract,
                package_template: None,
            };
            win.set_rule_name_input(SharedString::default());
            win.set_rule_host_input(SharedString::default());
            win.set_rule_ext_input(SharedString::default());
            win.set_rule_category_input(SharedString::default());
            win.set_rule_auto_extract_input(false);
            win.set_archive_settings_note("Saving Packagizer rule…".into());
            enqueue(&tx, UiCmd::UpsertPackagizerRule(rule), Some(&win));
        });
    }
    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_delete_packagizer_rule(move |id_str| {
            if let Ok(id) = id_str.trim().parse::<u64>()
                && let Some(win) = w.upgrade()
            {
                enqueue(&tx, UiCmd::DeletePackagizerRule(id), Some(&win));
            }
        });
    }
    {
        let w = window.as_weak();
        window.on_dismiss_event_lagged(move || {
            if let Some(win) = w.upgrade() {
                win.set_event_lagged_banner(SharedString::default());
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
                enqueue(&tx, UiCmd::FetchArchiveSettings, Some(&win));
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

    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_quit_app(move || {
            if let Some(win) = w.upgrade() {
                if !win.get_connected() {
                    let _ = win.hide();
                    return;
                }
                if !enqueue(&tx, UiCmd::ShutdownAndQuit, Some(&win)) {
                    let _ = win.hide();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        compute_today_segments, format_bytes, format_eta, format_speed, is_extracting_download,
        matches_filter,
    };
    use afflux_ipc::{
        DownloadInfo, DownloadState, ScheduleEndActionSpec, ScheduleInfo, ScheduleStartActionSpec,
    };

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
            package_id: None,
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
            package_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        assert!(matches_filter(&base, "downloading"));
        assert!(matches_filter(&base, "all"));
        assert!(!matches_filter(&base, "completed"));
    }

    #[test]
    fn schedule_request_resumes_even_when_speed_capped() {
        let req = build_schedule_request(Some(2), "Night".into(), 22 * 60, 6 * 60, 127, 500, true);
        assert_eq!(req.action_on_start, ScheduleStartActionSpec::Resume);
        assert_eq!(req.action_on_end, ScheduleEndActionSpec::Pause);
        assert_eq!(req.speed_limit_bps, 500 * 1024);
    }

    #[test]
    fn today_timeline_filters_by_weekday_and_midnight_wrap() {
        let schedules = vec![
            // Monday only (bit 0): 09:00 -> 12:00
            ScheduleInfo {
                id: 1,
                queue_id: Some(1),
                name: "MonDay".into(),
                enabled: true,
                start_minute: 9 * 60,
                end_minute: 12 * 60,
                days_mask: 0b000_0001,
                speed_limit_bps: 0,
                action_on_start: ScheduleStartActionSpec::Resume,
                action_on_end: ScheduleEndActionSpec::Pause,
            },
            // Sunday only (bit 6): 22:00 -> 06:00 (spills into Monday morning)
            ScheduleInfo {
                id: 2,
                queue_id: Some(2),
                name: "SunNight".into(),
                enabled: true,
                start_minute: 22 * 60,
                end_minute: 6 * 60,
                days_mask: 0b100_0000,
                speed_limit_bps: 0,
                action_on_start: ScheduleStartActionSpec::Resume,
                action_on_end: ScheduleEndActionSpec::Pause,
            },
            // Disabled schedule should never show
            ScheduleInfo {
                id: 3,
                queue_id: None,
                name: "Off".into(),
                enabled: false,
                start_minute: 0,
                end_minute: 12 * 60,
                days_mask: 127,
                speed_limit_bps: 0,
                action_on_start: ScheduleStartActionSpec::Resume,
                action_on_end: ScheduleEndActionSpec::None,
            },
        ];
        // On Monday (0): expect SunNight morning tail (0.0..0.25) + MonDay (0.375..0.5)
        let mon = compute_today_segments(&schedules, 0);
        assert_eq!(mon.len(), 2);
        assert!((mon[0].0 - 0.375).abs() < 1e-4 && (mon[0].1 - 0.5).abs() < 1e-4);
        assert!((mon[1].0 - 0.0).abs() < 1e-4 && (mon[1].1 - 0.25).abs() < 1e-4);
        // On Wednesday (2): neither window applies
        assert!(compute_today_segments(&schedules, 2).is_empty());
    }

    #[test]
    fn extracting_banner_matches_probing_media_jobs() {
        let mut info = DownloadInfo {
            id: 1,
            host: "youtube.com".into(),
            filename: "Extracting media…".into(),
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
            category: "Videos".into(),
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
        };
        assert!(is_extracting_download(&info));
        info.state = DownloadState::Downloading;
        assert!(!is_extracting_download(&info));
    }
}
