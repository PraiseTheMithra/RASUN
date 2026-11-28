package org.rasun.demo

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.rasun.android.RasunAndroid
import org.rasun.android.runRustCoreCheck
import org.rasun.core.Phase
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith

/** Runs on the installed app's actual Android/JNA/Rust stack, using no public services. */
@RunWith(AndroidJUnit4::class)
class RasunAndroidIntegrationTest {
    @Test
    fun testNativeInitializationAndLifecycle() = runBlocking {
        withTimeout(60_000) {
            val context = InstrumentationRegistry.getInstrumentation().targetContext
            Class.forName("org.rustls.platformverifier.CertificateVerifier")
            RasunAndroid.initialize(context)
            RasunAndroid.initialize(context) // Initialization must be idempotent.
            repeat(2) {
                val result = runRustCoreCheck(context.cacheDir)
                assertEquals(Phase.OFFLINE, result.firstStart.phase)
                assertEquals(Phase.STOPPED, result.firstStop.phase)
                assertEquals(Phase.OFFLINE, result.restartedStart.phase)
                assertEquals(Phase.STOPPED, result.restartedStop.phase)
            }
        }
    }
}
