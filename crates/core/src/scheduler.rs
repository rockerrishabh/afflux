//! Priority-aware concurrency scheduler (global + per-host + per-queue limits)
//! and pure local time-window schedule evaluation.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub const DEFAULT_MAX_PER_HOST: usize = 4;

/// Action taken when a schedule window begins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStartAction {
    #[default]
    Resume,
    SpeedLimit,
}

impl ScheduleStartAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::SpeedLimit => "speed_limit",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "speed_limit" => Self::SpeedLimit,
            _ => Self::Resume,
        }
    }
}

/// Action taken when a schedule window ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleEndAction {
    #[default]
    Pause,
    None,
}

impl ScheduleEndAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "none" => Self::None,
            _ => Self::Pause,
        }
    }
}

/// Evaluates whether a schedule window is active at the given local `(weekday_bit, minute_of_day)`.
///
/// - `weekday_bit`: `0` = Monday .. `6` = Sunday (`days_mask` bitmask `0..=127`).
/// - `minute_of_day`: `0..=1439`.
/// - `start_minute == end_minute`: 24-hour window on any enabled day.
/// - `end_minute < start_minute`: wraps midnight (e.g. `23:00 -> 06:00`); after midnight
///   the window belongs to the previous day's bit in `days_mask`.
pub fn is_schedule_active(
    enabled: bool,
    start_minute: u16,
    end_minute: u16,
    days_mask: u8,
    weekday_idx: u8,
    minute_of_day: u16,
) -> bool {
    if !enabled || days_mask == 0 || weekday_idx >= 7 || start_minute >= 1440 || end_minute >= 1440
    {
        return false;
    }
    let today_bit = 1u8 << weekday_idx;
    if start_minute == end_minute {
        return (days_mask & today_bit) != 0;
    }
    if start_minute < end_minute {
        (days_mask & today_bit) != 0 && minute_of_day >= start_minute && minute_of_day < end_minute
    } else if minute_of_day >= start_minute {
        (days_mask & today_bit) != 0
    } else if minute_of_day < end_minute {
        let prev_day = (weekday_idx + 6) % 7;
        (days_mask & (1u8 << prev_day)) != 0
    } else {
        false
    }
}

/// Returns the current local `(weekday_idx_mon0, minute_of_day)`.
#[cfg(windows)]
pub fn current_local_weekday_minute() -> (u8, u16) {
    #[repr(C)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16, // 0 = Sunday .. 6 = Saturday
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
    // SAFETY: `st` is a valid, stack-allocated output buffer matching Win32 SYSTEMTIME.
    #[allow(unsafe_code)]
    unsafe {
        GetLocalTime(&mut st);
    }
    // Convert Sunday=0..Saturday=6 to Monday=0..Sunday=6.
    let weekday = ((st.day_of_week + 6) % 7) as u8;
    let minute = st
        .hour
        .saturating_mul(60)
        .saturating_add(st.minute)
        .min(1439);
    (weekday, minute)
}

#[cfg(unix)]
pub fn current_local_weekday_minute() -> (u8, u16) {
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
        let weekday = ((tm.tm_wday + 6) % 7) as u8;
        let minute = (tm.tm_hour.max(0) * 60 + tm.tm_min.max(0)).min(1439) as u16;
        (weekday, minute)
    } else {
        utc_weekday_minute()
    }
}

#[cfg(not(any(windows, unix)))]
pub fn current_local_weekday_minute() -> (u8, u16) {
    utc_weekday_minute()
}

#[allow(dead_code)]
fn utc_weekday_minute() -> (u8, u16) {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86_400;
    // Unix epoch (1970-01-01) was a Thursday (index 3 when Mon=0).
    let weekday = ((days + 3) % 7) as u8;
    let minute = ((secs % 86_400) / 60) as u16;
    (weekday, minute)
}

#[derive(Debug, Clone)]
struct QueueLimit {
    max_concurrent: usize,
    enabled: bool,
}

