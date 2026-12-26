use super::enqueue;
use crate::models::{
    expand_batch_urls, non_empty, open_local_path, parse_selected_id, refresh_ui_model,
};
use crate::prefs::{UiPrefs, normalize_theme_mode, save_prefs};
use crate::state::{MAX_BATCH_URLS, SharedViewState, UiCmd};
use crate::ui::MainWindow;
use slint::{ComponentHandle, Model, SharedString};
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub(crate) fn wire(
    window: &MainWindow,
    view_state: &Arc<Mutex<SharedViewState>>,
    cmd_tx: &mpsc::Sender<UiCmd>,
) {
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
                    minimize_to_tray: win.get_settings_minimize_to_tray(),
                    launch_on_login: win.get_settings_launch_on_login(),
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
                    minimize_to_tray: win.get_settings_minimize_to_tray(),
                    launch_on_login: win.get_settings_launch_on_login(),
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
                    minimize_to_tray: win.get_settings_minimize_to_tray(),
                    launch_on_login: win.get_settings_launch_on_login(),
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
                    minimize_to_tray: win.get_settings_minimize_to_tray(),
                    launch_on_login: win.get_settings_launch_on_login(),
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
}
