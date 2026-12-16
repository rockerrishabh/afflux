package dev.afflux.app

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import android.os.IBinder
import android.util.Log
import androidx.annotation.RequiresApi
import androidx.core.app.NotificationCompat
import uniffi.afflux_android_ffi.AndroidEngine
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger

private const val CHANNEL_ID = "afflux_transfers"
private const val UIDT_JOB_ID = 1001
private const val FGS_NOTIF_ID = 1002
private const val GATE6_TAG = "AffluxGate6"
private const val GATE6_TOTAL_TICKS = 30

internal data class Gate6RunHandle(
    val stopRequested: AtomicBoolean = AtomicBoolean(false),
    val currentTick: AtomicInteger = AtomicInteger(0),
    val generation: Long = 1L,
    val networkDrops: Int = 0,
    val totalTicks: Int = GATE6_TOTAL_TICKS,
)

internal fun readGate6StatusSummary(context: Context): String {
    val dbFile = context.filesDir.resolve("afflux.db")
    val dbSummary = runCatching {
        AndroidEngine(dbFile.absolutePath).use { engine ->
            engine.loadGate6Checkpoint()?.let { cp ->
                "DB tick=${cp.tick}/${cp.total} state=${cp.state} gen=${cp.generation} drops=${cp.networkDrops}"
            }
        }
    }.getOrNull()
    val fileSummary = context.filesDir.resolve("gate6-status.txt")
        .takeIf { it.exists() }
        ?.readText()
    return listOfNotNull(dbSummary, fileSummary)
        .joinToString(" | ")
        .ifEmpty { "no Gate 6 run yet" }
}

private fun runGate6TransferLoop(
    context: Context,
    notifyProgress: (Int, Int, Long) -> Unit,
    onDone: () -> Unit,
): Gate6RunHandle {
    val dbPath = context.filesDir.resolve("afflux.db").absolutePath
    val existing = runCatching {
        AndroidEngine(dbPath).use { it.loadGate6Checkpoint() }
    }.getOrNull()

    val resuming = existing != null &&
        existing.state != "complete" &&
        existing.tick.toInt() < existing.total.toInt()
    val startTick = if (resuming) existing.tick.toInt() else 0
    val totalTicks = if (resuming) existing.total.toInt() else GATE6_TOTAL_TICKS
    val generation = (existing?.generation ?: 0UL).toLong() + 1L
    val networkDrops = existing?.networkDrops?.toInt() ?: 0

    val handle = Gate6RunHandle(
        currentTick = AtomicInteger(startTick),
        generation = generation,
        networkDrops = networkDrops,
        totalTicks = totalTicks,
    )

    Thread {
        val statusFile = context.filesDir.resolve("gate6-status.txt")
        runCatching {
            AndroidEngine(dbPath).use { engine ->
                engine.recordGate6Checkpoint(
                    startTick.toUInt(),
                    totalTicks.toUInt(),
                    "running",
                    generation.toULong(),
                    networkDrops.toUInt(),
                )
                statusFile.writeText(
                    "running $startTick/$totalTicks (gen=$generation, drops=$networkDrops)",
                )
                for (tick in (startTick + 1)..totalTicks) {
                    if (handle.stopRequested.get()) {
                        return@use
                    }
                    Thread.sleep(1000)
                    if (handle.stopRequested.get()) {
                        return@use
                    }
                    handle.currentTick.set(tick)
                    engine.recordGate6Checkpoint(
                        tick.toUInt(),
                        totalTicks.toUInt(),
                        "running",
                        generation.toULong(),
                        networkDrops.toUInt(),
                    )
                    val msg = "running $tick/$totalTicks (gen=$generation, drops=$networkDrops)"
                    statusFile.writeText(msg)
                    Log.i(GATE6_TAG, msg)
                    notifyProgress(tick, totalTicks, generation)
                }
                if (!handle.stopRequested.get()) {
                    engine.recordGate6Checkpoint(
                        totalTicks.toUInt(),
                        totalTicks.toUInt(),
                        "complete",
                        generation.toULong(),
                        networkDrops.toUInt(),
                    )
                    statusFile.writeText(
                        "completed $totalTicks/$totalTicks ticks (gen=$generation, drops=$networkDrops)",
                    )
                    Log.i(GATE6_TAG, "completed $totalTicks/$totalTicks (gen=$generation)")
                }
            }
        }.onFailure { err ->
            val msg = "failed: ${err.javaClass.simpleName}: ${err.message}"
            statusFile.writeText(msg)
            Log.e(GATE6_TAG, msg, err)
        }
        if (!handle.stopRequested.get()) {
            onDone()
        }
    }.start()
    return handle
}