#[derive(Debug)]
struct Waiter {
    ticket: u64,
    download_id: Option<u64>,
    priority: i32,
    host: String,
    queue_id: u64,
    granted: bool,
    canceled: bool,
}

struct SchedulerState {
    max_global: usize,
    max_per_host: usize,
    active_global: usize,
    active_per_host: HashMap<String, usize>,
    active_per_queue: HashMap<u64, usize>,
    queue_limits: HashMap<u64, QueueLimit>,
    next_ticket: u64,
    waiters: Vec<Waiter>,
}

/// Unified priority-aware concurrency slot scheduler shared across HTTP and adaptive downloads.
#[derive(Clone)]
pub struct SlotScheduler {
    state: Arc<Mutex<SchedulerState>>,
    notify: Arc<Notify>,
}

/// RAII slot permit returned by [`SlotScheduler::acquire`]. Releases the slot on drop.
pub struct SlotPermit {
    scheduler: SlotScheduler,
    host: String,
    queue_id: u64,
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        self.scheduler.release(&self.host, self.queue_id);
    }
}

struct WaiterGuard {
    scheduler: SlotScheduler,
    ticket: u64,
    host: String,
    queue_id: u64,
    converted: bool,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if self.converted {
            return;
        }
        let mut need_notify = false;
        {
            let mut st = self
                .scheduler
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = st.waiters.iter().position(|w| w.ticket == self.ticket) {
                let w = st.waiters.remove(pos);
                if w.granted {
                    release_locked(&mut st, &self.host, self.queue_id);
                    need_notify = true;
                }
            }
        }
        if need_notify {
            self.scheduler.notify.notify_waiters();
        }
    }
}

fn can_grant(st: &SchedulerState, host: &str, queue_id: u64) -> bool {
    if st.active_global >= st.max_global {
        return false;
    }
    let host_active = st.active_per_host.get(host).copied().unwrap_or(0);
    if host_active >= st.max_per_host {
        return false;
    }
    if let Some(q) = st.queue_limits.get(&queue_id) {
        if !q.enabled {
            return false;
        }
        let q_active = st.active_per_queue.get(&queue_id).copied().unwrap_or(0);
        if q_active >= q.max_concurrent.max(1) {
            return false;
        }
    }
    true
}

fn grant_next_waiters(st: &mut SchedulerState) -> bool {
    let mut granted_any = false;
    loop {
        if st.active_global >= st.max_global {
            break;
        }
        // Pick highest priority (descending), breaking ties by ticket (ascending FIFO).
        let best_idx = st
            .waiters
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.granted && !w.canceled && can_grant(st, &w.host, w.queue_id))
            .max_by(|(_, a), (_, b)| {
                a.priority
                    .cmp(&b.priority)
                    .then_with(|| b.ticket.cmp(&a.ticket))
            })
            .map(|(idx, _)| idx);
        let Some(idx) = best_idx else {
            break;
        };
        let host = st.waiters[idx].host.clone();
        let queue_id = st.waiters[idx].queue_id;
        st.waiters[idx].granted = true;
        st.active_global += 1;
        *st.active_per_host.entry(host).or_insert(0) += 1;
        *st.active_per_queue.entry(queue_id).or_insert(0) += 1;
        granted_any = true;
    }
    granted_any
}

fn release_locked(st: &mut SchedulerState, host: &str, queue_id: u64) {
    st.active_global = st.active_global.saturating_sub(1);
    if let Some(v) = st.active_per_host.get_mut(host) {
        *v = v.saturating_sub(1);
        if *v == 0 {
            st.active_per_host.remove(host);
        }
    }
    if let Some(v) = st.active_per_queue.get_mut(&queue_id) {
        *v = v.saturating_sub(1);
        if *v == 0 {
            st.active_per_queue.remove(&queue_id);
        }
    }
    grant_next_waiters(st);
}

