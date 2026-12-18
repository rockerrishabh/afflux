package dev.afflux.app

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.systemBarsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextField
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.afflux_android_ffi.JobViewRecord

internal fun formatJobProgress(job: JobViewRecord): String = buildString {
    append(job.state)
    append(" · ")
    append(formatBytes(job.bytesCommitted))
    job.totalLen?.let { total ->
        append(" / ")
        append(formatBytes(total))
        if (total > 0UL) {
            append(" (")
            append("%.1f".format(job.bytesCommitted.toDouble() * 100.0 / total.toDouble()))
            append("%)")
        }
    }
}

class MainActivity : ComponentActivity() {
    private val notificationPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission(),
    ) { _ ->
        // Foreground downloads work even if notifications are denied on API 33+.
    }

    private fun requestNotificationPermissionIfNeeded() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.POST_NOTIFICATIONS,
            ) != PackageManager.PERMISSION_GRANTED
        ) {
            notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    private fun startTransferService(): Throwable? = runCatching {
        ContextCompat.startForegroundService(
            this,
            Intent(this, AffluxForegroundService::class.java)
                .setAction(AffluxForegroundService.ACTION_START_DOWNLOADS),
        )
    }.exceptionOrNull()

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        requestNotificationPermissionIfNeeded()

        setContent {
            MaterialTheme {
                Surface(modifier = Modifier.fillMaxSize()) {
                    Column(
                        modifier = Modifier
                            .fillMaxSize()
                            .systemBarsPadding()
                            .imePadding()
                            .padding(24.dp)
                            .verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        Text("Afflux", style = MaterialTheme.typography.titleLarge)

                        val scope = rememberCoroutineScope()
                        var jobs by remember { mutableStateOf<List<JobViewRecord>>(emptyList()) }
                        var dlUrl by remember { mutableStateOf("") }
                        var dlError by remember { mutableStateOf("") }

                        suspend fun refreshJobs() {
                            val result = withContext(Dispatchers.IO) {
                                runCatching { EngineHolder.get(this@MainActivity).listJobs() }
                            }
                            result.fold(
                                onSuccess = {
                                    jobs = it
                                    if (dlError.startsWith("Service unavailable:")) {
                                        dlError = ""
                                    }
                                },
                                onFailure = {
                                    dlError = "Service unavailable: ${it.message ?: it.javaClass.simpleName}"
                                },
                            )
                        }

                        fun runEngineAction(
                            startForegroundAfter: Boolean = false,
                            onSuccess: () -> Unit = {},
                            block: () -> Unit,
                        ) {
                            scope.launch {
                                val err = withContext(Dispatchers.IO) {
                                    runCatching(block).exceptionOrNull()
                                }
                                if (err != null) {
                                    dlError = err.message ?: err.javaClass.simpleName
                                    return@launch
                                }
                                dlError = ""
                                onSuccess()
                                if (startForegroundAfter) {
                                    startTransferService()?.let { fgErr ->
                                        dlError = fgErr.message ?: fgErr.javaClass.simpleName
                                    }
                                }
                                refreshJobs()
                            }
                        }

                        LaunchedEffect(Unit) {
                            while (true) {
                                refreshJobs()
                                delay(1000)
                            }
                        }

                        Text("Downloads", style = MaterialTheme.typography.titleMedium)
                        if (dlError.isNotEmpty()) {
                            Text(
                                dlError,
                                color = MaterialTheme.colorScheme.error,
                                style = MaterialTheme.typography.bodyMedium,
                            )
                        }
                        if (jobs.isEmpty()) {
                            Text("No downloads yet. Paste a URL below to get started.")
                        }

                        jobs.forEach { job ->
                            Column {
                                Text(
                                    job.destinationPath.substringAfterLast('/').substringAfterLast('\\'),
                                )
                                Text(formatJobProgress(job))
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    if (isActiveJobState(job.state)) {
                                        OutlinedButton(onClick = {
                                            runEngineAction {
                                                EngineHolder.get(this@MainActivity).pauseJob(job.id)
                                            }
                                        }) { Text("Pause") }
                                    } else if (job.state != "Complete") {
                                        OutlinedButton(onClick = {
                                            runEngineAction(startForegroundAfter = true) {
                                                EngineHolder.get(this@MainActivity).resumeJob(job.id)
                                            }
                                        }) { Text("Resume") }
                                    }
                                    OutlinedButton(onClick = {
                                        runEngineAction {
                                            EngineHolder.get(this@MainActivity).removeJob(job.id)
                                        }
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
                                    runEngineAction(
                                        startForegroundAfter = true,
                                        onSuccess = { dlUrl = "" },
                                    ) {
                                        EngineHolder.get(this@MainActivity).addDownload(u, null)
                                    }
                                }
                            }) { Text("Add") }
                        }
                        Text(
                            "Downloads run under a foreground service started on Add/Resume; it stops when no job is active.",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
        }
    }
}
