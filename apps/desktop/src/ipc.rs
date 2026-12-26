use crate::models::{
    refresh_grabber_model, refresh_packages_model, refresh_rules_model, refresh_scheduler_model,
    refresh_ui_model,
};
use crate::state::{
    MediaSubtitleChoice, MediaTrackMeta, PlaylistChoice, SPARKLINE_LEN, SharedViewState, UiCmd,
};
use crate::ui::{MainWindow, MediaTrackRow, PlaylistItemRow, SidecarRow, SubtitleOptionRow};
use afflux_ipc::{
    AddDownloadRequest, AddMediaDownloadRequest, ClientKind, Command, DEFAULT_MAX_FRAME_SIZE,
    DownloadEvent, DownloadInfo, DownloadState, EnqueueMediaRequest, Envelope, ErrorCode,
    HandshakeRequest, IpcStream, ListDownloadsRequest, PROTOCOL_VERSION, RecordLiveStreamRequest,
    RefreshDownloadUrlRequest, ResponsePayload, UpsertQueueRequest, default_endpoint, read_json,
    write_json,
};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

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
        let mut refresh_req_id: Option<u64> = None;
        let mut extract_req_id: Option<u64> = None;
        let mut playlist_req_id: Option<u64> = None;
        let mut media_add_req_ids = std::collections::HashSet::<u64>::new();
        let mut sidecar_req_id: Option<u64> = None;
        let mut update_req_id: Option<u64> = None;
        let mut settings_save_req_id: Option<u64> = None;
        let mut probe_grabber_req_id: Option<u64> = None;
        let mut extract_archive_req: Option<(u64, u64)> = None;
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
        let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
        let _ = send_req(&mut writer, &mut next_id, Command::ListPackages).await;
        let _ = send_req(&mut writer, &mut next_id, Command::ListSchedules).await;
        let _ = send_req(&mut writer, &mut next_id, Command::ListPackagizerRules).await;
        let _ = send_req(&mut writer, &mut next_id, Command::GetArchivePasswordStatus).await;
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
                                            update_ui(&weak, |win| {
                                                win.set_event_lagged_banner(SharedString::default());
                                            });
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
                                    } else if probe_grabber_req_id == Some(id) {
                                        probe_grabber_req_id = None;
                                        update_ui(&weak, move |win| {
                                            win.set_grabber_busy(false);
                                            win.set_grabber_note(format!("Probe failed: {msg}").into());
                                        });
                                    } else if extract_archive_req.is_some_and(|(rid, _)| rid == id) {
                                        extract_archive_req = None;
                                        update_ui(&weak, move |win| {
                                            win.set_packages_busy(false);
                                            win.set_packages_note(format!("Extraction failed: {msg}").into());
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
                                ResponsePayload::LinkGrabberList(list) => {
                                    let count = list.len();
                                    let clear_busy = probe_grabber_req_id.is_none();
                                    if let Ok(mut g) = state.lock() {
                                        let prev_groups: BTreeSet<String> = g
                                            .grabber_items
                                            .iter()
                                            .map(|it| it.package_name.clone())
                                            .collect();
                                        for it in &list {
                                            if !prev_groups.contains(&it.package_name) {
                                                g.expanded_grabber_groups
                                                    .insert(it.package_name.clone());
                                            }
                                        }
                                        g.grabber_items = list;
                                    }
                                    let st = state.clone();
                                    update_ui(&weak, move |win| {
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
                                        let prev_ids: BTreeSet<u64> =
                                            g.packages.iter().map(|p| p.id).collect();
                                        for p in &list {
                                            if !prev_ids.contains(&p.id) {
                                                g.expanded_packages.insert(p.id);
                                            }
                                        }
                                        g.packages = list;
                                    }
                                    let st = state.clone();
                                    update_ui(&weak, move |win| {
                                        win.set_count_packages(count.to_string().into());
                                        refresh_packages_model(win, &st);
                                    });
                                }
                                ResponsePayload::Package(_) => {
                                    let _ = send_req(&mut writer, &mut next_id, Command::ListPackages).await;
                                }
                                ResponsePayload::ArchiveExtracted(res) => {
                                    if let Some((rid, dl_id)) = extract_archive_req
                                        && rid == id
                                    {
                                        extract_archive_req = None;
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
                                    update_ui(&weak, move |win| {
                                        win.set_packages_busy(false);
                                        win.set_packages_note(msg.into());
                                        refresh_packages_model(win, &st);
                                    });
                                    let _ = send_req(&mut writer, &mut next_id, Command::ListPackages).await;
                                }
                                ResponsePayload::ScheduleList(list) => {
                                    let count = list.len();
                                    if let Ok(mut g) = state.lock() {
                                        g.schedules = list;
                                    }
                                    let st = state.clone();
                                    update_ui(&weak, move |win| {
                                        win.set_count_schedules(count.to_string().into());
                                        refresh_scheduler_model(win, &st);
                                    });
                                }
                                ResponsePayload::Schedule(_) => {
                                    update_ui(&weak, |win| {
                                        win.set_scheduler_note("Schedule saved.".into());
                                    });
                                    let _ = send_req(&mut writer, &mut next_id, Command::ListSchedules).await;
                                }
                                ResponsePayload::PackagizerRuleList(list) => {
                                    if let Ok(mut g) = state.lock() {
                                        g.packagizer_rules = list;
                                    }
                                    let st = state.clone();
                                    update_ui(&weak, move |win| {
                                        refresh_rules_model(win, &st);
                                    });
                                }
                                ResponsePayload::PackagizerRule(_) => {
                                    update_ui(&weak, |win| {
                                        win.set_archive_settings_note("Packagizer rule saved.".into());
                                    });
                                    let _ = send_req(&mut writer, &mut next_id, Command::ListPackagizerRules).await;
                                }
                                ResponsePayload::ArchivePasswordStatus(ps) => {
                                    let summary = format!(
                                        "Archive passwords: {} stored ({})",
                                        ps.count, ps.storage
                                    );
                                    if let Ok(mut g) = state.lock() {
                                        g.archive_password_status = Some(ps);
                                    }
                                    update_ui(&weak, move |win| {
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
                            DownloadEvent::ResyncRequired { skipped } => {
                                staging_list.clear();
                                update_ui(&weak, move |win| {
                                    win.set_event_lagged_banner(
                                        format!(
                                            "Event stream lagged ({skipped} skipped) — resyncing transfer list from daemon."
                                        )
                                        .into(),
                                    );
                                });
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
                        UiCmd::GrabLinks(urls) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::GrabLinks { urls }).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
                        }
                        UiCmd::RefreshGrabber => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
                        }
                        UiCmd::ProbeGrabber => {
                            let sent = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::ProbeLinkGrabber { ids: Vec::new() },
                            )
                            .await;
                            probe_grabber_req_id = sent;
                            if sent.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_grabber_busy(false);
                                    win.set_grabber_note("Probe failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::SetGrabberSelected { ids, selected } => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::SetLinkGrabberSelected { ids, selected },
                            )
                            .await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
                        }
                        UiCmd::StartGrabberSelected => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::StartLinkGrabber { ids: Vec::new() },
                            )
                            .await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListPackages).await;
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
                            )
                            .await;
                        }
                        UiCmd::RemoveGrabberOffline => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::RemoveLinkGrabber {
                                    ids: Vec::new(),
                                    offline_only: true,
                                },
                            )
                            .await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
                        }
                        UiCmd::ClearGrabber => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ClearLinkGrabber).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListLinkGrabber).await;
                        }
                        UiCmd::RefreshPackages => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ListPackages).await;
                        }
                        UiCmd::ExtractArchive {
                            download_id,
                            delete_after,
                            external_tool_path,
                        } => {
                            let sent = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::ExtractArchive {
                                    download_id,
                                    delete_after,
                                    external_tool_path,
                                },
                            )
                            .await;
                            extract_archive_req = sent.map(|rid| (rid, download_id));
                            if sent.is_none() {
                                update_ui(&weak, |win| {
                                    win.set_packages_busy(false);
                                    win.set_packages_note("Extraction failed: daemon unreachable.".into());
                                });
                            }
                        }
                        UiCmd::RefreshScheduler => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ListSchedules).await;
                        }
                        UiCmd::UpsertSchedule(req) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::UpsertSchedule(req)).await;
                        }
                        UiCmd::DeleteSchedule(id) => {
                            let _ = send_req(&mut writer, &mut next_id, Command::DeleteSchedule { id }).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListSchedules).await;
                        }
                        UiCmd::FetchArchiveSettings => {
                            let _ = send_req(&mut writer, &mut next_id, Command::GetArchivePasswordStatus).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListPackagizerRules).await;
                        }
                        UiCmd::SetArchivePasswords(passwords) => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::SetArchivePasswords { passwords },
                            )
                            .await;
                            let _ = send_req(&mut writer, &mut next_id, Command::GetArchivePasswordStatus).await;
                            update_ui(&weak, |win| {
                                win.set_archive_settings_note("Archive passwords saved.".into());
                            });
                        }
                        UiCmd::ClearArchivePasswords => {
                            let _ = send_req(&mut writer, &mut next_id, Command::ClearArchivePasswords).await;
                            let _ = send_req(&mut writer, &mut next_id, Command::GetArchivePasswordStatus).await;
                            update_ui(&weak, |win| {
                                win.set_archive_settings_note("Archive passwords cleared.".into());
                            });
                        }
                        UiCmd::UpsertPackagizerRule(rule) => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::UpsertPackagizerRule(rule),
                            )
                            .await;
                        }
                        UiCmd::DeletePackagizerRule(id) => {
                            let _ = send_req(
                                &mut writer,
                                &mut next_id,
                                Command::DeletePackagizerRule { id },
                            )
                            .await;
                            let _ = send_req(&mut writer, &mut next_id, Command::ListPackagizerRules).await;
                        }
                        UiCmd::ShutdownAndQuit => {
                            let _ = send_req(&mut writer, &mut next_id, Command::Shutdown).await;
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            update_ui(&weak, |win| {
                                let _ = win.hide();
                            });
                            reader_task.abort();
                            return;
                        }
                    }
                }
            }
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
