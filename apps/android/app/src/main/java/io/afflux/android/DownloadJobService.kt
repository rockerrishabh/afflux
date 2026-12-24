package io.afflux.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.job.JobParameters
import android.app.job.JobService
import android.util.Log
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Chapter 6 spike: a user-initiated data transfer (UIDT) job (Android 14+).
 * Scheduled while the app is visible. The job stays alive until the engine
 * download reaches a terminal state (so the transfer keeps UIDT protection),
 * and re-runs resume the existing download instead of adding a duplicate.
 */
class DownloadJobService : JobService() {
    /** State for one job execution; a rescheduled run gets a fresh instance. */
    private class JobRun(val params: JobParameters) {
        val stopped = AtomicBoolean(false)
        val finished = AtomicBoolean(false)
    }

    @Volatile
    private var currentRun: JobRun? = null

    override fun onStartJob(params: JobParameters): Boolean {
        val run = JobRun(params)
        currentRun = run
        // UIDT jobs that return true must post a notification promptly
        // (within ~10s) or the system stops them as unresponsive.
        postJobNotification(params)
        Thread {
            try {
                val engine = EngineHolder.get(this)
                // Dedup across ALL pages under a lock: a first-page-only check
                // would miss older matches, and two overlapping job executions
                // could both pass the check and add duplicates.
                var completed: uniffi.afflux_android.DownloadInfo? = null
                var id: ULong = 0uL
                synchronized(DEDUP_LOCK) {
                    var cursor: ULong? = null
                    var existing: uniffi.afflux_android.DownloadInfo? = null
                    while (completed == null && existing == null) {
                        val page = engine.listDownloads(cursor, 200u)
                        val sameUrl = page.downloads.filter { it.url == EngineHolder.TEST_URL }
                        completed = sameUrl.firstOrNull { it.state == "completed" }
                        existing = sameUrl.firstOrNull { it.state !in TERMINAL }
                        cursor = page.nextCursor ?: break
                    }
                    if (completed == null) {
                        id = existing?.id ?: engine.addDownload(
                            EngineHolder.TEST_URL, null, null, null, null,
                        )
                        if (existing?.state == "paused") {
                            engine.resume(id)
                        }
                    }
                }
                if (completed != null) {
                    Log.i(TAG, "UIDT job: download ${completed.id} already completed")
                    finish(run, false)
                    return@Thread
                }
                Log.i(TAG, "UIDT job tracking download id=$id")
                while (!run.stopped.get()) {
                    val info = engine.getDownload(id)
                    val state = info?.state
                    if (state == null || state in TERMINAL) {
                        finish(run, state != "completed")
                        break
                    }
                    Thread.sleep(POLL_MS)
                }
            } catch (t: Throwable) {
                Log.e(TAG, "UIDT job failed", t)
                finish(run, true)
            }
        }.start()
        return true
    }

    // Note: there is no JobService.onTimeout in the API 35 stub; UIDT quota
    // expiry surfaces through onStopJob, where returning true reschedules.
    // The engine download itself persists in the app process/DB checkpoint
    // and the rescheduled run resumes it via the dedup check above.
    override fun onStopJob(params: JobParameters): Boolean {
        Log.w(TAG, "UIDT job onStopJob: requesting reschedule")
        currentRun?.stopped?.set(true)
        return true
    }

    private fun finish(run: JobRun, reschedule: Boolean) {
        if (run.finished.compareAndSet(false, true)) {
            jobFinished(run.params, reschedule)
        }
    }

    private fun postJobNotification(params: JobParameters) {
        try {
            val manager = getSystemService(NotificationManager::class.java)
            manager.createNotificationChannel(
                NotificationChannel(
                    CHANNEL_ID,
                    "Downloads",
                    NotificationManager.IMPORTANCE_LOW,
                ),
            )
            val notification = Notification.Builder(this, CHANNEL_ID)
                .setSmallIcon(android.R.drawable.stat_sys_download)
                .setContentTitle("Afflux download running")
                .setContentText("User-initiated transfer in progress")
                .setOngoing(true)
                .build()
            setNotification(
                params,
                NOTIFICATION_ID,
                notification,
                JOB_END_NOTIFICATION_POLICY_REMOVE,
            )
        } catch (t: Throwable) {
            // Posting is best-effort here (e.g. POST_NOTIFICATIONS not yet
            // granted on API 33+); the job itself still runs.
            Log.w(TAG, "UIDT job notification failed", t)
        }
    }

    companion object {
        private val DEDUP_LOCK = Any()
        private const val TAG = "AffluxUIDT"
        private const val CHANNEL_ID = "afflux_downloads"
        private const val NOTIFICATION_ID = 2001
        private const val POLL_MS = 2000L
        private val TERMINAL = setOf("completed", "canceled", "failed", "remote_changed")
    }
}
