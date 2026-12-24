package io.afflux.android

import android.content.Context
import uniffi.afflux_android.AffluxEngine
import java.io.File

/** Process-wide singleton for the Rust engine (loads the native library once). */
object EngineHolder {
    @Volatile
    private var engine: AffluxEngine? = null

    const val TEST_URL = "https://proof.ovh.net/files/1Mb.dat"

    @Synchronized
    fun get(context: Context): AffluxEngine {
        engine?.let { return it }
        System.loadLibrary("afflux_android")
        AffluxTls.nativeInit(context.applicationContext)
        val base = File(context.applicationContext.filesDir, "afflux")
        val created = AffluxEngine(
            File(base, "data").absolutePath,
            File(base, "downloads").absolutePath,
        )
        engine = created
        return created
    }
}
