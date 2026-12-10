package io.github.mrbean56.lightcraftsync

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent

/**
 * A reboot: ask the worker to bring sync back. It decides for itself whether the Sync page's
 * "Sync in background" is on (the service is only started when it is).
 */
class BootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != Intent.ACTION_BOOT_COMPLETED) return
        SyncService.createChannel(context)
        // the Sync page's switch, mirrored in prefs so the boot receiver can respect it without
        // opening the library (the worker asks the engine again)
        if (context.getSharedPreferences("library", Context.MODE_PRIVATE).getBoolean("syncBackground", false)) {
            SyncService.start(context)
        }
        SyncWorker.enqueue(context)
    }
}
