use super::{IpcSession, send_req, update_ui};
use crate::models::{
    refresh_grabber_model, refresh_packages_model, refresh_rules_model, refresh_scheduler_model,
};
use crate::state::{MediaSubtitleChoice, MediaTrackMeta, PlaylistChoice, SharedViewState};
use crate::ui::{MainWindow, MediaTrackRow, PlaylistItemRow, SidecarRow, SubtitleOptionRow};
use afflux_ipc::{
    Command, DownloadEvent, DownloadState, IpcStream, ListDownloadsRequest, ResponsePayload,
};
use slint::{ModelRc, SharedString, VecModel};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) async fn handle_response(
    sess: &mut IpcSession,
    writer: &mut tokio::io::WriteHalf<IpcStream>,
    weak: &slint::Weak<MainWindow>,
    state: &Arc<Mutex<SharedViewState>>,
    id: u64,
    payload: ResponsePayload,
) {
    match payload {
        ResponsePayload::DownloadList {
            downloads,
            next_cursor,
        } => {
            if sess.list_req_id == Some(id) {
                for d in downloads {
                    sess.staging_list.insert(d.id, d);
                }
                if let Some(next) = next_cursor {
                    sess.list_req_id = send_req(
                        writer,
                        &mut sess.next_id,
                        Command::ListDownloads(ListDownloadsRequest {
                            cursor: Some(next),
                            limit: Some(200),
                            filter: None,
                            category: None,
                            queue_id: None,
                            search: None,
                        }),
                    )
                    .await;
                } else {
                    if let Ok(mut g) = state.lock() {
                        g.downloads = std::mem::take(&mut sess.staging_list);
                    }
                    sess.list_req_id = None;
                    sess.dirty = true;
                    update_ui(weak, |win| {
                        win.set_event_lagged_banner(SharedString::default());
                    });
                }
            }
        }
        ResponsePayload::Download(info) => {
            let is_media_add = sess.media_add_req_ids.remove(&id);
            if is_media_add {
                sess.banner_deadline = Some(Instant::now() + Duration::from_secs(5));
            }
            let dl_id = info.id;
            let dl_name = info.filename.clone();
            if let Ok(mut g) = state.lock() {
                g.downloads.insert(dl_id, *info);
            }
            sess.dirty = true;
            if is_media_add {
                update_ui(weak, move |win| {
                    win.set_selected_id(dl_id.to_string().into());
                    win.set_status_banner(format!("Queued adaptive download: {dl_name}").into());
                });
            }
        }
        ResponsePayload::DaemonStatus(st_info) => {
            let warning = if st_info.session_only_auth {
                st_info.session_only_notice.clone().unwrap_or_else(|| {
                    "OS keyring unavailable; running in session-only credential mode.".into()
                })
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
            update_ui(weak, move |win| {
                win.set_keyring_warning(warning.into());
                win.set_settings_keyring_status(kr_label.into());
                if !restart_note.is_empty() {
                    win.set_settings_note(restart_note.into());
                }
            });
        }
        ResponsePayload::Settings(cfg) => {
            let was_save = sess.settings_save_req_id == Some(id);
            if was_save {
                sess.settings_save_req_id = None;
            }
            if let Ok(mut g) = state.lock() {
                g.max_per_host = cfg.max_per_host.max(1);
            }
            update_ui(weak, move |win| {
                win.set_settings_download_dir(cfg.default_download_dir.clone().into());
                win.set_settings_speed_kbps((cfg.global_speed_limit_bps / 1024).to_string().into());
                win.set_settings_proxy(cfg.proxy_url.unwrap_or_default().into());
                win.set_settings_max_concurrent(cfg.max_concurrent.to_string().into());
                win.set_settings_max_per_host(cfg.max_per_host.to_string().into());
                win.set_settings_connections(cfg.default_connections.to_string().into());
                win.set_settings_check_updates(cfg.check_updates_enabled);
                win.set_settings_conflict_mode(
                    match cfg.default_conflict_mode {
                        afflux_ipc::OverwriteMode::Overwrite => "overwrite",
                        afflux_ipc::OverwriteMode::Skip => "skip",
                        afflux_ipc::OverwriteMode::AutoRename => "auto_rename",
                    }
                    .into(),
                );
                win.set_settings_post_action(
                    match cfg.default_post_action {
                        afflux_ipc::PostActionSpec::OpenFile => "open_file",
                        afflux_ipc::PostActionSpec::OpenFolder => "open_folder",
                        afflux_ipc::PostActionSpec::Notify => "notify",
                        _ => "none",
                    }
                    .into(),
                );
                win.set_diagnostics_text(
                    format!("Download dir: {}", cfg.default_download_dir).into(),
                );
                win.set_settings_loaded(true);
                if was_save {
                    win.set_settings_note("Settings saved.".into());
                }
            });
            if was_save {
                let _ = send_req(writer, &mut sess.next_id, Command::GetDaemonStatus).await;
                let _ = send_req(writer, &mut sess.next_id, Command::GetProxyStatus).await;
            }
        }
        ResponsePayload::QueueList(list) => {
            if let Ok(mut g) = state.lock() {
                g.queues = list;
            }
            sess.dirty = true;
        }
        ResponsePayload::Queue(_) => {
            let _ = send_req(writer, &mut sess.next_id, Command::ListQueues).await;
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
            update_ui(weak, move |win| {
                win.set_settings_proxy_status(summary.into());
            });
        }
        ResponsePayload::Ok => {
            if sess.media_add_req_ids.remove(&id) {
                sess.banner_deadline = Some(Instant::now() + Duration::from_secs(6));
                update_ui(weak, |win| {
                    win.set_status_banner(
                        "Adaptive media download started — muxing with ffmpeg into your downloads folder.".into(),
                    );
                });
            } else if sess.refresh_req_id == Some(id) {
                sess.refresh_req_id = None;
                update_ui(weak, |win| {
                    win.set_show_refresh_dialog(false);
                    win.set_refresh_error(SharedString::default());
                });
            }
        }
        ResponsePayload::Error(err) => {
            let msg = err.message;
            if sess.settings_save_req_id == Some(id) {
                sess.settings_save_req_id = None;
                update_ui(weak, move |win| {
                    win.set_settings_note(format!("Save failed: {msg}").into());
                });
            } else if sess.refresh_req_id == Some(id) {
                sess.refresh_req_id = None;
                update_ui(weak, move |win| {
                    win.set_refresh_error(msg.into());
                });
            } else if sess.extract_req_id == Some(id) {
                sess.extract_req_id = None;
                update_ui(weak, move |win| {
                    win.set_media_loading(false);
                    win.set_media_error(msg.into());
                });
            } else if sess.playlist_req_id == Some(id) {
                sess.playlist_req_id = None;
                update_ui(weak, move |win| {
                    win.set_playlist_loading(false);
                    win.set_playlist_error(msg.into());
                });
            } else if sess.sidecar_req_id == Some(id) {
                sess.sidecar_req_id = None;
                update_ui(weak, move |win| {
                    win.set_settings_sidecars_busy(false);
                    win.set_settings_sidecar_summary(format!("Failed: {msg}").into());
                });
            } else if sess.update_req_id == Some(id) {
                sess.update_req_id = None;
                update_ui(weak, move |win| {
                    win.set_settings_update_status(format!("Update check failed: {msg}").into());
                });
            } else if sess.probe_grabber_req_id == Some(id) {
                sess.probe_grabber_req_id = None;
                update_ui(weak, move |win| {
                    win.set_grabber_busy(false);
                    win.set_grabber_note(format!("Probe failed: {msg}").into());
                });
            } else if sess.extract_archive_req.is_some_and(|(rid, _)| rid == id) {
                sess.extract_archive_req = None;
                update_ui(weak, move |win| {
                    win.set_packages_busy(false);
                    win.set_packages_note(format!("Extraction failed: {msg}").into());
                });
            } else {
                // Routine per-request error: the connection is
                // still alive, so show a transient banner (no
                // Retry affordance - see main.slint) that the
                // tick handler clears after a few seconds.
                sess.banner_deadline = Some(Instant::now() + Duration::from_secs(5));
                update_ui(weak, move |win| {
                    win.set_status_banner(msg.into());
                });
            }
        }
        ResponsePayload::SidecarStatus(sc) => {
            if sess.sidecar_req_id != Some(id) {
                return;
            }
            sess.sidecar_req_id = None;
            let summary = if sc.ready {
                format!("Ready · pair {}", sc.yt_dlp_pair_tag)
            } else {
                format!("Not installed / needs update · pair {}", sc.yt_dlp_pair_tag)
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
                    let external = !it.verified && it.system_path.is_some();
                    let status = if it.verified {
                        "SHA-256 verified".into()
                    } else if it.update_available {
                        "Update available".into()
                    } else if it.installed {
                        "Outdated / Unverified".into()
                    } else if external {
                        "System (external)".into()
                    } else {
                        "Missing".into()
                    };
                    SidecarRow {
                        name: it.kind.into(),
                        version: version.into(),
                        status,
                        verified: it.verified,
                        external,
                    }
                })
                .collect();
            update_ui(weak, move |win| {
                win.set_settings_sidecars_busy(false);
                win.set_settings_sidecar_summary(summary.into());
                win.set_settings_sidecars(ModelRc::from(Rc::new(VecModel::from(items))));
            });
        }
        ResponsePayload::UpdateCheck(info) => {
            if sess.update_req_id != Some(id) {
                return;
            }
            sess.update_req_id = None;
            let text = if info.skipped {
                "Update check skipped (disabled).".into()
            } else if info.update_available {
                format!(
                    "Update available: {} → {} ({})",
                    info.current_version, info.latest_version, info.release_url
                )
            } else {
                format!("Up to date ({}).", info.current_version)
            };
            update_ui(weak, move |win| {
                win.set_settings_update_status(text.into());
            });
        }
        ResponsePayload::MediaInfo(info) => {
            if sess.extract_req_id != Some(id) {
                return;
            }
            sess.extract_req_id = None;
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
                .unwrap_or_else(|| {
                    if info.is_live {
                        "LIVE".into()
                    } else {
                        "—".into()
                    }
                });
            let uploader = info.uploader.unwrap_or_else(|| "Unknown".into());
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
                let url_path = lower_url.split(['?', '#']).next().unwrap_or(&lower_url);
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
            update_ui(weak, move |win| {
                win.set_media_loading(false);
                win.set_media_title(title.into());
                win.set_media_meta(meta.into());
                win.set_media_subtitles(subs.into());
                win.set_media_is_live(is_live);
                win.set_media_has_thumbnail(has_thumb);
                win.set_media_subtitle_options(ModelRc::from(Rc::new(VecModel::from(sub_rows))));
                win.set_media_tracks(ModelRc::from(Rc::new(VecModel::from(tracks))));
            });
        }
        ResponsePayload::PlaylistInfo(pl) => {
            if sess.playlist_req_id != Some(id) {
                return;
            }
            sess.playlist_req_id = None;
            let pl_title = pl.title.unwrap_or_else(|| "Playlist Checklist".into());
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
            update_ui(weak, move |win| {
                win.set_playlist_loading(false);
                win.set_playlist_title(pl_title.into());
                win.set_playlist_items(ModelRc::from(Rc::new(VecModel::from(rows))));
            });
        }
        ResponsePayload::LinkGrabberList(list) => {
            let count = list.len();
            let clear_busy = sess.probe_grabber_req_id.is_none();
            if let Ok(mut g) = state.lock() {
                let prev_groups: BTreeSet<String> = g
                    .grabber_items
                    .iter()
                    .map(|it| it.package_name.clone())
                    .collect();
                for it in &list {
                    if !prev_groups.contains(&it.package_name) {
                        g.expanded_grabber_groups.insert(it.package_name.clone());
                    }
                }
                g.grabber_items = list;
            }
            let st = state.clone();
            update_ui(weak, move |win| {
                if clear_busy {
                    win.set_grabber_busy(false);
                }
                win.set_count_grabber(count.to_string().into());
                refresh_grabber_model(win, &st);
            });
        }
        ResponsePayload::PackageList(list) => {
            let count = list.len();
            if let Ok(mut g) = state.lock() {
                let prev_ids: BTreeSet<u64> = g.packages.iter().map(|p| p.id).collect();
                for p in &list {
                    if !prev_ids.contains(&p.id) {
                        g.expanded_packages.insert(p.id);
                    }
                }
                g.packages = list;
            }
            let st = state.clone();
            update_ui(weak, move |win| {
                win.set_count_packages(count.to_string().into());
                refresh_packages_model(win, &st);
            });
        }
        ResponsePayload::Package(_) => {
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackages).await;
        }
        ResponsePayload::ArchiveExtracted(res) => {
            if let Some((rid, dl_id)) = sess.extract_archive_req
                && rid == id
            {
                sess.extract_archive_req = None;
                if let Ok(mut g) = state.lock() {
                    g.extracted_outputs.insert(dl_id, res.output_dir.clone());
                }
            }
            let msg = match res.delete_warning {
                Some(w) => format!(
                    "Extracted {} file(s) ({}) to {} — warning: {w}",
                    res.extracted_files, res.format, res.output_dir
                ),
                None => format!(
                    "Extracted {} file(s) ({}) to {}",
                    res.extracted_files, res.format, res.output_dir
                ),
            };
            let st = state.clone();
            update_ui(weak, move |win| {
                win.set_packages_busy(false);
                win.set_packages_note(msg.into());
                refresh_packages_model(win, &st);
            });
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackages).await;
        }
        ResponsePayload::ScheduleList(list) => {
            let count = list.len();
            if let Ok(mut g) = state.lock() {
                g.schedules = list;
            }
            let st = state.clone();
            update_ui(weak, move |win| {
                win.set_count_schedules(count.to_string().into());
                refresh_scheduler_model(win, &st);
            });
        }
        ResponsePayload::Schedule(_) => {
            update_ui(weak, |win| {
                win.set_scheduler_note("Schedule saved.".into());
            });
            let _ = send_req(writer, &mut sess.next_id, Command::ListSchedules).await;
        }
        ResponsePayload::PackagizerRuleList(list) => {
            if let Ok(mut g) = state.lock() {
                g.packagizer_rules = list;
            }
            let st = state.clone();
            update_ui(weak, move |win| {
                refresh_rules_model(win, &st);
            });
        }
        ResponsePayload::PackagizerRule(_) => {
            update_ui(weak, |win| {
                win.set_archive_settings_note("Packagizer rule saved.".into());
            });
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackagizerRules).await;
        }
        ResponsePayload::ArchivePasswordStatus(ps) => {
            let summary = format!("Archive passwords: {} stored ({})", ps.count, ps.storage);
            if let Ok(mut g) = state.lock() {
                g.archive_password_status = Some(ps);
            }
            update_ui(weak, move |win| {
                win.set_archive_password_status_text(summary.into());
            });
        }
        ResponsePayload::Handshake(_)
        | ResponsePayload::Pong
        | ResponsePayload::Category(_)
        | ResponsePayload::CategoryList(_)
        | ResponsePayload::Count(_) => {}
    }
}

