use super::enqueue;
use crate::state::{SharedViewState, UiCmd};
use crate::ui::{MainWindow, PlaylistItemRow, SubtitleOptionRow};
use afflux_ipc::MediaSubtitleSpec;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

pub(crate) fn wire(
    window: &MainWindow,
    view_state: &Arc<Mutex<SharedViewState>>,
    cmd_tx: &mpsc::Sender<UiCmd>,
) {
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
}
