use super::enqueue;
use crate::models::{build_schedule_request, parse_hhmm, parse_speed_kbps};
use crate::state::{SharedViewState, UiCmd};
use crate::ui::MainWindow;
use afflux_ipc::UpsertScheduleRequest;
use slint::ComponentHandle;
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
}
