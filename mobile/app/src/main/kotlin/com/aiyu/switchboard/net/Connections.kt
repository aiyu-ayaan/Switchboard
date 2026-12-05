package com.aiyu.switchboard.net

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.os.Build
import android.provider.Settings
import com.aiyu.switchboard.data.PairSecret
import com.aiyu.switchboard.data.PairTarget
import com.aiyu.switchboard.data.SavedHost
import com.aiyu.switchboard.data.Vault
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.serialization.json.Json
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import okhttp3.Request

sealed interface PairState {
    data object Connecting : PairState
    data class Done(val host: SavedHost) : PairState
    data class Failed(val message: String) : PairState
}

/**
 * Every paired desktop stays connected while the app is in the foreground, so
 * switching between them is instant. Pairing hands its live connection over
 * once the desktop has accepted.
 */
class Connections(context: Context, val vault: Vault) {
    private val appContext = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    val discovery = Discovery(context)
    val transfers = Transfers(context.applicationContext, scope, vault)
    private val conns = mutableMapOf<String, HostConnection>()
    private val _live = MutableStateFlow<Map<String, HostConnection>>(emptyMap())
    val live: StateFlow<Map<String, HostConnection>> = _live.asStateFlow()
    private var running = false

    val deviceName: String = Settings.Global.getString(context.contentResolver, "device_name")?.takeIf { it.isNotBlank() }
        ?: "${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}"

    init {
        // Wi-Fi coming back (after sleep, or another network): do not wait out the backoff.
        context.getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(
            object : ConnectivityManager.NetworkCallback() {
                override fun onAvailable(network: Network) = refresh()
            },
        )
        // A desktop seen at a new address: remember it and retry right away.
        scope.launch {
            discovery.found.collect { found ->
                for ((id, t) in found) {
                    val saved = vault.data.value.hosts.find { it.id == id } ?: continue
                    if (saved.pk != t.pk) continue
                    val addrs = (t.addrs + saved.addrs).distinct().take(6)
                    if (addrs != saved.addrs || t.port != saved.port) {
                        vault.update { d -> d.copy(hosts = d.hosts.map { if (it.id == id) it.copy(addrs = addrs, port = t.port) else it }) }
                        conns[id]?.let { c ->
                            c.updateAddresses(addrs + saved.remoteAddrs, t.port)
                            if (c.link.value !is Link.Online) c.retry()
                        }
                    }
                }
            }
        }
    }

    private fun connectionFor(h: SavedHost): HostConnection = conns.getOrPut(h.id) {
        HostConnection(
            PairTarget(h.id, h.name, h.pk, h.addrs + h.remoteAddrs, h.port),
            vault.data.value.identity,
            deviceName,
            scope,
            onWelcome = { name, os, macs -> rename(h.id, name, os, macs) },
            onOffer = { offered(h.id, it) },
        )
    }

    /** A computer offered a file: take it if the user said to, otherwise ask with a notification. */
    private fun offered(hostId: String, offer: Event.FileOffer) {
        val conn = conns[hostId] ?: return
        if (vault.data.value.autoAccept) {
            transfers.download(conn, hostId, offer)
        } else {
            val name = vault.data.value.hosts.find { it.id == hostId }?.name ?: conn.target.name
            OfferNotifier.post(appContext, hostId, name, offer)
        }
    }

    private fun publish() {
        _live.value = conns.toMap()
    }

    @Synchronized
    fun start() {
        running = true
        vault.data.value.hosts.forEach { connectionFor(it).start() }
        publish()
        discovery.start()
    }

    /** The app is on screen again. */
    fun resume() {
        refresh()
        start()
    }

    /**
     * Brings running links up to date: one that is down reconnects now, and one
     * that claims to be up has to answer, because a socket can die unnoticed
     * while the phone sleeps.
     */
    @Synchronized
    private fun refresh() {
        if (!running) return
        conns.values.forEach { c ->
            when (c.link.value) {
                is Link.Online -> scope.launch { if (!c.send(Cmd.ping()).ok) c.retry() }
                is Link.Refused -> {}
                else -> c.retry()
            }
        }
    }

