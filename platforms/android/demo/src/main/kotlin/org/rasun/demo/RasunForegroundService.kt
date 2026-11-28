package org.rasun.demo

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.rasun.android.RasunAndroid
import org.rasun.android.statusFlow
import org.rasun.android.stopAndClose
import org.rasun.core.Phase
import org.rasun.core.RasunService
import org.rasun.core.ServiceSnapshot
import org.rasun.core.ServiceOptions
import org.rasun.core.startService as startRasunService

internal data class ResponderStatus(
    val active: Boolean = false,
    val message: String = "Stopped. Save your settings, then start or recover your responder.",
    val snapshot: ServiceSnapshot? = null,
)

/** Explicitly user-started responder; the notification always offers a stop action. */
open class RasunForegroundService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val handler = Handler(Looper.getMainLooper())
    private var engine: RasunService? = null
    private var running: Job? = null
    private var stopRequested = false
    private var networkAvailable = false
    private var watchingNetwork = false
    private var latestStartId = 0
    private var notificationText = ""
    private val connectivity by lazy { getSystemService(ConnectivityManager::class.java) }
    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = refreshNetwork()
        override fun onLost(network: Network) = refreshNetwork()
        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) = refreshNetwork()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latestStartId = startId
        if (intent?.action == ACTION_STOP) {
            requestStop()
            if (running == null) stopSelfResult(startId)
            return START_NOT_STICKY
        }
        if (intent?.action != ACTION_START) {
            if (!mutableStatus.value.active) stopSelfResult(startId)
            return START_NOT_STICKY
        }
        if (mutableStatus.value.active) return START_NOT_STICKY
        stopRequested = false
        mutableStatus.value = ResponderStatus(active = true, message = "Starting…")
        try {
            val notification = notification("Starting…")
            if (Build.VERSION.SDK_INT >= 34) {
                startForeground(NOTIFICATION, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE)
            } else {
                startForeground(NOTIFICATION, notification)
            }
            connectivity.registerDefaultNetworkCallback(callback)
            watchingNetwork = true
            refreshNetwork()
        } catch (_: Exception) {
            mutableStatus.value = ResponderStatus(message = "Android could not start the foreground responder. Check notification permissions and try again while the app is open.")
            stopSelfResult(startId)
            return START_NOT_STICKY
        }
        val initialize = intent.getBooleanExtra(EXTRA_INITIALIZE, false)
        running = scope.launch {
            var current: RasunService? = null
            var failure: String? = null
            try {
                RasunAndroid.initialize(applicationContext)
                val options = loadOptions(initialize, networkAvailable)
                if (stopRequested) return@launch
                val started = startRasunService(options)
                current = started
                engine = started
                started.setNetworkAvailable(networkAvailable)
                if (stopRequested) started.requestStop()
                started.statusFlow().collect { snapshot ->
                    val message = phaseMessage(snapshot.phase)
                    mutableStatus.value = ResponderStatus(true, message, snapshot)
                    if (message != notificationText) {
                        notificationText = message
                        getSystemService(NotificationManager::class.java).notify(NOTIFICATION, notification(message))
                    }
                }
                started.waitStopped()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: org.rasun.core.BindingException) {
                failure = bindingMessage(error)
            } catch (_: LinkageError) {
                failure = "The native library could not load. Install a matching build; your saved data is preserved."
            } catch (_: Exception) {
                failure = "Unable to read settings or start RASUN. Preserve app data and check your saved credentials, storage and recovery relays."
            } finally {
                try {
                    current?.stopAndClose()
                } catch (_: Exception) {
                    if (failure == null) failure = "RASUN stopped with an error. Preserve the data and check recovery connectivity."
                }
                engine = null
                stopWatchingNetwork()
                mutableStatus.value = ResponderStatus(message = failure ?: "Stopped. Address history and pending work are retained.")
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelfResult(latestStartId)
            }
        }
        return START_NOT_STICKY
    }

    private fun refreshNetwork() {
        handler.post {
            networkAvailable = hasNetwork()
            engine?.setNetworkAvailable(networkAvailable)
        }
    }

    protected open fun hasNetwork(): Boolean = connectivity.getNetworkCapabilities(connectivity.activeNetwork)
        ?.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) == true

    protected open suspend fun loadOptions(initialize: Boolean, online: Boolean): ServiceOptions {
        val store = SettingsStore(applicationContext)
        val settings = withContext(Dispatchers.IO) { store.load() } ?: error("No saved settings")
        return settings.options(store.stateDirectory, initialize, online)
    }

    private fun requestStop() {
        stopRequested = true
        if (mutableStatus.value.active) mutableStatus.value = mutableStatus.value.copy(message = "Stopping…")
        engine?.requestStop()
    }

    private fun stopWatchingNetwork() {
        if (watchingNetwork) {
            connectivity.unregisterNetworkCallback(callback)
            watchingNetwork = false
        }
    }

    private fun notification(message: String): Notification {
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(NotificationChannel(CHANNEL, "RASUN responder", NotificationManager.IMPORTANCE_LOW))
        val open = PendingIntent.getActivity(this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val stop = PendingIntent.getService(this, 1, Intent(this, javaClass).apply {
            action = ACTION_STOP
        }, PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(this, CHANNEL)
            .setSmallIcon(R.drawable.ic_rasun_foreground)
            .setContentTitle("RASUN")
            .setContentText(message)
            .setContentIntent(open)
            .setVisibility(Notification.VISIBILITY_PRIVATE)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, "Stop", stop).build())
            .build()
    }

    override fun onDestroy() {
        requestStop()
        stopWatchingNetwork()
        scope.cancel()
        super.onDestroy()
    }

    companion object {
        const val ACTION_START = "org.rasun.START"
        const val ACTION_STOP = "org.rasun.STOP"
        const val EXTRA_INITIALIZE = "initialize"
        private const val CHANNEL = "rasun-responder"
        private const val NOTIFICATION = 1
        private val mutableStatus = MutableStateFlow(ResponderStatus())
        internal val status: StateFlow<ResponderStatus> = mutableStatus.asStateFlow()

        private fun phaseMessage(phase: Phase): String = when (phase) {
            Phase.STARTING -> "Starting…"
            Phase.RECOVERING -> "Recovering history and connecting to relays…"
            Phase.READY -> "Ready to share addresses"
            Phase.OFFLINE -> "Offline — saved work will resume when connected"
            Phase.BLOCKED -> "Blocked — preserve state and check your settings and recovery relays"
            Phase.STOPPING -> "Stopping…"
            Phase.STOPPED -> "Finishing shutdown…"
        }

        internal fun bindingMessage(error: org.rasun.core.BindingException): String = when (error) {
            is org.rasun.core.BindingException.InvalidConfiguration -> error.reason
            is org.rasun.core.BindingException.InvalidIdentity -> "Enter a valid, backed-up Nostr secret."
            is org.rasun.core.BindingException.InvalidProxy -> "Use a proxy IP address and port, such as 127.0.0.1:9050."
            else -> "RASUN could not resume. Keep the original identity and wallet, check recovery relays and preserve app data. Only initialize a genuinely new receiving branch."
        }
    }
}
