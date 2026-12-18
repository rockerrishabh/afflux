package dev.afflux.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TransferFormattingTest {
    @Test
    fun activeJobStateRecognizesRunningAndQueuedStates() {
        assertTrue(isActiveJobState("Downloading"))
        assertTrue(isActiveJobState("Probing"))
        assertTrue(isActiveJobState("Queued"))
        assertTrue(isActiveJobState("RetryScheduled"))
        assertFalse(isActiveJobState("Paused"))
        assertFalse(isActiveJobState("Complete"))
        assertFalse(isActiveJobState("Failed"))
    }

    @Test
    fun formatBytesFormatsUnitsCleanly() {
        assertEquals("512 B", formatBytes(512UL))
        assertEquals("1.5 KiB", formatBytes(1536UL))
        assertEquals("2.0 MiB", formatBytes((2UL * 1024UL * 1024UL)))
    }

    @Test
    fun notificationTextExtractsBasenameAcrossSeparators() {
        assertEquals(
            "archive.zip · 1.0 KiB",
            formatTransferNotificationText("/storage/emulated/0/Download/archive.zip", 1024UL),
        )
        assertEquals(
            "archive.zip · 5 B",
            formatTransferNotificationText("C:\\Users\\test\\Downloads\\archive.zip", 5UL),
        )
    }
}
