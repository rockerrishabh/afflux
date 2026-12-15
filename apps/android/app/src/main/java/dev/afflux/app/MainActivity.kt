package dev.afflux.app

import android.Manifest
import android.content.ContentValues
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.provider.DocumentsContract
import android.provider.MediaStore
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import com.yausername.youtubedl_android.YoutubeDL
import com.yausername.youtubedl_android.YoutubeDLRequest
import kotlinx.coroutines.runBlocking
import uniffi.afflux_android_ffi.AndroidEngine
import uniffi.afflux_android_ffi.probeFdCapabilities

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val crashFile = filesDir.resolve("last-crash.txt")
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
        val initialGate6 = filesDir.resolve("gate6-status.txt")
            .takeIf { it.exists() }
            ?.readText()
            ?.let { "Gate 6 last status: $it" }
        val initialStatus = listOfNotNull(lastCrash, initialGate6)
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
                        status = "notif=$granted; $schedMsg. Swipe app away now and reopen after 15s"
                    }

                    val safLauncher = rememberLauncherForActivityResult(
                        contract = ActivityResultContracts.CreateDocument("application/octet-stream"),
                    ) { uri ->
                        if (uri == null) {
                            status = "SAF cancelled"
                            return@rememberLauncherForActivityResult
                        }
                        status = runCatching {
                            try {
                                contentResolver.openFileDescriptor(uri, "rw")?.use { pfd ->
                                    val report = probeFdCapabilities(pfd.fd)
                                    "SAF probe: seekable=${report.seekableRandomAccess}, sync=${report.syncDataSupported}, staging=${report.requiresAppStaging}"
                                } ?: "SAF returned null ParcelFileDescriptor"
                            } finally {
                                try {
                                    DocumentsContract.deleteDocument(contentResolver, uri)
                                } catch (_: Throwable) {
                                }
                            }
                        }.getOrElse { "SAF probe error: ${it.javaClass.simpleName}: ${it.message}" }
                    }

                    Column(
                        modifier = Modifier
                            .padding(24.dp)
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Text("Afflux Phase 0 Gate Harness", style = MaterialTheme.typography.titleLarge)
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
                                status = "Gate 6: initializing Rust engine & scheduling..."
                                Thread {
                                    val engineCheck = runCatching {
                                        AndroidEngine(filesDir.resolve("afflux.db").absolutePath).close()
                                        "Rust ok"
                                    }.getOrElse { "Rust init error: ${it.javaClass.simpleName}: ${it.message}" }
                                    val schedMsg = scheduleTransferExecution(this@MainActivity)
                                    runOnUiThread {
                                        status = "$engineCheck; $schedMsg. Wait for notification, then swipe app away and reopen after 15s"
                                    }
                                }.start()
                            }
                        }) {
                            Text("Gate 6: Start Background Transfer")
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
                        Button(onClick = { safLauncher.launch("afflux-saf-probe.bin") }) {
                            Text("Gate 7: Probe SAF FD")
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
                                        val [key1, id1] = AndroidKeyVault.loadOrInitMasterKey(applicationContext)
                                        val [key2, id2] = AndroidKeyVault.loadOrInitMasterKey(applicationContext)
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
