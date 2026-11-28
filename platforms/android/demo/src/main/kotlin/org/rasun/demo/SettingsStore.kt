package org.rasun.demo

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import android.util.Base64
import org.json.JSONObject
import org.rasun.core.validateOptions
import java.io.File
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.attribute.BasicFileAttributes
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** The key stays in Android Keystore; settings and allocation history never use Android backup. */
internal class SettingsStore(
    context: Context,
    internal val root: File = File(context.noBackupFilesDir, "rasun"),
    private val alias: String = "org.rasun.settings.v1",
) {
    val stateDirectory = File(root, "wallet-state")
    private val file = AtomicFile(File(root, "settings.enc"))

    fun hasHistory(): Boolean {
        val directory = attributes(stateDirectory) ?: return false
        if (!directory.isDirectory) return true // Preserve a damaged or redirected directory too.
        return listOf("state.json", "state.v1.backup.json", "state.v2.backup.json")
            .any { pathExists(File(stateDirectory, it)) }
    }

    fun load(): AppSettings? = synchronized(lock) {
        if (!pathExists(file.baseFile) && !pathExists(File(root, "settings.enc.bak"))) return@synchronized null
        val encoded = file.openRead().use { input ->
            val bytes = ByteArray(MAX_BYTES + 1)
            var count = 0
            while (count < bytes.size) {
                val size = input.read(bytes, count, bytes.size - count)
                if (size < 0) break
                count += size
            }
            require(count <= MAX_BYTES) { "Saved settings are too large. Preserve the app data." }
            String(bytes, 0, count, Charsets.UTF_8)
        }
        val envelope = JSONObject(encoded)
        require(envelope.getInt("version") == 1) { "Unsupported encrypted settings." }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.DECRYPT_MODE, key(create = false), GCMParameterSpec(128, decode(envelope, "iv")))
        cipher.updateAAD(AAD)
        AppSettings.decode(JSONObject(String(cipher.doFinal(decode(envelope, "data")), Charsets.UTF_8)))
    }

    fun save(settings: AppSettings) = synchronized(lock) {
        check(!RasunForegroundService.status.value.active) { "Stop RASUN before changing settings." }
        validateOptions(settings.options(stateDirectory))
        val previous = load()
        if (previous == null || !previous.sameWallet(settings)) {
            check(!hasHistory()) {
                "This history belongs to the saved identity and wallet. Keep their original settings."
            }
        }
        check(root.isDirectory || root.mkdirs()) { "Cannot create the private settings directory." }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, key(create = true))
        cipher.updateAAD(AAD)
        val ciphertext = cipher.doFinal(settings.encode().toString().toByteArray(Charsets.UTF_8))
        val envelope = JSONObject().put("version", 1)
            .put("iv", Base64.encodeToString(cipher.iv, Base64.NO_WRAP))
            .put("data", Base64.encodeToString(ciphertext, Base64.NO_WRAP))
            .toString().toByteArray(Charsets.UTF_8)
        require(envelope.size <= MAX_BYTES) { "Settings are too large." }
        val output = file.startWrite()
        try {
            output.write(envelope)
            file.finishWrite(output)
        } catch (failure: Exception) {
            file.failWrite(output)
            throw failure
        }
    }

    private fun key(create: Boolean): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(alias, null) as? SecretKey)?.let { return it }
        check(create) { "The settings key is unavailable. Preserve the data and recover with your original credentials." }
        return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore").apply {
            init(KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setKeySize(256).setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setRandomizedEncryptionRequired(true).build())
        }.generateKey()
    }

    private fun decode(json: JSONObject, name: String): ByteArray = Base64.decode(json.getString(name), Base64.NO_WRAP)

    private fun pathExists(path: File): Boolean = attributes(path) != null

    private fun attributes(path: File): BasicFileAttributes? = try {
        Files.readAttributes(path.toPath(), BasicFileAttributes::class.java, LinkOption.NOFOLLOW_LINKS)
    } catch (_: NoSuchFileException) {
        null
    }

    companion object {
        private val lock = Any()
        private const val MAX_BYTES = 262144
        private val AAD = "rasun-settings:1".toByteArray(Charsets.UTF_8)
    }
}
