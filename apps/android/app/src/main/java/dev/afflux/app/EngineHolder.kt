package dev.afflux.app

import android.content.Context
import uniffi.afflux_android_ffi.AndroidEngine

/**
 * Process-wide engine singleton: hosts the embedded afflux-service actor
 * (started lazily on first use). Shared by the activity UI and the
 * foreground service so both observe/manipulate the same downloads.
 */
object EngineHolder {
    @Volatile
    private var engine: AndroidEngine? = null

    @Synchronized
    fun get(context: Context): AndroidEngine {
        engine?.let { return it }
        val db = context.filesDir.resolve("afflux.db")
        val created = AndroidEngine(db.absolutePath)
        try {
            val downloadDir = context.getExternalFilesDir(null)?.resolve("Download")
                ?: context.filesDir.resolve("downloads")
            downloadDir.mkdirs()
            created.startService(downloadDir.absolutePath)
        } catch (err: Throwable) {
            created.close()
            throw err
        }
        engine = created
        return created
    }
}
