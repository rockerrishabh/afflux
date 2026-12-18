package dev.afflux.app

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import android.util.Log
import androidx.core.app.NotificationCompat

private const val CHANNEL_ID = "afflux_transfers"
private const val FGS_NOTIF_ID = 1002
private const val TAG = "AffluxTransferService"

internal fun isActiveJobState(state: String): Boolean =
    state in setOf("Downloading", "Probing", "Queued", "RetryScheduled")

internal fun formatTransferNotificationText(destinationPath: String, bytesCommitted: ULong): String {
    val name = destinationPath.substringAfterLast('/').substringAfterLast('\\')
    return "$name · ${formatBytes(bytesCommitted)}"
}

internal fun formatBytes(bytes: ULong): String = when {
    bytes < 1024UL -> "$bytes B"
    bytes < 1024UL * 1024UL -> "${"%.1f".format(bytes.toDouble() / 1024.0)} KiB"
    bytes < 1024UL * 1024UL * 1024UL -> "${"%.1f".format(bytes.toDouble() / (1024.0 * 1024.0))} MiB"
    else -> "${"%.2f".format(bytes.toDouble() / (1024.0 * 1024.0 * 1024.0))} GiB"
}

class AffluxForegroundService : Service() {
    @Volatile
    private var destroyed = false

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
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
                val active = jobs.filter { isActiveJobState(it.state) }
                if (active.isEmpty()) break
                val first = active.first()
                try {
                    builder
                        .setContentTitle("Afflux downloading")
                        .setContentText(formatTransferNotificationText(first.destinationPath, first.bytesCommitted))
                    mgr.notify(FGS_NOTIF_ID, builder.build())
                } catch (err: Throwable) {
                    Log.w(TAG, "downloads notify failed", err)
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

        return START_STICKY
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

private fun ensureNotificationChannel(context: Context) {
    val mgr = context.getSystemService(NotificationManager::class.java)
    val channel = NotificationChannel(
        CHANNEL_ID,
        "Downloads",
        NotificationManager.IMPORTANCE_LOW,
    )
    mgr.createNotificationChannel(channel)
}
