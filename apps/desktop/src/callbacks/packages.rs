use super::enqueue;
use crate::models::{non_empty, open_local_path, refresh_packages_model};
use crate::prefs::{UiPrefs, save_prefs};
use crate::state::{SharedViewState, UiCmd};
use crate::ui::MainWindow;
use slint::ComponentHandle;
use std::path::PathBuf;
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
                    minimize_to_tray: win.get_settings_minimize_to_tray(),
                    launch_on_login: win.get_settings_launch_on_login(),
                });
            }
        });
    }
}
