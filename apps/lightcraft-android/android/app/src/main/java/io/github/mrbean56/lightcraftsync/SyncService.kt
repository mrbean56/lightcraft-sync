package io.github.mrbean56.lightcraftsync

import io.github.mrbean56.lightcraftsync.ui.bytesText
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

/**
 * Keeps the process (and so the engine's sync thread) alive while LightCraft is in the background,
 * with the low-priority notification Android asks for. It does not do the syncing itself: the
 * thread runs in the engine, which lives as long as this process does.
 */
class SyncService : Service() {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createChannel(this)
        startForeground(ID, notification("Syncing"))
        scope.launch {
            val app = application as LightcraftApplication
            while (isActive) {
                val text = runCatching {
                    val e = app.engine.await().getOrNull() ?: return@runCatching "Opening the library…"
                    val status = e.session.syncStatus()
                    val settings = e.session.syncSettings()
                    when {
                        !status.paired -> "Not paired"
                        // the dialog waits for the app; off screen, this is how the person hears it
                        settings.pinPrompt != null ->
                            "Download ${settings.pinPrompt!!.photos} photo(s) (${bytesText(settings.pinPrompt!!.bytes)}) on mobile data? Open LightCraft."
                        settings.toUpload > 0u && status.connected -> "Uploading ${settings.toUpload} file(s)"
                        status.connected -> "Synced"
                        status.offlineSecs != null -> "Offline"
                        else -> "Connecting…"
                    }
                }.getOrDefault("Syncing")
                // a notification the person switched off is not an error: the service still runs
                runCatching { NotificationManagerCompat.from(this@SyncService).notify(ID, notification(text)) }
                delay(5_000)
            }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int = START_STICKY

    override fun onDestroy() {
        scope.cancel()
        super.onDestroy()
    }

    private fun notification(text: String): Notification {
        val open = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return NotificationCompat.Builder(this, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_notify_sync)
            .setContentTitle("LightCraft sync")
            .setContentText(text)
            .setContentIntent(open)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    companion object {
        private const val ID = 1
        const val CHANNEL = "sync"

        fun createChannel(context: Context) {
            val manager = context.getSystemService(NotificationManager::class.java) ?: return
            if (manager.getNotificationChannel(CHANNEL) != null) return
            manager.createNotificationChannel(
                NotificationChannel(CHANNEL, "Sync", NotificationManager.IMPORTANCE_LOW).apply {
                    description = "LightCraft keeps the library in sync in the background"
                    setShowBadge(false)
                },
            )
        }

        fun start(context: Context) {
            createChannel(context)
            runCatching { ContextCompat.startForegroundService(context, Intent(context, SyncService::class.java)) }
        }

        fun stop(context: Context) {
            runCatching { context.stopService(Intent(context, SyncService::class.java)) }
        }
    }
}
