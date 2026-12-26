use crate::state::SharedViewState;
use crate::ui::{
    ArchiveRow, DownloadRow, FilterChipRow, LinkGrabberGroupRow, LinkGrabberItemRow, MainWindow,
    PackageFileRow, PackageRow, PackagizerRuleRow, QueueManageRow, ScheduleRow, SegmentBar,
    TimelineSegment,
};
use afflux_ipc::{
    DownloadInfo, DownloadState, LinkAvailabilitySpec, LinkGrabberItemInfo, ScheduleEndActionSpec,
    ScheduleInfo, ScheduleStartActionSpec, UpsertScheduleRequest,
};
use slint::{Model, ModelRc, SharedString, VecModel};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

pub(crate) fn parse_selected_id(win: &MainWindow) -> Option<u64> {
    win.get_selected_id().trim().parse::<u64>().ok()
}

/// Parses the settings speed-limit field (KB/s) into KB/s. Accepts a plain
/// number ("500"), suffixed forms ("500k", "2m", "1gb" — multipliers are
/// KB-based), and empty as 0 (unlimited). Anything else is `None` so the
/// caller can refuse the save instead of silently treating garbage as 0
/// (which would remove the limit the user meant to set).
pub(crate) fn parse_speed_kbps(text: &str) -> Option<u64> {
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

pub(crate) fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_string())
}

pub(crate) fn state_key(state: DownloadState) -> &'static str {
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

pub(crate) fn state_label(state: DownloadState) -> &'static str {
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

