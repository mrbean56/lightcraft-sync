// What iOS lets a sideloaded app do in the background while its sync is a long-lived WebSocket.
//
// It cannot keep the socket open: iOS suspends the process seconds after it leaves the screen, and
// there is no foreground service (Android's SyncService has no iOS counterpart). URLSession
// background transfers do not help either: the hub's file transfer runs over the sync WebSocket,
// not HTTP.
//
// What is left is a best-effort catch-up: a BGProcessingTask (network required) asks the sync
// thread to connect, waits up to ~25 s for the hub's records to be applied and this device's
// pending records to be acknowledged, then stops it again. iOS decides when it runs (typically
// minutes to hours later, and not while Low Power Mode is on), so anything arriving is applied when
// the person next opens the app. Imported photos are uploaded at the next open for the same reason.

import BackgroundTasks

enum BackgroundSync {
    static let refreshIdentifier = "io.github.mrbean56.lightcraftsync.refresh"
    static let processingIdentifier = "io.github.mrbean56.lightcraftsync.process"

    /// The catch-up; set once at launch. Returns whether it finished (not whether iOS gave it long enough).
    static var handler: (() async -> Bool)?

    private final class Expiry: @unchecked Sendable {
        var expired = false
    }

    /// Must run before the app finishes launching (App.init).
    static func register() {
        BGTaskScheduler.shared.register(forTaskWithIdentifier: refreshIdentifier, using: nil) { task in
            guard let task = task as? BGAppRefreshTask else {
                task.setTaskCompleted(success: false)
                return
            }
            run(task)
        }
        BGTaskScheduler.shared.register(forTaskWithIdentifier: processingIdentifier, using: nil) { task in
            guard let task = task as? BGProcessingTask else {
                task.setTaskCompleted(success: false)
                return
            }
            run(task)
        }
    }

    /// Ask for a catch-up soon (called when the app goes to the background). iOS may never run it.
    static func schedule() {
        let refresh = BGAppRefreshTaskRequest(identifier: refreshIdentifier)
        refresh.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
        try? BGTaskScheduler.shared.submit(refresh)

        let processing = BGProcessingTaskRequest(identifier: processingIdentifier)
        processing.requiresNetworkConnectivity = true
        processing.requiresExternalPower = false
        processing.earliestBeginDate = Date(timeIntervalSinceNow: 15 * 60)
        try? BGTaskScheduler.shared.submit(processing)
    }

    private static func run(_ task: BGTask) {
        let expiry = Expiry()
        task.expirationHandler = { expiry.expired = true }
        Task {
            let finished = await handler?() ?? false
            task.setTaskCompleted(success: finished && !expiry.expired)
        }
    }
}
