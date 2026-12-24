package io.afflux.android

import android.app.Activity
import android.app.job.JobInfo
import android.app.job.JobScheduler
import android.content.ComponentName
import android.os.Build
import android.os.Bundle
import android.text.method.ScrollingMovementMethod
import android.view.ViewGroup
import android.widget.Button
import android.widget.LinearLayout
import android.widget.TextView
import uniffi.afflux_android.AffluxEngine
import uniffi.afflux_android.ProgressCallback
import uniffi.afflux_android.ProgressEvent

/**
 * Chapter 6 spike activity (plain views; Compose arrives with the full app
 * in Chapter 8). Supports adb-driven validation extras:
 *   --es autostart https   start the HTTPS test download on launch
 *   --es autostart uidt    schedule the UIDT job on launch
 */
class MainActivity : Activity() {
    private lateinit var engine: AffluxEngine
    private lateinit var logView: TextView
    private lateinit var statusView: TextView

    @Volatile
    private var resumed = false

    @Volatile
    private var pendingUidt = false

    @Volatile
    private var notifDenied = false

    override fun onResume() {
        super.onResume()
        resumed = true
        if (pendingUidt) {
            pendingUidt = false
            scheduleUidt()
        }
    }

    override fun onPause() {
        resumed = false
        super.onPause()
    }

    override fun onDestroy() {
        // The process-wide engine must not retain this Activity via the
        // callback closure after destruction.
        if (::engine.isInitialized) {
            try {
                engine.clearCallback()
            } catch (_: Throwable) {
            }
        }
        super.onDestroy()
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
            setPadding(48, 48, 48, 48)
        }
        statusView = TextView(this).apply { text = "starting…" }
        logView = TextView(this).apply {
            movementMethod = ScrollingMovementMethod()
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT, 0, 1f,
            )
        }
        val httpsButton = Button(this).apply {
            text = "Start HTTPS test download"
            // Disabled until the engine finishes initializing: an early tap
            // would dereference the not-yet-set engine instead of failing cleanly.
            isEnabled = false
            setOnClickListener { startHttpsTest() }
        }
        val uidtButton = Button(this).apply {
            text = "Schedule UIDT download (Android 14+)"
            isEnabled = false
            setOnClickListener { scheduleUidt() }
        }
        root.addView(statusView)
        root.addView(httpsButton)
        root.addView(uidtButton)
        root.addView(logView)
        setContentView(root)

        Thread {
            try {
                val eng = EngineHolder.get(this)
                engine = eng
                // WeakReference: the process-wide engine must not retain this
                // Activity through the callback after destruction (onDestroy
                // also clears the callback explicitly).
                val activityRef = java.lang.ref.WeakReference(this)
                eng.setCallback(object : ProgressCallback {
                    override fun onEvent(event: ProgressEvent) {
                        val act = activityRef.get() ?: return
                        act.runOnUiThread {
                            act.appendLog(
                                "[${event.kind}] id=${event.id} state=${event.state} " +
                                    "bytes=${event.downloadedBytes}/${event.totalBytes} " +
                                    "speed=${event.speedBps} error=${event.errorCode ?: ""} ${event.error ?: ""}",
                            )
                            // State-change/warning events may carry zero
                            // progress fields; don't render those as a reset.
                            if (event.kind == "progress" || event.kind == "completed" ||
                                event.downloadedBytes > 0uL
                            ) {
                                act.statusView.text =
                                    "state=${event.state} bytes=${event.downloadedBytes}"
                            }
                        }
                    }
                })
                runOnUiThread {
                    statusView.text = "engine ready (session-only auth=${eng.isSessionOnlyAuth()})"
                    appendLog("engine ready")
                    httpsButton.isEnabled = true
                    uidtButton.isEnabled = true
                }
                // Autostart extras are adb validation aids: honor them only in
                // debuggable builds so other apps cannot drive downloads into
                // storage via crafted intents against a release install.
                val debuggable =
                    applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE != 0
                if (debuggable) {
                    when (intent.getStringExtra("autostart")) {
                        "https" -> startHttpsTest()
                        // Permission requests must be issued from the main thread.
                        "uidt" -> runOnUiThread { scheduleUidt() }
                    }
                }
            } catch (t: Throwable) {
                runOnUiThread { appendLog("engine init failed: $t") }
            }
        }.start()
    }

    private fun startHttpsTest() {
        Thread {
            try {
                val id = engine.addDownload(EngineHolder.TEST_URL, null, null, null, null)
                appendLog("added download id=$id url=${EngineHolder.TEST_URL}")
            } catch (t: Throwable) {
                appendLog("addDownload failed: $t")
            }
        }.start()
    }

    private fun scheduleUidt() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            appendLog("UIDT requires Android 14+ (API 34)")
            return
        }
        // UIDT scheduling is only accepted while the app is visible; async
        // engine startup may finish after the user leaves, so defer until
        // the next resume instead of scheduling blind.
        if (!resumed) {
            pendingUidt = true
            appendLog("UIDT deferred until Activity is resumed")
            return
        }
        if (!notifDenied &&
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) !=
            android.content.pm.PackageManager.PERMISSION_GRANTED
        ) {
            pendingUidt = true
            requestPermissions(
                arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),
                REQUEST_POST_NOTIFICATIONS,
            )
            appendLog("UIDT pending POST_NOTIFICATIONS permission")
            return
        }
        val scheduler = getSystemService(JOB_SCHEDULER_SERVICE) as JobScheduler
        val job = JobInfo.Builder(
            UIDT_JOB_ID,
            ComponentName(this, DownloadJobService::class.java),
        )
            .setUserInitiated(true)
            .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
            .build()
        try {
            val result = scheduler.schedule(job)
            appendLog("UIDT schedule result=$result (1=SUCCESS)")
        } catch (t: Throwable) {
            appendLog("UIDT schedule failed: $t")
        }
    }

    private fun appendLog(line: String) {
        runOnUiThread { logView.append(line + "\n") }
    }

    override fun onRequestPermissionsResult(
        requestCode: Int,
        permissions: Array<out String>,
        grantResults: IntArray,
    ) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        if (requestCode == REQUEST_POST_NOTIFICATIONS && pendingUidt) {
            pendingUidt = false
            val granted = grantResults.firstOrNull() ==
                android.content.pm.PackageManager.PERMISSION_GRANTED
            if (!granted) {
                // Do not loop re-requesting: schedule anyway (the service
                // posts its job notification best-effort) and remember the
                // denial for this process.
                notifDenied = true
                appendLog("POST_NOTIFICATIONS denied; scheduling UIDT anyway")
            }
            scheduleUidt()
        }
    }

    companion object {
        private const val UIDT_JOB_ID = 1001
        private const val REQUEST_POST_NOTIFICATIONS = 1002
    }
}
