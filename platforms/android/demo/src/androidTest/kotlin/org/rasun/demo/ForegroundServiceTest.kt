package org.rasun.demo

import android.content.Intent
import android.os.Build
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.rasun.core.Phase
import java.io.File

@RunWith(AndroidJUnit4::class)
class ForegroundServiceTest {
    @Test
    fun foregroundStartStopAndRestartRetainPendingAllocation() = runBlocking {
        val instrumentation = InstrumentationRegistry.getInstrumentation()
        val context = instrumentation.targetContext
        val directory = File(context.cacheDir, OfflineResponderTestService.DIRECTORY)
        directory.deleteRecursively()
        val automation = instrumentation.uiAutomation
        if (Build.VERSION.SDK_INT >= 29) automation.adoptShellPermissionIdentity()
        fun intent(action: String) = Intent(context, OfflineResponderTestService::class.java).setAction(action)
        suspend fun start(initialize: Boolean) {
            context.startForegroundService(intent(RasunForegroundService.ACTION_START)
                .putExtra(RasunForegroundService.EXTRA_INITIALIZE, initialize))
            withTimeout(30_000) {
                RasunForegroundService.status.first { it.active && it.snapshot?.phase == Phase.OFFLINE }
            }
        }
        suspend fun stop() {
            context.startService(intent(RasunForegroundService.ACTION_STOP))
            withTimeout(30_000) { RasunForegroundService.status.first { !it.active } }
        }
        try {
            start(initialize = true)
            stop()
            val state = File(directory, "state.json")
            assertTrue(state.isFile)
            val vectors = JSONObject(instrumentation.context.assets.open("compatibility-vectors.json")
                .bufferedReader().use { it.readText() })
            val committed = vectors.getJSONObject("state_example")
            state.writeText(committed.toString())
            start(initialize = false)
            assertEquals(1uL, RasunForegroundService.status.value.snapshot?.pendingReplies)
            stop()
            val restored = JSONObject(state.readText())
            assertEquals(committed.getString("wallet_id"), restored.getString("wallet_id"))
            assertEquals(committed.getJSONArray("recovery_messages").toString(), restored.getJSONArray("recovery_messages").toString())
            assertEquals(committed.getJSONObject("replies").toString(), restored.getJSONObject("replies").toString())
        } finally {
            context.startService(intent(RasunForegroundService.ACTION_STOP))
            withTimeout(30_000) { RasunForegroundService.status.first { !it.active } }
            if (Build.VERSION.SDK_INT >= 29) automation.dropShellPermissionIdentity()
            directory.deleteRecursively()
        }
    }
}