impl SlotScheduler {
    pub fn new(max_global: usize, max_per_host: usize) -> Self {
        Self {
            state: Arc::new(Mutex::new(SchedulerState {
                max_global: max_global.max(1),
                max_per_host: max_per_host.max(1),
                active_global: 0,
                active_per_host: HashMap::new(),
                active_per_queue: HashMap::new(),
                queue_limits: HashMap::new(),
                next_ticket: 1,
                waiters: Vec::new(),
            })),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn set_limits(&self, max_global: usize, max_per_host: usize) {
        let granted = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.max_global = max_global.max(1);
            st.max_per_host = max_per_host.max(1);
            grant_next_waiters(&mut st)
        };
        if granted {
            self.notify.notify_waiters();
        }
    }

    pub fn set_queue_limit(&self, queue_id: u64, max_concurrent: usize, enabled: bool) {
        let granted = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.queue_limits.insert(
                queue_id,
                QueueLimit {
                    max_concurrent: max_concurrent.max(1),
                    enabled,
                },
            );
            grant_next_waiters(&mut st)
        };
        if granted {
            self.notify.notify_waiters();
        }
    }

    pub fn remove_queue_limit(&self, queue_id: u64) {
        let granted = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.queue_limits.remove(&queue_id);
            grant_next_waiters(&mut st)
        };
        if granted {
            self.notify.notify_waiters();
        }
    }

    pub fn max_global(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_global
    }

    pub fn max_per_host(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_per_host
    }

    pub fn active_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_global
    }

    /// Updates the queue of an already-waiting download and immediately wakes eligible waiters.
    pub fn requeue(&self, download_id: u64, new_queue_id: u64) {
        let granted = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut changed = false;
            for w in &mut st.waiters {
                if !w.granted && w.download_id == Some(download_id) {
                    w.queue_id = new_queue_id;
                    changed = true;
                }
            }
            changed && grant_next_waiters(&mut st)
        };
        if granted {
            self.notify.notify_waiters();
        }
    }

    /// Acquires a slot honoring global, per-host, and per-queue concurrency limits
    /// in strict `(priority DESC, arrival ASC)` order. Cancel-safe across `.await`.
    pub async fn acquire(&self, host: &str, queue_id: u64, priority: i32) -> SlotPermit {
        self.acquire_for(None, host, queue_id, priority).await
    }

    /// Same as [`Self::acquire`], additionally associating the waiter with a `download_id`
    /// so [`Self::requeue`] can unblock it immediately when moved to another queue.
    pub async fn acquire_for(
        &self,
        download_id: Option<u64>,
        host: &str,
        queue_id: u64,
        priority: i32,
    ) -> SlotPermit {
        let norm_host = host.to_ascii_lowercase();
        let (ticket, granted_other) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if can_grant(&st, &norm_host, queue_id) && st.waiters.is_empty() {
                st.active_global += 1;
                *st.active_per_host.entry(norm_host.clone()).or_insert(0) += 1;
                *st.active_per_queue.entry(queue_id).or_insert(0) += 1;
                return SlotPermit {
                    scheduler: self.clone(),
                    host: norm_host,
                    queue_id,
                };
            }
            let ticket = st.next_ticket;
            st.next_ticket += 1;
            st.waiters.push(Waiter {
                ticket,
                download_id,
                priority,
                host: norm_host.clone(),
                queue_id,
                granted: false,
                canceled: false,
            });
            let granted = grant_next_waiters(&mut st);
            (ticket, granted)
        };
        if granted_other {
            self.notify.notify_waiters();
        }

        let mut guard = WaiterGuard {
            scheduler: self.clone(),
            ticket,
            host: norm_host.clone(),
            queue_id,
            converted: false,
        };

        loop {
            // Enable the notification BEFORE inspecting shared state so a grant/notify
            // racing between the check and `.await` cannot be lost.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = st.waiters.iter().position(|w| w.ticket == ticket)
                    && st.waiters[pos].granted
                {
                    st.waiters.remove(pos);
                    guard.converted = true;
                    return SlotPermit {
                        scheduler: self.clone(),
                        host: norm_host,
                        queue_id,
                    };
                }
            }
            notified.await;
        }
    }

    fn release(&self, host: &str, queue_id: u64) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            release_locked(&mut st, host, queue_id);
        }
        self.notify.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{Duration, sleep};

    #[test]
    fn schedule_handles_same_day_midnight_wrap_and_24h() {
        // Mon 09:00..17:00
        let mon = 1u8 << 0;
        assert!(is_schedule_active(true, 9 * 60, 17 * 60, mon, 0, 9 * 60));
        assert!(is_schedule_active(
            true,
            9 * 60,
            17 * 60,
            mon,
            0,
            16 * 60 + 59
        ));
        assert!(!is_schedule_active(true, 9 * 60, 17 * 60, mon, 0, 17 * 60));
        assert!(!is_schedule_active(true, 9 * 60, 17 * 60, mon, 1, 10 * 60));

        // Mon 23:00..06:00 wraps into Tue 00:00..05:59
        assert!(is_schedule_active(
            true,
            23 * 60,
            6 * 60,
            mon,
            0,
            23 * 60 + 30
        ));
        assert!(is_schedule_active(true, 23 * 60, 6 * 60, mon, 1, 2 * 60));
        assert!(!is_schedule_active(true, 23 * 60, 6 * 60, mon, 1, 6 * 60));
        assert!(!is_schedule_active(true, 23 * 60, 6 * 60, mon, 0, 2 * 60));

        // 24h window (start == end)
        assert!(is_schedule_active(true, 0, 0, mon, 0, 12 * 60));
        assert!(!is_schedule_active(true, 0, 0, mon, 2, 12 * 60));

        // Disabled
        assert!(!is_schedule_active(false, 0, 0, 127, 0, 12 * 60));
    }

    #[tokio::test]
    async fn prioritizes_higher_priority_waiters_and_respects_per_host() {
        let sched = SlotScheduler::new(1, 1);
        let hold = sched.acquire("a.example", 1, 0).await;

        let order = Arc::new(Mutex::new(Vec::<i32>::new()));
        let mut handles = Vec::new();
        for prio in [1, 10, 5] {
            let s = sched.clone();
            let o = order.clone();
            handles.push(tokio::spawn(async move {
                let _p = s.acquire("b.example", 1, prio).await;
                o.lock().unwrap().push(prio);
            }));
            sleep(Duration::from_millis(15)).await;
        }

        drop(hold);
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), vec![10, 5, 1]);
    }

    #[tokio::test]
    async fn enforces_per_host_and_queue_enable_toggle() {
        let sched = SlotScheduler::new(4, 2);
        let active_a = Arc::new(AtomicUsize::new(0));
        let p1 = sched.acquire("same.host", 1, 0).await;
        let p2 = sched.acquire("same.host", 1, 0).await;
        active_a.store(2, Ordering::SeqCst);

        let s_clone = sched.clone();
        let flag = Arc::new(AtomicUsize::new(0));
        let f_clone = flag.clone();
        let third = tokio::spawn(async move {
            let _p = s_clone.acquire("same.host", 1, 0).await;
            f_clone.store(1, Ordering::SeqCst);
        });
        sleep(Duration::from_millis(25)).await;
        assert_eq!(flag.load(Ordering::SeqCst), 0);

        // Disabling queue 2 blocks it until re-enabled.
        sched.set_queue_limit(2, 2, false);
        let s_q = sched.clone();
        let qflag = Arc::new(AtomicUsize::new(0));
        let qf = qflag.clone();
        let q_task = tokio::spawn(async move {
            let _p = s_q.acquire("other.host", 2, 0).await;
            qf.store(1, Ordering::SeqCst);
        });
        sleep(Duration::from_millis(25)).await;
        assert_eq!(qflag.load(Ordering::SeqCst), 0);

        sched.set_queue_limit(2, 2, true);
        q_task.await.unwrap();
        assert_eq!(qflag.load(Ordering::SeqCst), 1);

        drop(p1);
        third.await.unwrap();
        assert_eq!(flag.load(Ordering::SeqCst), 1);
        drop(p2);
    }
}
