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

private const val CHANNEL_ID = "afflux_transfers"
private const val UIDT_JOB_ID = 1001
private const val FGS_NOTIF_ID = 1002
private const val GATE6_TAG = "AffluxGate6"

private fun runGate6TransferLoop(
    context: Context,
    notifyProgress: (Int, Int) -> Unit,
    onDone: () -> Unit,
) {
    Thread {
        val statusFile = context.filesDir.resolve("gate6-status.txt")
        val totalTicks = 15
        runCatching {
            statusFile.writeText("running 0/$totalTicks")
            for (tick in 1..totalTicks) {
                Thread.sleep(1000)
                val msg = "running $tick/$totalTicks (survives swipe-away)"
                statusFile.writeText(msg)
                Log.i(GATE6_TAG, msg)
                notifyProgress(tick, totalTicks)
            }
            statusFile.writeText("completed $totalTicks/$totalTicks ticks")
            Log.i(GATE6_TAG, "completed $totalTicks/$totalTicks ticks")
        }.onFailure { err ->
            val msg = "failed: ${err.javaClass.simpleName}: ${err.message}"
            statusFile.writeText(msg)
            Log.e(GATE6_TAG, msg, err)
        }
        onDone()
    }.start()
}

@RequiresApi(Build.VERSION_CODES.UPSIDE_DOWN_CAKE)
class AffluxUserInitiatedJobService : JobService() {
    override fun onStartJob(params: JobParameters): Boolean {
        val statusFile = filesDir.resolve("gate6-status.txt")
        runCatching {
            ensureNotificationChannel(this)
            val mgr = getSystemService(NotificationManager::class.java)
            val builder = NotificationCompat.Builder(this, CHANNEL_ID)
                .setContentTitle("Afflux Gate 6 Transfer")
                .setContentText("Running UIDT job 0/15")
                .setSmallIcon(android.R.drawable.stat_sys_download)
                .setOnlyAlertOnce(true)
                .setOngoing(true)
            setNotification(params, UIDT_JOB_ID, builder.build(), JOB_END_NOTIFICATION_POLICY_DETACH)

            runGate6TransferLoop(
                this,
                notifyProgress = { tick, total ->
                    try {
                        builder.setContentText("Running UIDT job $tick/$total")
                            .setProgress(total, tick, false)
                        mgr.notify(UIDT_JOB_ID, builder.build())
                    } catch (err: Throwable) {
                        Log.w(GATE6_TAG, "notifyProgress failed", err)
                    }
                },
                onDone = {
                    try {
                        val doneNotif = NotificationCompat.Builder(this, CHANNEL_ID)
                            .setContentTitle("Afflux Gate 6 Complete")
                            .setContentText("Finished 15/15 ticks")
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
        val reason =
            "stopReason=${params.stopReason}"
        filesDir.resolve("gate6-status.txt").writeText("interrupted by OS ($reason)")
        Log.w(GATE6_TAG, "onStopJob: $reason")
        return true
    }
}

class AffluxForegroundService : Service() {
    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        ensureNotificationChannel(this)
        val mgr = getSystemService(NotificationManager::class.java)
        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setContentTitle("Afflux Gate 6 Transfer")
            .setContentText("Running foreground service 0/15")
            .setSmallIcon(android.R.drawable.stat_sys_download)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
        startForeground(FGS_NOTIF_ID, builder.build())

        runGate6TransferLoop(
            this,
            notifyProgress = { tick, total ->
                builder.setContentText("Running foreground service $tick/$total")
                    .setProgress(total, tick, false)
                mgr.notify(FGS_NOTIF_ID, builder.build())
            },
            onDone = {
                stopForeground(STOP_FOREGROUND_DETACH)
                stopSelf(startId)
            },
        )
        return START_NOT_STICKY
    }

    override fun onBind(intent: Intent?): IBinder? = null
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
                "UIDT Job scheduled (RESULT_SUCCESS)"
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
