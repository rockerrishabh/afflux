use super::enqueue;
use crate::models::{non_empty, parse_speed_kbps};
use crate::prefs::{
    UiPrefs, export_diagnostics_file, pick_folder_dialog, save_prefs, set_launch_on_login,
};
use crate::state::{SharedViewState, UiCmd};
use crate::ui::MainWindow;
use afflux_ipc::{DaemonSettings, OverwriteMode, PackagizerRuleInfo, PostActionSpec};
use slint::{ComponentHandle, SharedString};
use std::path::Path;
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
                    minimize_to_tray: win.get_settings_minimize_to_tray(),
                    launch_on_login: win.get_settings_launch_on_login(),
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
        window.on_browse_download_dir(move || {
            let initial = w
                .upgrade()
                .map(|win| win.get_settings_download_dir().to_string())
                .unwrap_or_default();
            let w_bg = w.clone();
            std::thread::spawn(move || {
                if let Some(chosen) = pick_folder_dialog(&initial) {
                    let _ = w_bg.upgrade_in_event_loop(move |win| {
                        win.set_settings_download_dir(chosen.into());
                    });
                }
            });
        });
    }

    {
        let w = window.as_weak();
        window.on_toggle_launch_on_login(move |enabled| {
            let mut prefs = crate::prefs::load_prefs();
            match set_launch_on_login(enabled) {
                Ok(()) => {
                    prefs.launch_on_login = enabled;
                    save_prefs(&prefs);
                    if let Some(win) = w.upgrade() {
                        win.set_settings_note(
                            if enabled {
                                "Login autostart enabled for Afflux Tray."
                            } else {
                                "Login autostart disabled."
                            }
                            .into(),
                        );
                    }
                }
                Err(err) => {
                    if let Some(win) = w.upgrade() {
                        win.set_settings_launch_on_login(!enabled);
                        win.set_settings_note(err.into());
                    }
                }
            }
        });
    }

    {
        let w = window.as_weak();
        window.on_toggle_minimize_to_tray(move |enabled| {
            let mut prefs = crate::prefs::load_prefs();
            prefs.minimize_to_tray = enabled;
            save_prefs(&prefs);
            if let Some(win) = w.upgrade() {
                win.set_settings_note(
                    if enabled {
                        "Minimize-to-tray preference saved."
                    } else {
                        "Window close will exit the desktop UI."
                    }
                    .into(),
                );
            }
        });
    }

    {
        let w = window.as_weak();
        window.on_export_diagnostics(move || {
            let Some(win) = w.upgrade() else { return };
            let report = format!(
                "Afflux Diagnostics (redacted)\nVersion: {}\nProtocol: {}\nConnected: {}\nKeyring: {}\nProxy: {}\n{}\n",
                win.get_app_version(),
                win.get_protocol_version_label(),
                win.get_connected(),
                win.get_settings_keyring_status(),
                win.get_settings_proxy_status(),
                win.get_diagnostics_text(),
            );
            match export_diagnostics_file(&report) {
                Ok(path) => {
                    win.set_diagnostics_export_status(
                        format!("Exported to {}", path.display()).into(),
                    );
                }
                Err(err) => {
                    win.set_diagnostics_export_status(format!("Export failed: {err}").into());
                }
            }
        });
    }

    {
        let w = window.as_weak();
        let tx = cmd_tx.clone();
        let st_save = view_state.clone();
        window.on_save_settings(
            move |dir, speed_kbps, proxy, max_conc, max_host, conns, check_upd, conflict_mode, post_action| {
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
                    let default_conflict_mode = match conflict_mode.as_str() {
                        "overwrite" => OverwriteMode::Overwrite,
                        "skip" => OverwriteMode::Skip,
                        _ => OverwriteMode::AutoRename,
                    };
                    let default_post_action = match post_action.as_str() {
                        "open_file" => PostActionSpec::OpenFile,
                        "open_folder" => PostActionSpec::OpenFolder,
                        "notify" => PostActionSpec::Notify,
                        _ => PostActionSpec::None,
                    };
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
                            default_conflict_mode,
                            default_post_action,
                        }),
                        Some(&win),
                    ) {
                        win.set_settings_note("Save failed: command queue full.".into());
                    }
                }
            },
        );
    }
}
