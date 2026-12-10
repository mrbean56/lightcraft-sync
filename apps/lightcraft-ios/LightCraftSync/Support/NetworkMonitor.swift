// "Wi-Fi only" needs to know what the current network is, and the sync thread wants a nudge when
// it comes back (instead of waiting out its reconnect backoff).

import Foundation
import Network

final class NetworkMonitor {
    private let monitor = NWPathMonitor()
    private let queue = DispatchQueue(label: "io.github.mrbean56.lightcraftsync.network")

    /// Watch the path; `onChange` runs on the main thread with (online, unmetered).
    func start(_ onChange: @escaping (Bool, Bool) -> Void) {
        monitor.pathUpdateHandler = { path in
            let online = path.status == .satisfied
            // isExpensive is true on cellular and on a personal hotspot: what "Wi-Fi only" waits out
            let unmetered = !path.isExpensive
            DispatchQueue.main.async { onChange(online, unmetered) }
        }
        monitor.start(queue: queue)
    }

    deinit {
        monitor.cancel()
    }
}
