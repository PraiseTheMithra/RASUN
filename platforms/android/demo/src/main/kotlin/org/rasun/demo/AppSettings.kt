package org.rasun.demo

import org.json.JSONObject
import org.rasun.core.IndexerKind
import org.rasun.core.Network
import org.rasun.core.Protocol
import org.rasun.core.ServiceMode
import org.rasun.core.ServiceOptions
import org.rasun.core.inspectIdentity
import java.io.File

internal data class AppSettings(
    val nostrSecret: String,
    val xpub: String,
    val network: Network = Network.SIGNET,
    val derivationPath: String = "m/0",
    val responseRelays: List<String> = DEFAULT_RELAYS,
    val recoveryRelays: List<String> = DEFAULT_RELAYS,
    val indexerUrl: String = "",
    val proxyAddress: String = "",
    val requestPassword: String = "",
    val minRequestPow: Int = 0,
    val delayMinMs: Long = 1500,
    val delayMaxMs: Long = 4500,
    val protocol: Protocol = Protocol.NIP17,
    val indexerKind: IndexerKind = IndexerKind.ESPLORA_ADDRESS,
) {
    override fun toString() = "AppSettings(network=$network, credentials=redacted)"

    fun sameWallet(other: AppSettings): Boolean =
        xpub == other.xpub && network == other.network && derivationPath == other.derivationPath &&
            inspectIdentity(nostrSecret).publicKey == inspectIdentity(other.nostrSecret).publicKey

    fun options(directory: File, initialize: Boolean = false, online: Boolean = false): ServiceOptions {
        require(minRequestPow in 0..255) { "Proof of work must be between 0 and 255." }
        require(delayMinMs in 0..60000 && delayMaxMs in delayMinMs..60000) {
            "Reply delays must be ordered and between 0 and 60000 milliseconds."
        }
        return ServiceOptions(
            mode = ServiceMode.PRODUCTION,
            nostrSecret = nostrSecret,
            xpub = xpub,
            derivationPath = derivationPath,
            network = network,
            stateDirectory = directory.absolutePath,
            responseRelays = responseRelays,
            recoveryRelays = recoveryRelays,
            proxyAddress = proxyAddress.ifBlank { null },
            indexerKind = indexerKind,
            indexerBaseUrl = indexerUrl.ifBlank { null },
            initialize = initialize,
            migrateState = false,
            outboundProtocol = protocol,
            minRequestPow = minRequestPow.toUByte(),
            requestPassword = requestPassword,
            responseDelayMinMs = delayMinMs.toULong(),
            responseDelayMaxMs = delayMaxMs.toULong(),
            addressCacheTtlSecs = 300uL,
            processedEventCacheTtlSecs = 604800uL,
            processedEventCacheLimit = 2048u,
            networkAvailable = online,
        )
    }

    fun encode(): JSONObject = JSONObject().apply {
        put("version", 1)
        put("secret", nostrSecret)
        put("xpub", xpub)
        put("network", network.name)
        put("path", derivationPath)
        put("responseRelays", org.json.JSONArray(responseRelays))
        put("recoveryRelays", org.json.JSONArray(recoveryRelays))
        put("indexer", indexerUrl)
        put("proxy", proxyAddress)
        put("password", requestPassword)
        put("pow", minRequestPow)
        put("delayMin", delayMinMs)
        put("delayMax", delayMaxMs)
        put("protocol", protocol.name)
        put("indexerKind", indexerKind.name)
    }

    companion object {
        val DEFAULT_RELAYS = listOf("wss://relay.damus.io", "wss://relay.snort.social")
        fun decode(json: JSONObject): AppSettings {
            require(json.getInt("version") == 1) { "Unsupported saved settings. Preserve the app data." }
            fun relays(name: String): List<String> = json.getJSONArray(name).let { array ->
                List(array.length()) { array.getString(it) }
            }
            return AppSettings(
                nostrSecret = json.getString("secret"), xpub = json.getString("xpub"),
                network = Network.valueOf(json.getString("network")), derivationPath = json.getString("path"),
                responseRelays = relays("responseRelays"), recoveryRelays = relays("recoveryRelays"),
                indexerUrl = json.getString("indexer"), proxyAddress = json.getString("proxy"),
                requestPassword = json.getString("password"), minRequestPow = json.getInt("pow"),
                delayMinMs = json.getLong("delayMin"), delayMaxMs = json.getLong("delayMax"),
                protocol = Protocol.valueOf(json.getString("protocol")),
                indexerKind = IndexerKind.valueOf(json.getString("indexerKind")),
            )
        }
    }
}
