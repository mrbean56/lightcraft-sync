package io.github.mrbean56.lightcraftsync

import io.github.mrbean56.lightcraftsync.engine.Engine
import android.app.Application
import android.content.ComponentCallbacks2
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.launch

class LightcraftApplication : Application() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    /**
     * The engine, opened once per process on a background thread: the library stays locked while
     * it is open, so activities come and go but share this one.
     */
    val engine: Deferred<Result<Engine>> by lazy { scope.async { runCatching { Engine.open(this@LightcraftApplication) } } }

    private var connectivity: ConnectivityManager? = null

    /** This is a debug build (the metered override only exists there). */
    private val debuggable by lazy {
        applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE != 0
    }

    /**
     * The main window is on screen (MainActivity started and not stopped). The 15-minute worker
     * runs in this same process and must not tell sync the app is in the background while it is.
     */
    @Volatile
    var onScreen = false

    /** Whether the current network is metered (mobile data): what "Wi-Fi only" waits out. */
    fun networkMetered(): Boolean {
        // debug builds: a file in the app's own data stands in for mobile data, so "Wi-Fi only"
        // can be tried on a Wi-Fi phone (adb shell run-as io.github.mrbean56.lightcraftsync.debug touch files/force-metered)
        if (debuggable && java.io.File(filesDir, "force-metered").exists()) return true
        val cm = connectivity ?: getSystemService(ConnectivityManager::class.java)?.also { connectivity = it } ?: return false
        return cm.isActiveNetworkMetered
    }

    override fun onCreate() {
        super.onCreate()
        SyncService.createChannel(this)
        // the sync thread must know when the network changes: "Wi-Fi only", and reconnecting at
        // once instead of waiting out the backoff
        val cm = getSystemService(ConnectivityManager::class.java)
        connectivity = cm
        runCatching {
            cm?.registerDefaultNetworkCallback(
                object : ConnectivityManager.NetworkCallback() {
                    private fun report(online: Boolean) {
                        if (!engine.isCompleted) return
                        val session = engine.getCompleted().getOrNull()?.session ?: return
                        scope.launch {
                            runCatching { session.syncSetUnmetered(!networkMetered()) }
                            if (online) runCatching { session.syncNudge() }
                        }
                    }

                    override fun onAvailable(network: Network) = report(true)
                    override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = report(caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET))
                    override fun onLost(network: Network) = report(false)
                },
            )
        }
        // the 15-minute fallback that restarts sync after Android kills the process
        SyncWorker.enqueue(this)
    }

    // (the RUNNING_ levels: phones before Android 14 also say when memory runs low in the foreground)
    @Suppress("DEPRECATION")
    @OptIn(ExperimentalCoroutinesApi::class)
    override fun onTrimMemory(level: Int) {
        super.onTrimMemory(level)
        val low = level >= ComponentCallbacks2.TRIM_MEMORY_UI_HIDDEN || level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_LOW || level == ComponentCallbacks2.TRIM_MEMORY_RUNNING_CRITICAL
        if (low && engine.isCompleted) {
            engine.getCompleted().getOrNull()?.trimMemory()
        }
    }
}
