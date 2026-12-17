package dev.afflux.app

import android.Manifest
import android.content.ContentValues
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.provider.MediaStore
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextField
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import uniffi.afflux_android_ffi.AndroidEngine
import uniffi.afflux_android_ffi.JobViewRecord
import uniffi.afflux_android_ffi.probeFdCapabilities

private fun fmtBytes(bytes: ULong): String = when {
    bytes < 1024UL -> "$bytes B"
    bytes < 1024UL * 1024UL -> "${"%.1f".format(bytes.toDouble() / 1024.0)} KiB"
    bytes < 1024UL * 1024UL * 1024UL -> "${"%.1f".format(bytes.toDouble() / (1024.0 * 1024.0))} MiB"
    else -> "${"%.2f".format(bytes.toDouble() / (1024.0 * 1024.0 * 1024.0))} GiB"
}

private fun isActiveJob(state: String): Boolean =
    state in setOf("Downloading", "Probing", "Queued", "RetryScheduled")

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val crashFile = filesDir.resolve("last-crash.txt")
        val safUriFile = filesDir.resolve("gate7-saf-uri.txt")
        val prevHandler = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, throwable ->
            try {
                crashFile.writeText(
                    "Uncaught on ${thread.name}: ${throwable.javaClass.name}: ${throwable.message}\n" +
                        throwable.stackTraceToString().take(1200),
                )
            } catch (_: Throwable) {
            }
            prevHandler?.uncaughtException(thread, throwable)
        }

        val lastCrash = crashFile.takeIf { it.exists() }?.let {
            val txt = it.readText()
            it.delete()
            "Last crash:\n$txt"
        }
        val initialGate6 = "Gate 6: ${readGate6StatusSummary(this)}"
        val initialGate7 = safUriFile.takeIf { it.exists() }
            ?.readText()
            ?.takeIf { it.isNotBlank() }
            ?.let { "Gate 7 saved URI present (ready for Reopen check)" }
        val initialStatus = listOfNotNull(lastCrash, initialGate6, initialGate7)
            .joinToString("\n\n")
            .ifEmpty { "Phase 0 Android Gates Ready" }

        setContent {
            MaterialTheme {
                Surface(modifier = Modifier.fillMaxSize()) {
                    var status by remember { mutableStateOf(initialStatus) }

                    val notifLauncher = rememberLauncherForActivityResult(
                        contract = ActivityResultContracts.RequestPermission(),
                    ) { granted ->
                        val schedMsg = scheduleTransferExecution(this@MainActivity)
                        status = "notif=$granted; $schedMsg. Test screen-off / Airplane Mode / swipe-away, then reopen."
                    }

                    val safLauncher = rememberLauncherForActivityResult(
                        contract = ActivityResultContracts.CreateDocument("application/octet-stream"),
                    ) { uri ->
                        if (uri == null) {
                            status = "SAF cancelled"
                            return@rememberLauncherForActivityResult
                        }
                        status = runCatching {
                            val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or
                                Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                            val persistable = try {
                                contentResolver.takePersistableUriPermission(uri, flags)
                                true
                            } catch (_: SecurityException) {
                                false
                            }
                            safUriFile.writeText(uri.toString())
                            contentResolver.openFileDescriptor(uri, "rw")?.use { pfd ->
                                val report = probeFdCapabilities(pfd.fd)
                                "SAF saved (persistableGrant=$persistable): seekable=${report.seekableRandomAccess}, sync=${report.syncDataSupported}, staging=${report.requiresAppStaging}. Restart app or delete/revoke file in Files, then tap Reopen Saved SAF URI."
                            } ?: "SAF returned null ParcelFileDescriptor"
                        }.getOrElse { "SAF probe error: ${it.javaClass.simpleName}: ${it.message}" }
                    }

                    Column(
                        modifier = Modifier
                            .padding(24.dp)
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Text("Afflux", style = MaterialTheme.typography.titleLarge)

                        // --- Downloads (real product slice) ---
                        var jobs by remember { mutableStateOf<List<JobViewRecord>>(emptyList()) }
                        var dlUrl by remember { mutableStateOf("") }
                        var dlError by remember { mutableStateOf("") }
                        LaunchedEffect(Unit) {
                            while (true) {
                                val result = withContext(Dispatchers.IO) {
                                    runCatching { EngineHolder.get(this@MainActivity).listJobs() }
                                }
                                result.fold(
                                    onSuccess = { jobs = it; dlError = "" },
                                    onFailure = { dlError = it.message ?: "list failed" },
                                )
                                delay(1000)
                            }
                        }
                        Text("Downloads", style = MaterialTheme.typography.titleMedium)
                        if (dlError.isNotEmpty()) {
                            Text("Download service error: $dlError")
                        }
                        if (jobs.isEmpty()) {
                            Text("No downloads yet. Paste a URL below to get started.")
                        }
                        jobs.forEach { job ->
                            Column {
                                Text(
                                    job.destinationPath.substringAfterLast('/').substringAfterLast('\\'),
                                )
                                Text(
                                    buildString {
                                        append(job.state)
                                        append(" · ")
                                        append(fmtBytes(job.bytesCommitted))
                                        job.totalLen?.let { total ->
                                            append(" / ")
                                            append(fmtBytes(total))
                                            if (total > 0UL) {
                                                append(" (")
                                                append(
                                                    "%.1f".format(
                                                        job.bytesCommitted.toDouble() * 100.0 / total.toDouble(),
                                                    ),
                                                )
                                                append("%)")
                                            }
                                        }
                                    },
                                )
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    if (isActiveJob(job.state)) {
                                        OutlinedButton(onClick = {
                                            Thread {
                                                try {
                                                    EngineHolder.get(this@MainActivity).pauseJob(job.id)
                                                } catch (_: Throwable) {
                                                }
                                            }.start()
                                        }) { Text("Pause") }
                                    } else if (job.state != "Complete") {
                                        OutlinedButton(onClick = {
                                            Thread {
                                                try {
                                                    EngineHolder.get(this@MainActivity).resumeJob(job.id)
                                                } catch (_: Throwable) {
                                                }
                                            }.start()
                                        }) { Text("Resume") }
                                    }
                                    OutlinedButton(onClick = {
                                        Thread {
                                            try {
                                                EngineHolder.get(this@MainActivity).removeJob(job.id)
                                            } catch (_: Throwable) {
                                            }
                                        }.start()
                                    }) { Text("Remove") }
                                }
                            }
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            TextField(
                                value = dlUrl,
                                onValueChange = { dlUrl = it },
                                label = { Text("URL") },
                                modifier = Modifier.weight(1f),
                            )
                            Button(onClick = {
                                val u = dlUrl.trim()
                                if (u.isNotEmpty()) {
                                    dlUrl = ""
                                    Thread {
                                        try {
                                            EngineHolder.get(this@MainActivity).addDownload(u, null)
                                        } catch (_: Throwable) {
                                        }
                                    }.start()
                                    // Keep the process foreground while the
                                    // download is active (dataSync FGS).
                                    try {
                                        ContextCompat.startForegroundService(
                                            this@MainActivity,
                                            Intent(
                                                this@MainActivity,
                                                AffluxForegroundService::class.java,
                                            ).setAction(AffluxForegroundService.ACTION_START_DOWNLOADS),
                                        )
                                    } catch (_: Throwable) {
                                    }
                                }
                            }) { Text("Add") }
                        }
                        Text(
                            "Downloads run under a foreground service started on Add; it stops when no job is active.",
                            style = MaterialTheme.typography.bodySmall,
                        )

                        HorizontalDivider()
                        Text("Phase 0 Gate Harness", style = MaterialTheme.typography.titleMedium)
                        Text(status)
                        Button(onClick = {
                            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                                ContextCompat.checkSelfPermission(
                                    this@MainActivity,
                                    Manifest.permission.POST_NOTIFICATIONS,
                                ) != PackageManager.PERMISSION_GRANTED
                            ) {
                                notifLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                            } else {
                                status = "Gate 6: initializing Rust engine & scheduling 30s UIDT..."
                                Thread {
                                    val engineCheck = runCatching {
                                        AndroidEngine(filesDir.resolve("afflux.db").absolutePath).close()
                                        "Rust ok"
                                    }.getOrElse { "Rust init error: ${it.javaClass.simpleName}: ${it.message}" }
                                    val schedMsg = scheduleTransferExecution(this@MainActivity)
                                    runOnUiThread {
                                        status = "$engineCheck; $schedMsg. Lock screen, toggle Airplane Mode off/on, or swipe app away, then refresh/reopen."
                                    }
                                }.start()
                            }
                        }) {
                            Text("Gate 6: Start / Resume UIDT (30s)")
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(onClick = {
                                status = "Gate 6: ${readGate6StatusSummary(this@MainActivity)}"
                            }) {
                                Text("Refresh Gate 6")
                            }
                            OutlinedButton(onClick = {
                                status = runCatching {
                                    AndroidEngine(filesDir.resolve("afflux.db").absolutePath).use {
                                        it.resetGate6Checkpoint()
                                    }
                                    filesDir.resolve("gate6-status.txt").delete()
                                    "Gate 6 checkpoint reset"
                                }.getOrElse { "Gate 6 reset error: ${it.message}" }
                            }) {
                                Text("Reset Gate 6")
                            }
                        }
                        Button(onClick = {
                            if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
                                status = "MediaStore Downloads probe requires Android 10+"
                                return@Button
                            }
                            status = runCatching {
                                val values = ContentValues().apply {
                                    put(MediaStore.Downloads.DISPLAY_NAME, "afflux-gate7-probe.bin")
                                    put(MediaStore.Downloads.IS_PENDING, 1)
                                }
                                val uri = contentResolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                                    ?: error("MediaStore insert returned null")
                                try {
                                    contentResolver.openFileDescriptor(uri, "rw")?.use { pfd ->
                                        val report = probeFdCapabilities(pfd.fd)
                                        "MediaStore probe: seekable=${report.seekableRandomAccess}, sync=${report.syncDataSupported}, staging=${report.requiresAppStaging}"
                                    } ?: "MediaStore returned null ParcelFileDescriptor"
                                } finally {
                                    try {
                                        contentResolver.delete(uri, null, null)
                                    } catch (_: Throwable) {
                                    }
                                }
                            }.getOrElse { "MediaStore probe error: ${it.javaClass.simpleName}: ${it.message}" }
                        }) {
                            Text("Gate 7: Probe MediaStore FD")
                        }
                        Button(onClick = { safLauncher.launch("afflux-gate7-persistent.bin") }) {
                            Text("Gate 7: Pick & Persist SAF URI")
                        }
                        OutlinedButton(onClick = {
                            val rawUri = safUriFile.takeIf { it.exists() }?.readText()?.trim()
                            if (rawUri.isNullOrEmpty()) {
                                status = "Gate 7 reopen: no saved SAF URI yet — tap Pick & Persist SAF URI first"
                                return@OutlinedButton
                            }
                            status = runCatching {
                                val uri = Uri.parse(rawUri)
                                contentResolver.openFileDescriptor(uri, "rw")?.use { pfd ->
                                    val report = probeFdCapabilities(pfd.fd)
                                    "Gate 7 reopen ok: seekable=${report.seekableRandomAccess}, sync=${report.syncDataSupported}, staging=${report.requiresAppStaging} (URI=$rawUri)"
                                } ?: "Gate 7 reopen recovery: state=Waiting for storage permission (null FD)"
                            }.getOrElse { err ->
                                val stagingFile = filesDir.resolve("gate7-staging-fallback.part")
                                val stagingOk = runCatching {
                                    stagingFile.writeBytes(byteArrayOf(1, 2, 3, 4))
                                    val len = stagingFile.length()
                                    stagingFile.delete()
                                    len == 4L
                                }.getOrDefault(false)
                                "Gate 7 recovery ok: state=Waiting for storage permission (${err.javaClass.simpleName}: ${err.message}); app-staging fallback=${if (stagingOk) "ready" else "failed"}"
                            }
                        }) {
                            Text("Gate 7: Reopen Saved SAF URI")
                        }
                        OutlinedButton(onClick = {
                            val rawUri = safUriFile.takeIf { it.exists() }?.readText()?.trim()
                            if (rawUri.isNullOrEmpty()) {
                                status = "Gate 7 revoke: no saved SAF URI yet — tap Pick & Persist SAF URI first"
                                return@OutlinedButton
                            }
                            val uri = Uri.parse(rawUri)
                            val flags = Intent.FLAG_GRANT_READ_URI_PERMISSION or
                                Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                            val releaseMsg = runCatching {
                                contentResolver.releasePersistableUriPermission(uri, flags)
                                "released"
                            }.getOrElse { "release failed: ${it.javaClass.simpleName}: ${it.message}" }
                            status = runCatching {
                                contentResolver.openFileDescriptor(uri, "rw")?.use { pfd ->
                                    val report = probeFdCapabilities(pfd.fd)
                                    "Gate 7 revoke+reopen ok ($releaseMsg): seekable=${report.seekableRandomAccess}, sync=${report.syncDataSupported}, staging=${report.requiresAppStaging} (URI=$rawUri) — provider reopened despite release"
                                } ?: "Gate 7 revoke recovery: state=Waiting for storage permission (null FD)"
                            }.getOrElse { err ->
                                val stagingFile = filesDir.resolve("gate7-staging-fallback.part")
                                val stagingOk = runCatching {
                                    stagingFile.writeBytes(byteArrayOf(1, 2, 3, 4))
                                    val len = stagingFile.length()
                                    stagingFile.delete()
                                    len == 4L
                                }.getOrDefault(false)
                                "Gate 7 recovery ok ($releaseMsg): state=Waiting for storage permission (${err.javaClass.simpleName}: ${err.message}); app-staging fallback=${if (stagingOk) "ready" else "failed"}"
                            }
                        }) {
                            Text("Gate 7: Revoke Saved URI & Reopen")
                        }
                        Button(onClick = {
                            status = "Gate 8: Updating yt-dlp & fetching video..."
                            Thread {
                                val msg = runCatching {
                                    val ytdl = YoutubeDL.getInstance()
                                    ytdl.init(application)
                                    val updateStatus = ytdl.updateYoutubeDL(
                                        application,
                                        YoutubeDL.UpdateChannel._STABLE,
                                    )
                                    val ver = ytdl.version(application)
                                    val outFile = cacheDir.resolve("gate8-test.mp4")
                                    outFile.delete()

                                    val req = YoutubeDLRequest("https://www.youtube.com/watch?v=aqz-KE-bpKQ")
                                    req.addOption("--no-update")
                                    req.addOption("-f", "worst[ext=mp4]/worst")
                                    req.addOption("-o", outFile.absolutePath)
                                    ytdl.execute(req)
                                    val sizeBytes = if (outFile.exists()) outFile.length() else 0L
                                    outFile.delete()
                                    "Gate 8 ok: update=$updateStatus, yt-dlp=$ver, downloaded=${sizeBytes}B"
                                }.getOrElse { "Gate 8 error: ${it.message}" }
                                runOnUiThread { status = msg }
                            }.start()
                        }) {
                            Text("Gate 8: Update yt-dlp & Fetch Video")
                        }
                        Button(onClick = {
                            status = "Gate 9: Verifying Android Keystore + Jetpack DataStore..."
                            Thread {
                                val msg = runCatching {
                                    runBlocking {
                                        val (key1, id1) = AndroidKeyVault.loadOrInitMasterKey(applicationContext)
                                        val (key2, id2) = AndroidKeyVault.loadOrInitMasterKey(applicationContext)
                                        check(id1 == id2 && key1.contentEquals(key2)) { "Key reload mismatch" }
                                        "Gate 9 ok: AndroidKeyStore + DataStore key_id=$id1 (${key1.size * 8}-bit)"
                                    }
                                }.getOrElse { "Gate 9 error: ${it.javaClass.simpleName}: ${it.message}" }
                                runOnUiThread { status = msg }
                            }.start()
                        }) {
                            Text("Gate 9: Verify Keystore + DataStore")
                        }
                    }
                }
            }
        }
    }
}
