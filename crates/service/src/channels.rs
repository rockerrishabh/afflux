//! Per-job async channels from download tasks to the service actor:
//! cursor commits (actor-serialized through its single Store connection)
//! and lossy progress ticks.

use crate::actor::Command;
use afflux_core::CursorSink;
use tokio::sync::mpsc;

/// Lossy progress channel from a download task to its forwarder
/// (`(bytes_committed, total_len)` ticks; core `try_send`s, drops on full).
pub(crate) type ProgressSink = mpsc::Sender<(u64, Option<u64>)>;

/// Per-job async channels to the actor:
///
/// - cursor sink: core checkpoint tasks `send().await` a
///   `CursorCommit` and await the actor's oneshot reply. Every
///   commit therefore runs on the actor, serialized through its
///   single `Store` connection (the dedicated-writer design).
///   Never block a runtime thread on this reply: on a
///   current-thread runtime that starves the actor itself.
/// - progress: lossy. Core `try_send`s ticks; this forwarder
///   forwards them to the actor, which coalesces before emitting
///   to subscribers. A frozen UI never stalls a download.
pub(crate) fn task_channels(
    actor_tx_in: mpsc::Sender<Command>,
    job_id: u64,
) -> (Option<CursorSink>, Option<ProgressSink>) {
    let (commit_tx, mut commit_rx) = mpsc::channel::<afflux_core::CursorCommit>(64);
    let actor_tx = actor_tx_in.clone();
    tokio::spawn(async move {
        while let Some(commit) = commit_rx.recv().await {
            let afflux_core::CursorCommit {
                download_id,
                generation,
                updates,
                reply,
            } = commit;
            if actor_tx
                .send(Command::CommitCursors {
                    download_id,
                    generation,
                    updates,
                    reply,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let (progress_tx, mut progress_rx) = mpsc::channel::<(u64, Option<u64>)>(64);
    let actor_tx = actor_tx_in.clone();
    tokio::spawn(async move {
        while let Some((bytes, total)) = progress_rx.recv().await {
            if actor_tx
                .send(Command::Progress {
                    id: job_id,
                    bytes,
                    total,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
    (Some(commit_tx), Some(progress_tx))
}