@RequiresApi(Build.VERSION_CODES.UPSIDE_DOWN_CAKE)
class AffluxUserInitiatedJobService : JobService() {
    @Volatile
    private var activeHandle: Gate6RunHandle? = null

    override fun onStartJob(params: JobParameters): Boolean {
        val statusFile = filesDir.resolve("gate6-status.txt")
        runCatching {
            ensureNotificationChannel(this)
            val mgr = getSystemService(NotificationManager::class.java)
            val builder = NotificationCompat.Builder(this, CHANNEL_ID)
                .setContentTitle("Afflux Gate 6 Transfer")
                .setContentText("Starting durable SQLite UIDT job...")
                .setSmallIcon(android.R.drawable.stat_sys_download)
                .setOnlyAlertOnce(true)
                .setOngoing(true)
            setNotification(params, UIDT_JOB_ID, builder.build(), JOB_END_NOTIFICATION_POLICY_DETACH)

            activeHandle = runGate6TransferLoop(
                this,
                notifyProgress = { tick, total, gen ->
                    try {
                        builder.setContentText("Running UIDT $tick/$total (gen=$gen)")
                            .setProgress(total, tick, false)
                        mgr.notify(UIDT_JOB_ID, builder.build())
                    } catch (err: Throwable) {
                        Log.w(GATE6_TAG, "notifyProgress failed", err)
                    }
                },
                onDone = {
                    try {
                        val handle = activeHandle
                        val doneNotif = NotificationCompat.Builder(this, CHANNEL_ID)
                            .setContentTitle("Afflux Gate 6 Complete")
                            .setContentText(
                                "Finished ${handle?.totalTicks ?: GATE6_TOTAL_TICKS}/${handle?.totalTicks ?: GATE6_TOTAL_TICKS} (gen=${handle?.generation ?: 1})",
                            )
                            .setSmallIcon(android.R.drawable.stat_sys_download_done)
                            .setOngoing(false)
                            .build()
                        mgr.notify(UIDT_JOB_ID + 1, doneNotif)
                    } catch (err: Throwable) {
                        Log.w(GATE6_TAG, "completion notification failed", err)
                    }
                    jobFinished(params, false)
                },
            )
        }.onFailure { err ->
            statusFile.writeText("onStartJob error: ${err.javaClass.simpleName}: ${err.message}")
            Log.e(GATE6_TAG, "onStartJob failed", err)
            jobFinished(params, false)
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        val handle = activeHandle
        handle?.stopRequested?.set(true)
        val pausedTick = handle?.currentTick?.get() ?: 0
        val total = handle?.totalTicks ?: GATE6_TOTAL_TICKS
        val gen = handle?.generation ?: 1L
        val drops = (handle?.networkDrops ?: 0) + 1
        try {
            AndroidEngine(filesDir.resolve("afflux.db").absolutePath).use { engine ->
                engine.recordGate6Checkpoint(
                    pausedTick.toUInt(),
                    total.toUInt(),
                    "paused_os",
                    gen.toULong(),
                    drops.toUInt(),
                )
            }
        } catch (err: Throwable) {
            Log.w(GATE6_TAG, "failed to record paused_os checkpoint", err)
        }
        val msg = "paused by OS (stopReason=${params.stopReason}) at $pausedTick/$total (gen=$gen, drops=$drops); reschedule=true"
        filesDir.resolve("gate6-status.txt").writeText(msg)
        Log.w(GATE6_TAG, "onStopJob: $msg")
        return true
    }
}

class AffluxForegroundService : Service() {
    @Volatile
    private var destroyed = false

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_START_DOWNLOADS) {
            startDownloadsMode(startId)
            return START_STICKY
        }
        ensureNotificationChannel(this)
        val mgr = getSystemService(NotificationManager::class.java)
        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Afflux Gate 6 Transfer")
            .setContentText("Running foreground service 0/$GATE6_TOTAL_TICKS")
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
        startForeground(FGS_NOTIF_ID, builder.build())