pub(crate) fn matches_filter(info: &DownloadInfo, filter: &str) -> bool {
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

pub(crate) fn refresh_ui_model(win: &MainWindow, state: &Arc<Mutex<SharedViewState>>) {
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
    let extracting_count = guard
        .downloads
        .values()
        .filter(|d| is_extracting_download(d))
        .count();
    if extracting_count > 0 {
        win.set_extracting_banner(
            format!("Extracting media metadata for {extracting_count} item(s)…").into(),
        );
    } else {
        win.set_extracting_banner(SharedString::default());
    }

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

pub(crate) fn progress_ratio(info: &DownloadInfo) -> f32 {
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

pub(crate) fn open_local_path(path: &Path) -> std::io::Result<()> {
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

pub(crate) fn refresh_grabber_model(win: &MainWindow, state: &Arc<Mutex<SharedViewState>>) {
    let Ok(guard) = state.lock() else {
        return;
    };
    let mut group_order = BTreeMap::<String, Vec<&LinkGrabberItemInfo>>::new();
    let mut online_total = 0usize;
    let mut offline_total = 0usize;
    for it in &guard.grabber_items {
        match it.availability {
            LinkAvailabilitySpec::Online => online_total += 1,
            LinkAvailabilitySpec::Offline => offline_total += 1,
            _ => {}
        }
        group_order
            .entry(it.package_name.clone())
            .or_default()
            .push(it);
    }

    let groups: Vec<LinkGrabberGroupRow> = group_order
        .iter()
        .map(|(name, list)| {
            let online = list
                .iter()
                .filter(|it| it.availability == LinkAvailabilitySpec::Online)
                .count();
            let offline = list
                .iter()
                .filter(|it| it.availability == LinkAvailabilitySpec::Offline)
                .count();
            let all_selected = !list.is_empty() && list.iter().all(|it| it.selected);
            let bytes_sum: u64 = list.iter().filter_map(|it| it.total_bytes).sum();
            let rule_badge = list
                .iter()
                .find_map(|it| it.target_category.clone())
                .unwrap_or_default();
            let summary = if bytes_sum > 0 {
                format!(
                    "{} file(s) · {} · {online} online",
                    list.len(),
                    format_bytes(bytes_sum)
                )
            } else {
                format!("{} file(s) · {online} online", list.len())
            };
            let nested_items: Vec<LinkGrabberItemRow> = list
                .iter()
                .map(|it| {
                    let avail = match it.availability {
                        LinkAvailabilitySpec::Online => "online",
                        LinkAvailabilitySpec::Offline => "offline",
                        LinkAvailabilitySpec::Checking => "checking",
                        LinkAvailabilitySpec::Unknown => "unknown",
                    };
                    LinkGrabberItemRow {
                        id: it.id.to_string().into(),
                        package_name: it.package_name.clone().into(),
                        filename: it.filename.clone().into(),
                        host: it.host.clone().into(),
                        availability: avail.into(),
                        size_text: it
                            .total_bytes
                            .map(format_bytes)
                            .unwrap_or_else(|| "—".into())
                            .into(),
                        mime_text: it.mime_type.clone().unwrap_or_default().into(),
                        rule_badge: it.target_category.clone().unwrap_or_default().into(),
                        is_duplicate: it.is_duplicate,
                        auto_extract: it.auto_extract,
                        selected: it.selected,
                        error_text: it.error_message.clone().unwrap_or_default().into(),
                    }
                })
                .collect();
            LinkGrabberGroupRow {
                name: name.clone().into(),
                summary: summary.into(),
                rule_badge: rule_badge.into(),
                item_count: list.len() as i32,
                online_count: online as i32,
                offline_count: offline as i32,
                all_selected,
                expanded: guard.expanded_grabber_groups.contains(name),
                items: ModelRc::from(Rc::new(VecModel::from(nested_items))),
            }
        })
        .collect();

    let summary = format!(
        "{} link(s) · {} package(s) · {online_total} online · {offline_total} offline",
        guard.grabber_items.len(),
        groups.len()
    );
    win.set_grabber_summary_text(summary.into());
    win.set_count_grabber(guard.grabber_items.len().to_string().into());
    win.set_grabber_has_items(!guard.grabber_items.is_empty());
    win.set_grabber_groups(ModelRc::from(Rc::new(VecModel::from(groups))));
}

pub(crate) fn detect_archive_format_label(filename: &str) -> Option<(&'static str, bool)> {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some(("TAR.GZ", false))
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        Some(("TAR.XZ", false))
    } else if lower.ends_with(".tar") {
        Some(("TAR", false))
    } else if lower.ends_with(".zip") {
        Some(("ZIP", false))
    } else if lower.ends_with(".7z") {
        Some(("7Z", false))
    } else if lower.ends_with(".gz") {
        Some(("GZ", false))
    } else if lower.ends_with(".xz") {
        Some(("XZ", false))
    } else if lower.ends_with(".rar") {
        Some(("RAR (ext)", true))
    } else {
        None
    }
}

pub(crate) fn refresh_packages_model(win: &MainWindow, state: &Arc<Mutex<SharedViewState>>) {
    let Ok(guard) = state.lock() else {
        return;
    };

    let mut pkg_rows = Vec::with_capacity(guard.packages.len());
    for pkg in &guard.packages {
        let members: Vec<&DownloadInfo> = guard
            .downloads
            .values()
            .filter(|d| d.package_id == Some(pkg.id))
            .collect();
        let total_files = members.len();
        let completed_files = members
            .iter()
            .filter(|d| d.state == DownloadState::Completed)
            .count();
        let failed_files = members
            .iter()
            .filter(|d| {
                matches!(
                    d.state,
                    DownloadState::Failed | DownloadState::RemoteChanged
                )
            })
            .count();
        let downloading_files = members
            .iter()
            .filter(|d| matches!(d.state, DownloadState::Downloading | DownloadState::Probing))
            .count();
        let prog = if total_files == 0 {
            0.0
        } else {
            let sum: f32 = members.iter().map(|d| progress_ratio(d)).sum();
            (sum / total_files as f32).clamp(0.0, 1.0)
        };
        let (status_label, state_key) = if total_files > 0 && completed_files == total_files {
            ("Completed", "completed")
        } else if failed_files > 0 {
            ("Has Failed", "failed")
        } else if downloading_files > 0 {
            ("Downloading", "downloading")
        } else {
            ("Queued", "queued")
        };
        let meta = format!(
            "{total_files} file(s) · {completed_files} done{}",
            pkg.category
                .as_deref()
                .map(|c| format!(" · {c}"))
                .unwrap_or_default()
        );
        let files: Vec<PackageFileRow> = members
            .into_iter()
            .map(|d| PackageFileRow {
                id: d.id.to_string().into(),
                package_id: pkg.id.to_string().into(),
                filename: d.filename.clone().into(),
                host: d.host.clone().into(),
                state_label: state_label(d.state).into(),
                state_key: state_key_for_dl(d.state).into(),
                progress_percent: progress_ratio(d),
                size_text: d
                    .total_bytes
                    .map(format_bytes)
                    .unwrap_or_else(|| "—".into())
                    .into(),
                is_archive: detect_archive_format_label(&d.filename).is_some(),
            })
            .collect();
        pkg_rows.push(PackageRow {
            id: pkg.id.to_string().into(),
            name: pkg.name.clone().into(),
            meta: meta.into(),
            progress_percent: prog,
            status_label: status_label.into(),
            state_key: state_key.into(),
            auto_extract: pkg.auto_extract,
            archive_extracted: pkg.archive_extracted,
            expanded: guard.expanded_packages.contains(&pkg.id),
            files: ModelRc::from(Rc::new(VecModel::from(files))),
        });
    }

    let mut archives = Vec::new();
    for d in guard.downloads.values().rev() {
        let Some((fmt, is_rar)) = detect_archive_format_label(&d.filename) else {
            continue;
        };
        let out_dir = guard
            .extracted_outputs
            .get(&d.id)
            .cloned()
            .unwrap_or_default();
        let extracted = !out_dir.is_empty();
        let can_extract = d.state == DownloadState::Completed;
        let (st_label, st_key) = if extracted {
            ("Extracted", "completed")
        } else if can_extract {
            ("Ready", "queued")
        } else {
            (state_label(d.state), state_key_for_dl(d.state))
        };
        archives.push(ArchiveRow {
            download_id: d.id.to_string().into(),
            filename: d.filename.clone().into(),
            format_label: fmt.into(),
            status_label: st_label.into(),
            state_key: st_key.into(),
            output_dir: out_dir.into(),
            size_text: d
                .total_bytes
                .map(format_bytes)
                .unwrap_or_else(|| "—".into())
                .into(),
            can_extract,
            can_open: extracted,
            is_rar,
        });
    }

    win.set_count_packages(pkg_rows.len().to_string().into());
    win.set_packages(ModelRc::from(Rc::new(VecModel::from(pkg_rows))));
    win.set_archives(ModelRc::from(Rc::new(VecModel::from(archives))));
}

pub(crate) fn is_extracting_download(d: &DownloadInfo) -> bool {
    d.state == DownloadState::Probing
        && (d.source_kind == "adaptive" || d.filename.starts_with("Extracting media"))
}

/// Builds a schedule upsert request that always uses `Resume` on start so a
/// speed-capped schedule with `pause_on_end` still restarts its queue on the
/// next window; `affluxd` independently enforces nonzero `speed_limit_bps`.
pub(crate) fn build_schedule_request(
    queue_id: Option<u64>,
    name: String,
    start_minute: u16,
    end_minute: u16,
    days_mask: u8,
    speed_kbps: u64,
    pause_on_end: bool,
) -> UpsertScheduleRequest {
    UpsertScheduleRequest {
        id: None,
        queue_id,
        name,
        enabled: true,
        start_minute,
        end_minute,
        days_mask,
        speed_limit_bps: speed_kbps.saturating_mul(1024),
        action_on_start: ScheduleStartActionSpec::Resume,
        action_on_end: if pause_on_end {
            ScheduleEndActionSpec::Pause
        } else {
            ScheduleEndActionSpec::None
        },
    }
}

/// Returns today's local weekday index (`0 = Monday .. 6 = Sunday`).
#[cfg(windows)]
pub(crate) fn current_local_weekday_mon0() -> u8 {
    #[repr(C)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    // SAFETY: GetLocalTime is part of kernel32 with standard C ABI matching SystemTimeWin.
    #[allow(unsafe_code)]
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }
    let mut st = SystemTimeWin {
        year: 0,
        month: 0,
        day_of_week: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0,
        milliseconds: 0,
    };
    // SAFETY: `st` is a valid stack buffer matching Win32 SYSTEMTIME.
    #[allow(unsafe_code)]
    unsafe {
        GetLocalTime(&mut st);
    }
    ((st.day_of_week + 6) % 7) as u8
}

#[cfg(unix)]
pub(crate) fn current_local_weekday_mon0() -> u8 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: `secs` and `tm` are valid pointers; `localtime_r` initializes `tm` on non-null return.
    #[allow(unsafe_code)]
    let ok = unsafe { !libc::localtime_r(&secs, tm.as_mut_ptr()).is_null() };
    if ok {
        // SAFETY: `localtime_r` returned non-null and initialized `tm`.
        #[allow(unsafe_code)]
        let tm = unsafe { tm.assume_init() };
        ((tm.tm_wday + 6) % 7) as u8
    } else {
        utc_weekday_mon0()
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn current_local_weekday_mon0() -> u8 {
    utc_weekday_mon0()
}

#[cfg_attr(windows, allow(dead_code))]
pub(crate) fn utc_weekday_mon0() -> u8 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400;
    // 1970-01-01 was Thursday (index 3 in Mon=0..Sun=6).
    ((days + 3) % 7) as u8
}

pub(crate) fn compute_today_segments(
    schedules: &[ScheduleInfo],
    weekday_mon0: u8,
) -> Vec<(f32, f32)> {
    let today_bit = 1u8 << (weekday_mon0 % 7);
    let prev_bit = 1u8 << ((weekday_mon0 + 6) % 7);
    let mut out = Vec::new();
    for s in schedules {
        if !s.enabled {
            continue;
        }
        let start = (s.start_minute.min(1440) as f32) / 1440.0;
        let end = (s.end_minute.min(1440) as f32) / 1440.0;
        if s.start_minute < s.end_minute {
            if s.days_mask & today_bit != 0 {
                out.push((start, end));
            }
        } else {
            // Window crosses midnight: tail from yesterday + head starting today.
            if s.days_mask & prev_bit != 0 && s.end_minute > 0 {
                out.push((0.0, end));
            }
            if s.days_mask & today_bit != 0 && s.start_minute < 1440 {
                out.push((start, 1.0));
            }
        }
    }
    out
}

pub(crate) fn state_key_for_dl(st: DownloadState) -> &'static str {
    state_key(st)
}

pub(crate) fn parse_hhmm(raw: &str) -> Option<u16> {
    let s = raw.trim();
    let (h, m) = s.split_once(':')?;
    let hh = h.parse::<u16>().ok()?;
    let mm = m.parse::<u16>().ok()?;
    if hh < 24 && mm < 60 {
        Some(hh * 60 + mm)
    } else {
        None
    }
}

pub(crate) fn format_hhmm(minute: u16) -> String {
    format!("{:02}:{:02}", (minute / 60) % 24, minute % 60)
}

pub(crate) fn format_days_mask(mask: u8) -> String {
    if mask & 127 == 127 {
        return "Daily".into();
    }
    if mask & 127 == 0b001_1111 {
        return "Weekdays".into();
    }
    if mask & 127 == 0b110_0000 {
        return "Weekends".into();
    }
    const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let parts: Vec<&str> = NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| mask & (1u8 << i) != 0)
        .map(|(_, n)| *n)
        .collect();
    if parts.is_empty() {
        "None".into()
    } else {
        parts.join(", ")
    }
}

