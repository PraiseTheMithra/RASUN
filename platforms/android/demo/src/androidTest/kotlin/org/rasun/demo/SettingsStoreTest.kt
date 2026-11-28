package org.rasun.demo

import android.util.Base64
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.json.JSONObject
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.rasun.android.RasunAndroid
import org.rasun.core.Network
import org.rasun.core.generateNostrSecret
import java.io.File
import java.security.KeyStore
import java.nio.file.Files
import java.util.UUID

@RunWith(AndroidJUnit4::class)
class SettingsStoreTest {
    private val context get() = InstrumentationRegistry.getInstrumentation().targetContext
    private val alias = "rasun.test.${UUID.randomUUID()}"
    private lateinit var root: File
    private lateinit var store: SettingsStore
    private lateinit var settings: AppSettings

    @Before
    fun setup() {
        root = File(context.cacheDir, alias).apply { mkdirs() }
        store = SettingsStore(context, root, alias)
        RasunAndroid.initialize(context)
        // BIP-32 test vector 1, not the app's public Signet demo fixture.
        settings = AppSettings(generateNostrSecret(), XPUB, Network.BITCOIN, requestPassword = "private-profile-password")
    }

    @After
    fun cleanup() {
        root.deleteRecursively()
        KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry(alias) }
    }

    @Test
    fun encryptedSettingsReloadWithoutPlaintextSecretsOrWalletDetails() {
        store.save(settings)
        val text = File(root, "settings.enc").readText()
        assertFalse(text.contains(settings.nostrSecret))
        assertFalse(text.contains(settings.requestPassword))
        assertFalse(text.contains(settings.xpub))
        assertEquals(settings, SettingsStore(context, root, alias).load())
        assertFalse(store.hasHistory()) // Saving must never initialize a wallet.
    }

    @Test
    fun existingHistoryRejectsIdentityChangesAndRetainsOriginalFiles() {
        store.save(settings)
        store.stateDirectory.mkdirs()
        val history = File(store.stateDirectory, "state.json").apply { writeText("history sentinel") }
        val before = File(root, "settings.enc").readBytes()
        try {
            store.save(settings.copy(nostrSecret = generateNostrSecret()))
            fail("Existing address history must retain its identity")
        } catch (_: IllegalStateException) { }
        assertArrayEquals(before, File(root, "settings.enc").readBytes())
        assertEquals(settings, store.load())
        store.save(settings.copy(requestPassword = "updated access policy"))
        assertEquals("history sentinel", history.readText())
    }

    @Test
    fun brokenHistorySymlinkCannotAuthorizeReplacingTheSavedIdentity() {
        store.save(settings)
        store.stateDirectory.mkdirs()
        val state = File(store.stateDirectory, "state.json").toPath()
        Files.createSymbolicLink(state, File(root, "missing-history").toPath())
        assertTrue(store.hasHistory())
        val before = File(root, "settings.enc").readBytes()
        try {
            store.save(settings.copy(nostrSecret = generateNostrSecret()))
            fail("A damaged history path must not look like a fresh wallet")
        } catch (_: IllegalStateException) { }
        assertArrayEquals(before, File(root, "settings.enc").readBytes())
        assertTrue(Files.isSymbolicLink(state))
    }

    @Test
    fun brokenSettingsSymlinkIsPreservedInsteadOfBecomingANewProfile() {
        val settingsFile = File(root, "settings.enc").toPath()
        val missing = File(root, "missing-settings").toPath()
        Files.createSymbolicLink(settingsFile, missing)
        var rejected = false
        try { store.save(settings) } catch (_: Exception) { rejected = true }
        assertTrue(rejected)
        assertTrue(Files.isSymbolicLink(settingsFile))
        assertFalse(Files.exists(missing))
    }

    @Test
    fun redirectedStateDirectoryCannotAuthorizeAChangedWallet() {
        store.save(settings)
        Files.createSymbolicLink(store.stateDirectory.toPath(), File(root, "missing-directory").toPath())
        assertTrue(store.hasHistory())
        val before = File(root, "settings.enc").readBytes()
        try {
            store.save(settings.copy(nostrSecret = generateNostrSecret()))
            fail("A redirected directory must not authorize a new identity")
        } catch (_: IllegalStateException) { }
        assertArrayEquals(before, File(root, "settings.enc").readBytes())
    }

    @Test
    fun tamperedCiphertextCannotBeReadOrSilentlyReplaced() {
        store.save(settings)
        val file = File(root, "settings.enc")
        val envelope = JSONObject(file.readText())
        val bytes = Base64.decode(envelope.getString("data"), Base64.NO_WRAP)
        bytes[bytes.lastIndex] = (bytes.last().toInt() xor 1).toByte()
        file.writeText(envelope.put("data", Base64.encodeToString(bytes, Base64.NO_WRAP)).toString())
        val corrupted = file.readBytes()
        var rejected = false
        try { store.load() } catch (_: Exception) { rejected = true }
        assertTrue(rejected)
        rejected = false
        try { store.save(settings) } catch (_: Exception) { rejected = true }
        assertTrue(rejected)
        assertArrayEquals(corrupted, file.readBytes())
    }

    @Test
    fun missingKeystoreKeyNeverCreatesAReplacementOverSavedSettings() {
        store.save(settings)
        val file = File(root, "settings.enc")
        val before = file.readBytes()
        val keystore = KeyStore.getInstance("AndroidKeyStore").apply { load(null); deleteEntry(alias) }
        var rejected = false
        try { store.save(settings) } catch (_: Exception) { rejected = true }
        assertTrue(rejected)
        assertFalse(keystore.containsAlias(alias))
        assertArrayEquals(before, file.readBytes())
    }

    companion object {
        private const val XPUB = "xpub661MyMwAqRbcFtXgS5sYJABqqG9YLmC4Q1Rdap9gSE8NqtwybGhePY2gZ29ESFjqJoCu1Rupje8YtGqsefD265TMg7usUDFdp6W1EGMcet8"
    }
}