pub(crate) async fn handle_event(
    sess: &mut IpcSession,
    writer: &mut tokio::io::WriteHalf<IpcStream>,
    weak: &slint::Weak<MainWindow>,
    state: &Arc<Mutex<SharedViewState>>,
    event: DownloadEvent,
) {
    match event {
        DownloadEvent::Added { download } => {
            let info = *download;
            if let Ok(mut g) = state.lock() {
                // While a paginated list is in flight, events must
                // land in the staging snapshot; the final page
                // replaces the live map with it wholesale.
                let map = if sess.list_req_id.is_some() {
                    &mut sess.staging_list
                } else {
                    &mut g.downloads
                };
                map.insert(info.id, info);
            }
            sess.dirty = true;
        }
        DownloadEvent::Progress {
            id,
            state: st_val,
            downloaded_bytes,
            total_bytes,
            speed_bps,
        } => {
            if let Ok(mut g) = state.lock() {
                let map = if sess.list_req_id.is_some() {
                    &mut sess.staging_list
                } else {
                    &mut g.downloads
                };
                if let Some(row) = map.get_mut(&id) {
                    row.state = st_val;
                    row.downloaded_bytes = downloaded_bytes;
                    row.total_bytes = total_bytes;
                    row.speed_bps = speed_bps;
                    sess.dirty = true;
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
                let map = if sess.list_req_id.is_some() {
                    &mut sess.staging_list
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
                    sess.dirty = true;
                }
            }
        }
        DownloadEvent::Completed { id, total_bytes } => {
            if let Ok(mut g) = state.lock() {
                let map = if sess.list_req_id.is_some() {
                    &mut sess.staging_list
                } else {
                    &mut g.downloads
                };
                if let Some(row) = map.get_mut(&id) {
                    row.state = DownloadState::Completed;
                    row.total_bytes = Some(total_bytes);
                    row.downloaded_bytes = total_bytes;
                    row.speed_bps = 0;
                    sess.dirty = true;
                }
            }
        }
        DownloadEvent::Warning { id, message } => {
            sess.banner_deadline = Some(Instant::now() + Duration::from_secs(7));
            update_ui(weak, move |win| {
                win.set_status_banner(format!("#{id}: {message}").into());
            });
        }
        DownloadEvent::Removed { id } => {
            if let Ok(mut g) = state.lock() {
                g.downloads.remove(&id);
            }
            sess.staging_list.remove(&id);
            sess.dirty = true;
        }
        DownloadEvent::PowerCountdown {
            id,
            action,
            seconds,
        } => {
            sess.banner_deadline = Some(Instant::now() + Duration::from_secs(seconds));
            update_ui(weak, move |win| {
                win.set_status_banner(
                    format!(
                        "#{id} completed: {action} scheduled in {seconds}s (run `afflux cancel-power` to abort)"
                    )
                    .into(),
                );
            });
        }
        DownloadEvent::ResyncRequired { skipped } => {
            sess.staging_list.clear();
            update_ui(weak, move |win| {
                win.set_event_lagged_banner(
                    format!(
                        "Event stream lagged ({skipped} skipped) — resyncing transfer list from daemon."
                    )
                    .into(),
                );
            });
            sess.list_req_id = send_req(
                writer,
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
        }
    }
}