pub(crate) fn refresh_scheduler_model(win: &MainWindow, state: &Arc<Mutex<SharedViewState>>) {
    let Ok(guard) = state.lock() else {
        return;
    };
    let rows: Vec<ScheduleRow> = guard
        .schedules
        .iter()
        .map(|s| {
            let queue_label = s
                .queue_id
                .and_then(|qid| {
                    guard
                        .queues
                        .iter()
                        .find(|q| q.id == qid)
                        .map(|q| q.name.clone())
                })
                .unwrap_or_else(|| "All Queues".into());
            let speed = if s.speed_limit_bps > 0 {
                format!("limit {}", format_speed(s.speed_limit_bps))
            } else {
                "unlimited".into()
            };
            let start_act = match s.action_on_start {
                ScheduleStartActionSpec::Resume => "Resume",
                ScheduleStartActionSpec::SpeedLimit => "Speed limit",
            };
            let end_act = match s.action_on_end {
                ScheduleEndActionSpec::Pause => "Pause",
                ScheduleEndActionSpec::None => "None",
            };
            ScheduleRow {
                id: s.id.to_string().into(),
                name: s.name.clone().into(),
                queue_label: queue_label.into(),
                window_label: format!(
                    "{} → {} ({speed})",
                    format_hhmm(s.start_minute),
                    format_hhmm(s.end_minute)
                )
                .into(),
                days_label: format_days_mask(s.days_mask).into(),
                actions_label: format!("On start: {start_act} · On end: {end_act}").into(),
                enabled: s.enabled,
            }
        })
        .collect();
    let segments: Vec<TimelineSegment> =
        compute_today_segments(&guard.schedules, current_local_weekday_mon0())
            .into_iter()
            .map(|(start_frac, end_frac)| TimelineSegment {
                start_frac,
                end_frac,
            })
            .collect();
    win.set_count_schedules(rows.len().to_string().into());
    win.set_schedules(ModelRc::from(Rc::new(VecModel::from(rows))));
    win.set_today_timeline_segments(ModelRc::from(Rc::new(VecModel::from(segments))));
}

