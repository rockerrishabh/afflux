use super::enqueue;
use crate::models::{
    expand_batch_urls, refresh_grabber_model, refresh_packages_model, refresh_scheduler_model,
};
use crate::state::{MAX_BATCH_URLS, SharedViewState, UiCmd};
use crate::ui::MainWindow;
use slint::{ComponentHandle, SharedString};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub(crate) fn wire(
    window: &MainWindow,
    view_state: &Arc<Mutex<SharedViewState>>,
    cmd_tx: &mpsc::Sender<UiCmd>,
) {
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
}
