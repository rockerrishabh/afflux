use super::{CmdOutcome, IpcSession, send_req, update_ui};
use crate::state::{SharedViewState, UiCmd};
use crate::ui::MainWindow;
use afflux_ipc::{
    AddDownloadRequest, AddMediaDownloadRequest, Command, EnqueueMediaRequest, IpcStream,
    ListDownloadsRequest, RecordLiveStreamRequest, RefreshDownloadUrlRequest, UpsertQueueRequest,
};
use slint::ComponentHandle;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) async fn handle_ui_cmd(
    sess: &mut IpcSession,
    writer: &mut tokio::io::WriteHalf<IpcStream>,
    weak: &slint::Weak<MainWindow>,
    state: &Arc<Mutex<SharedViewState>>,
    cmd: UiCmd,
) -> CmdOutcome {
    match cmd {
        UiCmd::Reconnect => {
            sess.autostart_allowed = true;
            return CmdOutcome::Reconnect;
        }
        UiCmd::AddDownload {
            url,
            filename,
            headers,
        } => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::AddDownload(AddDownloadRequest {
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
                }),
            )
            .await;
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
                writer,
                &mut sess.next_id,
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
                sess.media_add_req_ids.insert(req_id);
            }
        }
        UiCmd::EnqueueMediaBatch(urls) => {
            for url in urls {
                let _ = send_req(
                    writer,
                    &mut sess.next_id,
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
            sess.playlist_req_id =
                send_req(writer, &mut sess.next_id, Command::ExtractPlaylist { url }).await;
            if sess.playlist_req_id.is_none() {
                update_ui(weak, |win| {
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
                writer,
                &mut sess.next_id,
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
            let _ = send_req(writer, &mut sess.next_id, Command::PauseDownload { id }).await;
        }
        UiCmd::Resume(id) => {
            let _ = send_req(writer, &mut sess.next_id, Command::ResumeDownload { id }).await;
        }
        UiCmd::Cancel(id) => {
            let _ = send_req(writer, &mut sess.next_id, Command::CancelDownload { id }).await;
        }
        UiCmd::PauseAll => {
            let _ = send_req(writer, &mut sess.next_id, Command::PauseAll).await;
        }
        UiCmd::ResumeAll => {
            let _ = send_req(writer, &mut sess.next_id, Command::ResumeAll).await;
        }
        UiCmd::RefreshLink {
            id,
            url,
            cookies,
            referer,
            user_agent,
        } => {
            sess.refresh_req_id = send_req(
                writer,
                &mut sess.next_id,
                Command::RefreshDownloadUrl(RefreshDownloadUrlRequest {
                    id,
                    url,
                    headers: BTreeMap::new(),
                    cookies,
                    referer,
                    user_agent,
                }),
            )
            .await;
        }
        UiCmd::FetchSettings => {
            let _ = send_req(writer, &mut sess.next_id, Command::GetSettings).await;
            let _ = send_req(writer, &mut sess.next_id, Command::GetDaemonStatus).await;
            if sess.sidecar_req_id.is_none() {
                sess.sidecar_req_id =
                    send_req(writer, &mut sess.next_id, Command::GetSidecarStatus).await;
            }
        }
        UiCmd::InstallSidecars => {
            sess.sidecar_req_id =
                send_req(writer, &mut sess.next_id, Command::InstallSidecars).await;
            if sess.sidecar_req_id.is_none() {
                update_ui(weak, |win| {
                    win.set_settings_sidecars_busy(false);
                    win.set_settings_sidecar_summary("Failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::RemoveSidecars => {
            sess.sidecar_req_id =
                send_req(writer, &mut sess.next_id, Command::RemoveSidecars).await;
            if sess.sidecar_req_id.is_none() {
                update_ui(weak, |win| {
                    win.set_settings_sidecars_busy(false);
                    win.set_settings_sidecar_summary("Failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::CheckForUpdates => {
            sess.update_req_id = send_req(
                writer,
                &mut sess.next_id,
                Command::CheckForUpdates { force: true },
            )
            .await;
            if sess.update_req_id.is_none() {
                update_ui(weak, |win| {
                    win.set_settings_update_status("Failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::ExtractMedia(url) => {
            sess.extract_req_id =
                send_req(writer, &mut sess.next_id, Command::ExtractMedia { url }).await;
            if sess.extract_req_id.is_none() {
                update_ui(weak, |win| {
                    win.set_media_loading(false);
                    win.set_media_error("Failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::SaveSettings(cfg) => {
            // "Saved" is only reported once the daemon's Settings
            // response (or its error) comes back for this request ID.
            sess.settings_save_req_id =
                send_req(writer, &mut sess.next_id, Command::UpdateSettings(cfg)).await;
            if sess.settings_save_req_id.is_none() {
                sess.banner_deadline = Some(Instant::now() + Duration::from_secs(5));
                update_ui(weak, |win| {
                    win.set_settings_note("Save failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::Remove { id, delete_file } => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::RemoveDownload { id, delete_file },
            )
            .await;
        }
        UiCmd::SaveProxySecret(proxy_url) => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::SetProxySecret { proxy_url },
            )
            .await;
            let _ = send_req(writer, &mut sess.next_id, Command::GetProxyStatus).await;
            let _ = send_req(writer, &mut sess.next_id, Command::GetDaemonStatus).await;
        }
        UiCmd::FetchQueues => {
            let _ = send_req(writer, &mut sess.next_id, Command::ListQueues).await;
        }
        UiCmd::CreateQueue(name) => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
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
                    writer,
                    &mut sess.next_id,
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
                    writer,
                    &mut sess.next_id,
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
            let _ = send_req(writer, &mut sess.next_id, Command::PauseQueue { queue_id }).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListQueues).await;
        }
        UiCmd::ResumeQueue(queue_id) => {
            let existing = state
                .lock()
                .ok()
                .and_then(|g| g.queues.iter().find(|q| q.id == queue_id).cloned());
            if let Some(q) = existing {
                let _ = send_req(
                    writer,
                    &mut sess.next_id,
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
            let _ = send_req(writer, &mut sess.next_id, Command::ResumeQueue { queue_id }).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListQueues).await;
        }
        UiCmd::DeleteQueue(id) => {
            let _ = send_req(writer, &mut sess.next_id, Command::DeleteQueue { id }).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListQueues).await;
        }
        UiCmd::GrabLinks(urls) => {
            let _ = send_req(writer, &mut sess.next_id, Command::GrabLinks { urls }).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListLinkGrabber).await;
        }
        UiCmd::RefreshGrabber => {
            let _ = send_req(writer, &mut sess.next_id, Command::ListLinkGrabber).await;
        }
        UiCmd::ProbeGrabber => {
            let sent = send_req(
                writer,
                &mut sess.next_id,
                Command::ProbeLinkGrabber { ids: Vec::new() },
            )
            .await;
            sess.probe_grabber_req_id = sent;
            if sent.is_none() {
                update_ui(weak, |win| {
                    win.set_grabber_busy(false);
                    win.set_grabber_note("Probe failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::SetGrabberSelected { ids, selected } => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::SetLinkGrabberSelected { ids, selected },
            )
            .await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListLinkGrabber).await;
        }
        UiCmd::StartGrabberSelected => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::StartLinkGrabber { ids: Vec::new() },
            )
            .await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListLinkGrabber).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackages).await;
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
        UiCmd::RemoveGrabberOffline => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::RemoveLinkGrabber {
                    ids: Vec::new(),
                    offline_only: true,
                },
            )
            .await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListLinkGrabber).await;
        }
        UiCmd::ClearGrabber => {
            let _ = send_req(writer, &mut sess.next_id, Command::ClearLinkGrabber).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListLinkGrabber).await;
        }
        UiCmd::RefreshPackages => {
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackages).await;
        }
        UiCmd::ExtractArchive {
            download_id,
            delete_after,
            external_tool_path,
        } => {
            let sent = send_req(
                writer,
                &mut sess.next_id,
                Command::ExtractArchive {
                    download_id,
                    delete_after,
                    external_tool_path,
                },
            )
            .await;
            sess.extract_archive_req = sent.map(|rid| (rid, download_id));
            if sent.is_none() {
                update_ui(weak, |win| {
                    win.set_packages_busy(false);
                    win.set_packages_note("Extraction failed: daemon unreachable.".into());
                });
            }
        }
        UiCmd::RefreshScheduler => {
            let _ = send_req(writer, &mut sess.next_id, Command::ListSchedules).await;
        }
        UiCmd::UpsertSchedule(req) => {
            let _ = send_req(writer, &mut sess.next_id, Command::UpsertSchedule(req)).await;
        }
        UiCmd::DeleteSchedule(id) => {
            let _ = send_req(writer, &mut sess.next_id, Command::DeleteSchedule { id }).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListSchedules).await;
        }
        UiCmd::FetchArchiveSettings => {
            let _ = send_req(writer, &mut sess.next_id, Command::GetArchivePasswordStatus).await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackagizerRules).await;
        }
        UiCmd::SetArchivePasswords(passwords) => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::SetArchivePasswords { passwords },
            )
            .await;
            let _ = send_req(writer, &mut sess.next_id, Command::GetArchivePasswordStatus).await;
            update_ui(weak, |win| {
                win.set_archive_settings_note("Archive passwords saved.".into());
            });
        }
        UiCmd::ClearArchivePasswords => {
            let _ = send_req(writer, &mut sess.next_id, Command::ClearArchivePasswords).await;
            let _ = send_req(writer, &mut sess.next_id, Command::GetArchivePasswordStatus).await;
            update_ui(weak, |win| {
                win.set_archive_settings_note("Archive passwords cleared.".into());
            });
        }
        UiCmd::UpsertPackagizerRule(rule) => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::UpsertPackagizerRule(rule),
            )
            .await;
        }
        UiCmd::DeletePackagizerRule(id) => {
            let _ = send_req(
                writer,
                &mut sess.next_id,
                Command::DeletePackagizerRule { id },
            )
            .await;
            let _ = send_req(writer, &mut sess.next_id, Command::ListPackagizerRules).await;
        }
        UiCmd::ShutdownAndQuit => {
            let _ = send_req(writer, &mut sess.next_id, Command::Shutdown).await;
            tokio::time::sleep(Duration::from_millis(120)).await;
            update_ui(weak, |win| {
                let _ = win.hide();
            });
            return CmdOutcome::Quit;
        }
    }
    CmdOutcome::Continue
}
