package io.github.mrbean56.lightcraftsync

import android.content.Context
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import java.util.concurrent.TimeUnit

/**
 * The fallback that brings sync back after Android has killed the process: every 15 minutes, when
 * there is a network, it opens the library, keeps the thread on and starts the foreground service
 * again. It does nothing when the Sync page's "Sync in background" switch is off (or unpaired).
 */
class SyncWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
    override suspend fun doWork(): Result {
        val app = applicationContext as LightcraftApplication
        val engine = app.engine.await().getOrNull() ?: return Result.success()
        val session = engine.session
        if (!runCatching { session.syncPaired() }.getOrDefault(false)) return Result.success()
        val settings = runCatching { session.syncSettings() }.getOrNull() ?: return Result.success()
        if (!settings.background) {
            SyncService.stop(applicationContext)
            return Result.success()
        }
        // on screen, the activity's own state is right and careful: leave it alone
        if (!app.onScreen) runCatching { session.syncSetForeground(false, false) }
        runCatching { session.syncSetUnmetered(!app.networkMetered()) }
        runCatching { session.syncStart("", "previews") }
        SyncService.start(applicationContext)
        return Result.success()
    }

    companion object {
        private const val NAME = "lightcraft-sync"

        fun enqueue(context: Context) {
            val request = PeriodicWorkRequestBuilder<SyncWorker>(15, TimeUnit.MINUTES)
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .build()
            runCatching {
                WorkManager.getInstance(context).enqueueUniquePeriodicWork(NAME, ExistingPeriodicWorkPolicy.KEEP, request)
            }
        }
    }
}