pub(crate) fn refresh_rules_model(win: &MainWindow, state: &Arc<Mutex<SharedViewState>>) {
    let Ok(guard) = state.lock() else {
        return;
    };
    let rows: Vec<PackagizerRuleRow> = guard
        .packagizer_rules
        .iter()
        .map(|r| {
            let mut m = Vec::new();
            if let Some(h) = &r.host_pattern {
                m.push(format!("host:{h}"));
            }
            if let Some(g) = &r.glob_pattern {
                m.push(format!("glob:{g}"));
            }
            if let Some(e) = &r.extension {
                m.push(format!("ext:.{e}"));
            }
            let match_summary = if m.is_empty() {
                "any link".into()
            } else {
                m.join(" · ")
            };
            let mut a = Vec::new();
            if let Some(c) = &r.target_category {
                a.push(format!("cat:{c}"));
            }
            if let Some(q) = r.target_queue_id {
                a.push(format!("queue:#{q}"));
            }
            if r.auto_extract {
                a.push("auto-extract".into());
            }
            let action_summary = if a.is_empty() {
                "no action".into()
            } else {
                a.join(" · ")
            };
            PackagizerRuleRow {
                id: r.id.to_string().into(),
                name: r.name.clone().into(),
                match_summary: match_summary.into(),
                action_summary: action_summary.into(),
                priority_text: format!("P{}", r.priority).into(),
                enabled: r.enabled,
                auto_extract: r.auto_extract,
            }
        })
        .collect();
    win.set_packagizer_rules(ModelRc::from(Rc::new(VecModel::from(rows))));
}
