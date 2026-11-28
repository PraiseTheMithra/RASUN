package org.rasun.android

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.rasun.core.Phase
import org.rasun.core.RasunService
import org.rasun.core.ServiceOptions
import org.rasun.core.ServiceSnapshot
import org.rasun.core.signetDemoOptions
import org.rasun.core.startService
import org.rasun.core.validateOptions
import java.io.File
import java.nio.file.Files

data class RustCoreCheckResult(
    val firstStart: ServiceSnapshot,
    val firstStop: ServiceSnapshot,
    val restartedStart: ServiceSnapshot,
    val restartedStop: ServiceSnapshot,
)

/**
 * Exercise the actual Kotlin-to-Rust engine lifecycle without relay access.
 * Creates its own temporary directory beneath an existing app-private cache
 * directory. The second run reopens the first run's initialized state.
 */
suspend fun runRustCoreCheck(cacheDirectory: File): RustCoreCheckResult = withContext(Dispatchers.IO) {
    val state = Files.createTempDirectory(cacheDirectory.toPath(), "rasun-core-check-").toFile()
    try {
        val options = signetDemoOptions(state.absolutePath).copy(
            initialize = true,
            networkAvailable = false,
        )
        validateOptions(options)
        val first = runOfflineCycle(options)
        check(File(state, "state.json").isFile) {
            "Rust did not persist the initialized state"
        }
        val restarted = runOfflineCycle(options.copy(initialize = false))
        RustCoreCheckResult(first.first, first.second, restarted.first, restarted.second)
    } finally {
        state.deleteRecursively()
    }
}

private suspend fun runOfflineCycle(options: ServiceOptions): Pair<ServiceSnapshot, ServiceSnapshot> {
    var running: RasunService? = null
    try {
        return withTimeout(10_000) {
            val service = startService(options)
            running = service
            var current = service.status()
            while (current.phase != Phase.OFFLINE) {
                check(current.phase != Phase.BLOCKED && current.phase != Phase.STOPPED) {
                    service.failureMessage() ?: "Rust stopped before entering the offline state"
                }
                current = service.nextStatus(current)
                    ?: error("Rust ended before reporting its offline state")
            }
            check(current.pendingRequests == 0uL && current.pendingReplies == 0uL) {
                "A fresh offline engine unexpectedly has queued work"
            }
            check(current.connectedResponseRelays == 0uL) {
                "The offline engine unexpectedly reports a connected relay"
            }
            service.requestStop()
            service.waitStopped()
            val stopped = service.status()
            check(stopped.phase == Phase.STOPPED) {
                "Rust did not complete graceful shutdown"
            }
            current to stopped
        }
    } finally {
        running?.stopAndClose()
    }
}