    @Synchronized
    fun stop() {
        running = false
        conns.values.forEach { it.stop() }
        discovery.stop()
    }

    private fun rename(id: String, name: String, os: String, macs: List<String>) {
        vault.update { d ->
            d.copy(hosts = d.hosts.map {
                if (it.id == id && (it.name != name || it.os != os || (macs.isNotEmpty() && it.macs != macs))) it.copy(name = name, os = os, macs = macs.ifEmpty { it.macs }) else it
            })
        }
    }

    /** Saves addresses added by hand (VPN name, forwarded port) and reconnects with them. */
    fun setRemoteAddrs(id: String, addrs: List<String>) {
        val clean = addrs.map { it.trim() }.filter { validRemoteAddr(it) }.distinct().take(5)
        vault.update { d -> d.copy(hosts = d.hosts.map { if (it.id == id) it.copy(remoteAddrs = clean) else it }) }
        val h = vault.data.value.hosts.find { it.id == id } ?: return
        conns[id]?.let { c ->
            c.updateAddresses(h.addrs + clean, h.port)
            if (c.link.value !is Link.Online) c.retry()
        }
    }

    fun select(id: String) = vault.update { it.copy(selected = id) }

    /** Forget locally and, if connected, tell the desktop to forget us too. */
    suspend fun forget(id: String) {
        conns[id]?.let { c ->
            if (c.link.value is Link.Online) c.send(Cmd.unpair())
            c.stop()
        }
        synchronized(this) { conns.remove(id) }
        publish()
        vault.update { d ->
            val hosts = d.hosts.filterNot { it.id == id }
            d.copy(hosts = hosts, selected = if (d.selected == id) hosts.firstOrNull()?.id else d.selected)
        }
    }

    /** Pairs and, on success, keeps the connection as a saved host. */
    fun pair(target: PairTarget, secret: PairSecret): StateFlow<PairState> {
        val out = MutableStateFlow<PairState>(PairState.Connecting)
        lateinit var conn: HostConnection
        conn = HostConnection(
            target,
            vault.data.value.identity,
            deviceName,
            scope,
            pairing = secret,
            onWelcome = { name, os, macs ->
                if (out.value is PairState.Done) return@HostConnection rename(target.id, name, os, macs)
                val host = SavedHost(target.id, name, target.pk, target.addrs, target.port, os, macs)
                vault.update { d -> d.copy(hosts = d.hosts.filterNot { it.id == host.id } + host, selected = host.id) }
                synchronized(this) {
                    conns.remove(host.id)?.takeIf { it !== conn }?.stop()
                    conns[host.id] = conn
                }
                publish()
                out.value = PairState.Done(host)
            },
            onOffer = { offered(target.id, it) },
        )
        scope.launch {
            conn.start()
            val end = conn.link.first { it is Link.Refused || it is Link.Online || (it is Link.Offline && it.reason.startsWith("Can't reach")) }
            when (end) {
                is Link.Refused -> out.value = PairState.Failed(end.reason)
                is Link.Offline -> {
                    conn.stop()
                    out.value = PairState.Failed(
                        if (target.addrs.isEmpty()) "No address for ${target.name}"
                        else "Couldn't pair with ${target.name}. Check the code, and that both are on the same network.",
                    )
                }
                else -> {}
            }
        }
        return out
    }

    /** Asks a typed address who it is, for code pairing without discovery. */
    suspend fun probe(address: String, defaultPort: Int): PairTarget? = withContext(Dispatchers.IO) {
        val (host, port) = splitAddr(address, defaultPort)
        runCatching {
            sharedHttp.newCall(Request.Builder().url("https://$host:$port/info").build()).execute().use { r ->
                val o = Json.parseToJsonElement(r.body!!.string()).jsonObject
                PairTarget(o["id"]!!.jsonPrimitive.content, o["name"]!!.jsonPrimitive.content, o["pk"]!!.jsonPrimitive.content, listOf(host), port)
            }
        }.getOrNull()
    }

}