        runGate6TransferLoop(
            this,
            notifyProgress = { tick, total, gen ->
                try {
                    builder.setContentText("Running FGS $tick/$total (gen=$gen)")
                        .setProgress(total, tick, false)
                    mgr.notify(FGS_NOTIF_ID, builder.build())
                } catch (err: Throwable) {
                    Log.w(GATE6_TAG, "FGS notifyProgress failed", err)
                }
            },
            onDone = {
                stopForeground(STOP_FOREGROUND_DETACH)
                stopSelf(startId)
            },
        )
        return START_NOT_STICKY
    }

    /**
     * Product mode: host the embedded download service in-process and keep
     * the process foreground while jobs are active; stop when idle.
     */
    private fun startDownloadsMode(startId: Int) {
        ensureNotificationChannel(this)
        val mgr = getSystemService(NotificationManager::class.java)
        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Afflux")
            .setContentText("Starting downloads…")
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
        startForeground(FGS_NOTIF_ID, builder.build())
        Thread {
            val engine = runCatching { EngineHolder.get(this) }.getOrNull()
            if (engine == null) {
                try {
                    builder.setContentText("Download service unavailable")
                    mgr.notify(FGS_NOTIF_ID, builder.build())
                } catch (_: Throwable) {
                }
                stopForeground(STOP_FOREGROUND_DETACH)
                stopSelf(startId)
                return@Thread
            }
            while (!destroyed) {
                val jobs = runCatching { engine.listJobs() }.getOrNull().orEmpty()
                val active = jobs.filter {
                    it.state in setOf("Downloading", "Probing", "Queued", "RetryScheduled")
                }
                if (active.isEmpty()) break
                val first = active.first()
                val name = first.destinationPath.substringAfterLast('/')
                try {
                    builder
                        .setContentTitle("Afflux downloading")
                        .setContentText("$name · ${first.bytesCommitted} bytes")
                    mgr.notify(FGS_NOTIF_ID, builder.build())
                } catch (err: Throwable) {
                    Log.w(GATE6_TAG, "downloads notify failed", err)
                }
                try {
                    Thread.sleep(1000)
                } catch (_: InterruptedException) {
                    break
                }
            }
            stopForeground(STOP_FOREGROUND_DETACH)
            stopSelf(startId)
        }.start()
    }

    override fun onDestroy() {
        destroyed = true
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    companion object {
        const val ACTION_START_DOWNLOADS = "dev.afflux.app.action.START_DOWNLOADS"
    }
}

fun scheduleTransferExecution(context: Context): String {
    return runCatching {
        context.filesDir.resolve("gate6-status.txt").writeText("scheduling...")
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val scheduler = context.getSystemService(JobScheduler::class.java)
            val netReq = NetworkRequest.Builder()
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .build()
            val info = JobInfo.Builder(
                UIDT_JOB_ID,
                ComponentName(context, AffluxUserInitiatedJobService::class.java),
            )
                .setUserInitiated(true)
                .setRequiredNetwork(netReq)
                .setEstimatedNetworkBytes(10_000_000L, 0L)
                .build()
            val code = scheduler.schedule(info)
            if (code == JobScheduler.RESULT_SUCCESS) {
                "UIDT Job scheduled (30s SQLite checkpoint, RESULT_SUCCESS)"
            } else {
                context.filesDir.resolve("gate6-status.txt").writeText("schedule returned RESULT_FAILURE ($code)")
                "UIDT Job failed to schedule (code=$code)"
            }
        } else {
            val intent = Intent(context, AffluxForegroundService::class.java)
            context.startForegroundService(intent)
            "ForegroundService started (API < 34)"
        }
    }.getOrElse { err ->
        val msg = "schedule error: ${err.javaClass.simpleName}: ${err.message}"
        context.filesDir.resolve("gate6-status.txt").writeText(msg)
        Log.e(GATE6_TAG, msg, err)
        msg
    }
}

private fun ensureNotificationChannel(context: Context) {
    val mgr = context.getSystemService(NotificationManager::class.java)
    val channel = NotificationChannel(
        CHANNEL_ID,
        "Downloads",
        NotificationManager.IMPORTANCE_LOW,
    )
    mgr.createNotificationChannel(channel)
}
