// The engine, as the app uses it: one MobileSession (the same UniFFI crate the Android app loads)
// and one serial queue for every call. Every method of MobileSession blocks, so nothing here may
// run on the main thread; SwiftUI awaits these helpers instead.

import Foundation

/// The library folder, in Application Support (backed up, not visible in Files).
let libraryFolderName = "LightCraft Library"

final class EngineCore: @unchecked Sendable {
    let session: MobileSession
    let libraryDir: URL
    /// Why the library on disk could not be opened, when the in-memory demo library stands in.
    let problem: String?

    /// Commands, renders and imports run one at a time, in the order the UI issued them (as the
    /// Android app's serial command dispatcher does). A second queue would let two renders of
    /// the same photo race for the engine's caches, which MobileSession does not allow.
    private let queue = DispatchQueue(label: "io.github.mrbean56.lightcraftsync.engine", qos: .userInitiated)

    private init(session: MobileSession, libraryDir: URL, problem: String?) {
        self.session = session
        self.libraryDir = libraryDir
        self.problem = problem
    }

    /// Open the library in Application Support, creating it (with the procedural demo photos) the
    /// first time. A library that cannot be opened falls back to the in-memory demo, as on Android.
    static func open() async -> EngineCore {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                initLogging()
                let fm = FileManager.default
                let base = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
                let library = base.appendingPathComponent(libraryFolderName, isDirectory: true)
                try? fm.createDirectory(at: base, withIntermediateDirectories: true)
                do {
                    let session = try MobileSession.open(dir: library.path, seedDemo: true)
                    // the engine's default budget is a quarter of RAM (at most 1.5 GB); a phone
                    // should not hand the Rust caches more than this
                    _ = session.setMemoryBudget(megabytes: 512)
                    continuation.resume(returning: EngineCore(session: session, libraryDir: library, problem: nil))
                } catch {
                    continuation.resume(returning: EngineCore(session: MobileSession.demo(), libraryDir: library, problem: error.localizedDescription))
                }
            }
        }
    }

    /// Run a throwing engine call on the engine queue.
    func run<T>(_ body: @escaping @Sendable (MobileSession) throws -> T) async throws -> T {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<T, Error>) in
            queue.async {
                do {
                    continuation.resume(returning: try body(self.session))
                } catch {
                    continuation.resume(throwing: error)
                }
            }
        }
    }

    /// Run a non-throwing engine call on the engine queue.
    func query<T>(_ body: @escaping @Sendable (MobileSession) -> T) async -> T {
        await withCheckedContinuation { (continuation: CheckedContinuation<T, Never>) in
            queue.async {
                continuation.resume(returning: body(self.session))
            }
        }
    }

    /// Run a call whose result nobody waits for (sync pokes, releasing the editor's caches).
    func perform(_ body: @escaping @Sendable (MobileSession) -> Void) {
        queue.async {
            body(self.session)
        }
    }
}
