package org.rasun.demo

import android.Manifest
import android.app.Activity
import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipDescription
import android.content.ClipboardManager
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.PersistableBundle
import android.text.InputType
import android.text.method.PasswordTransformationMethod
import android.view.View
import android.view.WindowManager
import android.view.inputmethod.EditorInfo
import android.widget.ArrayAdapter
import android.widget.Button
import android.widget.CheckBox
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.Spinner
import android.widget.TextView
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.rasun.android.RasunAndroid
import org.rasun.core.BindingException
import org.rasun.core.IndexerKind
import org.rasun.core.Network
import org.rasun.core.Protocol
import org.rasun.core.generateNostrSecret
import org.rasun.core.inspectIdentity

class MainActivity : Activity() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var observer: Job? = null
    private lateinit var store: SettingsStore
    private lateinit var layout: LinearLayout
    private lateinit var statusText: TextView
    private lateinit var feedback: TextView
    private lateinit var publicDetails: TextView
    private lateinit var network: Spinner
    private lateinit var protocol: Spinner
    private lateinit var kind: Spinner
    private lateinit var save: Button
    private lateinit var start: Button
    private lateinit var initialize: Button
    private lateinit var stop: Button
    private lateinit var generate: Button
    private val fields = linkedMapOf<String, EditText>()
    private val form = mutableListOf<View>()
    private val identityFields = mutableListOf<View>()
    private var busy = true
    private var readable = false
    private var saved: AppSettings? = null
    private var pendingStart: Boolean? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        store = SettingsStore(applicationContext)
        layout = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            val padding = (20 * resources.displayMetrics.density).toInt()
            setPadding(padding, padding, padding, padding)
        }
        label("RASUN", 26f)
        label("Share your wallet's receiving addresses through private Nostr messages. RASUN cannot spend your Bitcoin.")
        statusText = label("Loading saved settings…", 18f)
        feedback = label("")
        publicDetails = label("").apply { setTextIsSelectable(true) }
        button("Copy public request details") { copyPublicDetails() }

        network = choice("Wallet network", listOf("Signet (test Bitcoin)", "Bitcoin"))
        identityFields += network
        identityFields += input("xpub", "Wallet extended public key", "xpub… or tpub…")
        identityFields += input("path", "Path relative to that key", "m/0")
        identityFields += input("secret", "Nostr secret (hex or nsec)", "Import your original secret or generate one", secret = true)
        val reveal = CheckBox(this).apply {
            text = "Show Nostr secret for backup"
            isSaveEnabled = false
            setOnCheckedChangeListener { _, checked ->
                fields.getValue("secret").transformationMethod = if (checked) null else PasswordTransformationMethod.getInstance()
            }
        }
        layout.addView(reveal)
        form += reveal
        button("Copy saved Nostr secret for backup") { copySecretForBackup() }
        generate = button("Generate a new Nostr identity") {
            val action = {
                try {
                    fields.getValue("secret").setText(generateNostrSecret())
                    feedback.text = "Back up this secret outside the phone before using it. It is required for recovery. Save settings to see your public identity."
                } catch (_: LinkageError) {
                    readable = false
                    feedback.text = "Install matching native bindings before generating an identity."
                    updateControls()
                } catch (_: Exception) {
                    feedback.text = "A new identity could not be generated. Your saved identity has not been changed."
                }
            }
            if (fields.getValue("secret").text.isNotBlank()) {
                AlertDialog.Builder(this).setTitle("Replace this identity?")
                    .setMessage("Keep the original identity for an existing receiving branch. Only replace it for a new branch; the old secret is needed for recovery.")
                    .setNegativeButton("Cancel", null).setPositiveButton("Generate") { _, _ -> action() }.show()
            } else action()
        }
        form += generate
        identityFields += generate
        label("Use a dedicated receiving branch and one active RASUN device. Back up the Nostr secret, xpub, path and relay settings separately. Clearing app data removes local history.")
        form += input("response", "Response relays", "One wss:// relay per line", multiline = true)
        form += input("recovery", "Recovery relays", "Use the original relays when recovering", multiline = true)

        val advanced = LinearLayout(this).apply { orientation = LinearLayout.VERTICAL; visibility = View.GONE }
        val parent = layout
        button("Advanced settings") { advanced.visibility = if (advanced.visibility == View.VISIBLE) View.GONE else View.VISIBLE }
        layout.addView(advanced)
        layout = advanced
        form += input("indexer", "Address lookup URL (blank uses the network default)", "https://…")
        kind = choice("Lookup API", listOf("Esplora address", "Esplora transaction list"))
        form += kind
        form += input("proxy", "SOCKS proxy (optional IP:port)", "127.0.0.1:9050")
        form += input("password", "Request password (optional)", "", secret = true)
        form += input("pow", "Minimum request proof of work", "0", numeric = true)
        form += input("delayMin", "Minimum reply delay (milliseconds)", "1500", numeric = true)
        form += input("delayMax", "Maximum reply delay (milliseconds)", "4500", numeric = true)
        protocol = choice("Recovery message privacy", listOf("NIP-17", "NIP-04 (legacy)"))
        form += protocol
        layout = parent
        save = button("Save settings") { saveSettings(startAfter = null) }
        start = button("Start / recover") { saveSettings(startAfter = false) }
        initialize = button("Initialize a new receiving branch") {
            AlertDialog.Builder(this).setTitle("Is this a genuinely new branch?")
                .setMessage("Initialize only if this receiving branch has never been used by RASUN. For an existing branch, keep its original identity and choose Start / recover. On-chain scans cannot recover unpaid assignments.")
                .setNegativeButton("Cancel", null)
                .setPositiveButton("Initialize new branch") { _, _ -> saveSettings(startAfter = true) }.show()
        }
        stop = button("Stop responder") {
            startService(Intent(this, RasunForegroundService::class.java).setAction(RasunForegroundService.ACTION_STOP))
        }
        setContentView(ScrollView(this).apply { fitsSystemWindows = true; addView(layout) })
        updateControls()

        val draft = lastNonConfigurationInstance as? Draft
        pendingStart = draft?.pendingStart
        scope.launch {
            try {
                RasunAndroid.initialize(applicationContext)
                saved = withContext(Dispatchers.IO) { store.load() }
                readable = true
                fill(saved ?: AppSettings("", ""))
                if (draft != null) {
                    draft.values.forEach { (name, value) -> fields[name]?.setText(value) }
                    network.setSelection(draft.network)
                    protocol.setSelection(draft.protocol)
                    kind.setSelection(draft.kind)
                }
                showPublicDetails()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: LinkageError) {
                readable = false
                feedback.text = "The native library does not match this app. Install a matching build; saved data is preserved."
            } catch (_: Exception) {
                readable = false
                feedback.text = "Saved settings could not be read. Preserve app data and your original credentials; settings have not been replaced."
            } finally {
                busy = false
                updateControls()
            }
        }
    }

    private fun label(value: String, size: Float = 16f): TextView = TextView(this).also {
        it.text = value
        it.textSize = size
        layout.addView(it)
    }

    private fun input(name: String, title: String, hint: String, secret: Boolean = false, multiline: Boolean = false, numeric: Boolean = false): EditText {
        val caption = label(title)
        return EditText(this).also {
            it.id = View.generateViewId()
            caption.labelFor = it.id
            it.hint = hint
            it.isSaveEnabled = false // Secrets and wallet details must never enter an Android saved-state bundle.
            it.inputType = when {
                secret -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_VARIATION_PASSWORD
                numeric -> InputType.TYPE_CLASS_NUMBER
                multiline -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_MULTI_LINE or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
                else -> InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
            }
            it.setSingleLine(!multiline)
            if (secret) it.imeOptions = it.imeOptions or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
            fields[name] = it
            layout.addView(it)
        }
    }

    private fun choice(title: String, values: List<String>): Spinner {
        val caption = label(title)
        return Spinner(this).also {
            it.id = View.generateViewId()
            caption.labelFor = it.id
            it.adapter = ArrayAdapter(this, android.R.layout.simple_spinner_dropdown_item, values)
            it.isSaveEnabled = false
            layout.addView(it)
        }
    }

    private fun button(title: String, action: () -> Unit): Button = Button(this).also {
        it.text = title
        it.setOnClickListener { action() }
        layout.addView(it)
    }

    private fun fill(settings: AppSettings) {
        fields.getValue("secret").setText(settings.nostrSecret)
        fields.getValue("xpub").setText(settings.xpub)
        fields.getValue("path").setText(settings.derivationPath)
        fields.getValue("response").setText(settings.responseRelays.joinToString("\n"))
        fields.getValue("recovery").setText(settings.recoveryRelays.joinToString("\n"))
        fields.getValue("indexer").setText(settings.indexerUrl)
        fields.getValue("proxy").setText(settings.proxyAddress)
        fields.getValue("password").setText(settings.requestPassword)
        fields.getValue("pow").setText(settings.minRequestPow.toString())
        fields.getValue("delayMin").setText(settings.delayMinMs.toString())
        fields.getValue("delayMax").setText(settings.delayMaxMs.toString())
        network.setSelection(if (settings.network == Network.SIGNET) 0 else 1)
        protocol.setSelection(if (settings.protocol == Protocol.NIP17) 0 else 1)
        kind.setSelection(if (settings.indexerKind == IndexerKind.ESPLORA_ADDRESS) 0 else 1)
    }

    private fun readForm(): AppSettings {
        fun text(name: String) = fields.getValue(name).text.toString().trim()
        fun number(name: String): Long = text(name).toLongOrNull()
            ?: throw IllegalArgumentException("Proof of work and delays must be whole numbers.")
        fun relays(name: String) = text(name).split(Regex("\\s+")).filter { it.isNotEmpty() }.distinct()
        val pow = number("pow")
        require(pow in 0..255) { "Proof of work must be between 0 and 255." }
        return AppSettings(
            nostrSecret = text("secret"), xpub = text("xpub"), derivationPath = text("path"),
            network = if (network.selectedItemPosition == 0) Network.SIGNET else Network.BITCOIN,
            responseRelays = relays("response"), recoveryRelays = relays("recovery"),
            indexerUrl = text("indexer"), proxyAddress = text("proxy"),
            requestPassword = fields.getValue("password").text.toString(), minRequestPow = pow.toInt(),
            delayMinMs = number("delayMin"), delayMaxMs = number("delayMax"),
            protocol = if (protocol.selectedItemPosition == 0) Protocol.NIP17 else Protocol.NIP04,
            indexerKind = if (kind.selectedItemPosition == 0) IndexerKind.ESPLORA_ADDRESS else IndexerKind.ESPLORA_ADDRESS_TXS,
        )
    }

    private fun saveSettings(startAfter: Boolean?) {
        if (busy || !readable || RasunForegroundService.status.value.active) return
        val settings = try { readForm() } catch (error: IllegalArgumentException) {
            feedback.text = error.message
            return
        }
        busy = true
        updateControls()
        scope.launch {
            try {
                withContext(Dispatchers.IO) { store.save(settings) }
                saved = settings
                showPublicDetails()
                feedback.text = "Settings saved privately on this device. Keep a separate backup of your identity and wallet configuration."
                if (startAfter != null) requestStart(startAfter)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: BindingException) {
                feedback.text = RasunForegroundService.bindingMessage(error)
            } catch (_: LinkageError) {
                readable = false
                feedback.text = "The native library does not match this app. Install a matching build; saved data is preserved."
            } catch (error: IllegalArgumentException) {
                feedback.text = error.message
            } catch (error: IllegalStateException) {
                feedback.text = error.message
            } catch (_: Exception) {
                feedback.text = "Settings could not be saved. Existing settings and history are preserved."
            } finally {
                busy = false
                updateControls()
            }
        }
    }

    private fun requestStart(initialize: Boolean) {
        if (Build.VERSION.SDK_INT >= 33 && checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            pendingStart = initialize
            requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 1)
            return
        }
        pendingStart = null
        try {
            startForegroundService(Intent(this, RasunForegroundService::class.java).apply {
                action = RasunForegroundService.ACTION_START
                putExtra(RasunForegroundService.EXTRA_INITIALIZE, initialize)
            })
        } catch (_: Exception) {
            feedback.text = "Android could not start the responder. Keep the app open and try again."
        }
    }

    override fun onRequestPermissionsResult(requestCode: Int, permissions: Array<out String>, grantResults: IntArray) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults)
        val requested = pendingStart
        pendingStart = null
        if (requestCode == 1 && requested != null) {
            if (grantResults.firstOrNull() == PackageManager.PERMISSION_GRANTED) requestStart(requested)
            else feedback.text = "Allow notifications so the running responder stays visible and can be stopped."
        }
    }

    private fun showPublicDetails() {
        val settings = saved ?: return
        val identity = inspectIdentity(settings.nostrSecret)
        publicDetails.text = "Your public Nostr identity\n${identity.npub}\n${identity.publicKey}\n${settings.network}"
    }

    private fun copySecretForBackup() {
        val settings = saved ?: run { feedback.text = "Save your identity before backing it up."; return }
        AlertDialog.Builder(this).setTitle("Copy your private Nostr secret?")
            .setMessage("Anyone with this secret can use your Nostr identity and read its recovery records. Put it in a protected backup outside this phone. Never share it with requesters.")
            .setNegativeButton("Cancel", null).setPositiveButton("Copy for backup") { _, _ ->
                try {
                    val clip = ClipData.newPlainText("RASUN private identity backup", settings.nostrSecret)
                    if (Build.VERSION.SDK_INT >= 33) {
                        clip.description.extras = PersistableBundle().apply { putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true) }
                    }
                    getSystemService(ClipboardManager::class.java).setPrimaryClip(clip)
                    feedback.text = "Private secret copied for your backup. Keep the wallet key, path, network and relay settings too."
                } catch (_: Exception) {
                    feedback.text = "The clipboard is unavailable. Use Show Nostr secret to make a protected backup."
                }
            }.show()
    }

    private fun copyPublicDetails() {
        val settings = saved ?: run { feedback.text = "Save valid settings first."; return }
        try {
            val identity = inspectIdentity(settings.nostrSecret)
            val request = if (settings.requestPassword.isEmpty()) "AddrReq" else "AddrReq followed by the password (ask me for it)"
            val details = "RASUN: ${identity.npub}\nNetwork: ${settings.network}\nResponse relays: ${settings.responseRelays.joinToString(" ")}\nRequest: $request\nMinimum proof of work: ${settings.minRequestPow}"
            getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("RASUN public request details", details))
            feedback.text = "Public details copied. Your secret and password were not included."
        } catch (_: Exception) {
            feedback.text = "Public details are unavailable. Check your saved identity."
        } catch (_: LinkageError) {
            feedback.text = "Public details need a matching native library. Your saved identity is preserved."
        }
    }

    private fun updateControls() {
        if (!::save.isInitialized) return
        val active = RasunForegroundService.status.value.active
        val editable = !busy && readable && !active
        val history = try {
            store.hasHistory()
        } catch (_: Exception) {
            feedback.text = "Address history cannot be inspected. Keep the original identity and preserve app data."
            true
        }
        if (readable && history && feedback.text.isEmpty()) {
            feedback.text = "Wallet identity is locked to the saved history. Connection and privacy settings can be changed while stopped."
        }
        form.forEach { it.isEnabled = editable }
        identityFields.forEach { it.isEnabled = editable && !history }
        save.isEnabled = editable
        start.isEnabled = editable
        initialize.isEnabled = editable && !history
        stop.isEnabled = active
    }

    override fun onStart() {
        super.onStart()
        observer = scope.launch {
            RasunForegroundService.status.collect { current ->
                val counts = current.snapshot?.let { "\nPending requests: ${it.pendingRequests} · Replies: ${it.pendingReplies}\nConnected relays: ${it.connectedResponseRelays}" } ?: ""
                statusText.text = current.message + counts
                updateControls()
            }
        }
    }

    override fun onStop() {
        observer?.cancel()
        super.onStop()
    }

    @Deprecated("Activity retains this draft in memory only; secrets are excluded from saved-state bundles.")
    override fun onRetainNonConfigurationInstance(): Any? = if (!readable) null else Draft(
        fields.mapValues { it.value.text.toString() }, network.selectedItemPosition,
        protocol.selectedItemPosition, kind.selectedItemPosition, pendingStart,
    )

    private data class Draft(val values: Map<String, String>, val network: Int, val protocol: Int, val kind: Int, val pendingStart: Boolean?) {
        override fun toString() = "Draft(redacted)"
    }

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }
}
