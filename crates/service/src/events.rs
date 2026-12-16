//! Coalesced service events for in-process UI hosts (and future daemon
//! IPC bridges). See `ServiceHandle::subscribe`.

use afflux_ipc::IpcJobView;

/// Events emitted to subscribers (in-process UI hosts and daemon IPC
/// bridges). `JobProgress` is lossy/coalesced under backpressure;
/// `JobUpdated`/`JobRemoved` are lifecycle-reliable (a lagging subscriber
/// may still miss frames after a broadcast overflow — `List` is the
/// source of truth for resync).
#[derive(Debug, Clone)]
pub enum ServiceEvent {
    JobUpdated {
        view: IpcJobView,
    },
    JobProgress {
        id: u64,
        bytes_committed: u64,
        total_len: Option<u64>,
    },
    JobRemoved {
        id: u64,
    },
}
