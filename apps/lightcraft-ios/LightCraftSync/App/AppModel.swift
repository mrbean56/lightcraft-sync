// The app's state: one engine, the grid's photos, the open editor and the Sync page's snapshot.
// Everything that talks to the engine goes through EngineCore, so no engine call ever lands on
// the main thread.

import Foundation
import PhotosUI
import SwiftUI
import UIKit
import UniformTypeIdentifiers

@MainActor
final class AppModel: ObservableObject {
    /// One process, one engine: the library stays locked while a session is open, so every screen
    /// and the background catch-up share this one (as Android's Application holds the engine).
    static let shared = AppModel()

    private(set) var engine: EngineCore?

    @Published var loading = true
    @Published var libraryProblem: String?
    @Published var photos: [PhotoInfo] = []
    @Published var importing = false
    @Published var toast: String?

    @Published var status: SyncStatus?
    @Published var settings: SyncSettings?
    @Published var pinPrompt: PinPrompt?

    let thumbnails = ThumbnailCache()
    private let network = NetworkMonitor()
    private var pollTask: Task<Void, Never>?
    private var toastTask: Task<Void, Never>?
    /// The last sync position the grid was refreshed at.
    private var lastPosition: UInt64?

    /// The phone's model, the name other devices see ("iPhone"), as on Android.
    static var deviceName: String {
        let model = UIDevice.current.model
        return model.isEmpty ? "Phone" : model
    }

    // ------------------------------------------------------------------ lifecycle

    func start() async {
        if engine == nil {
            let opened = await EngineCore.open()
            engine = opened
            libraryProblem = opened.problem
            network.start { [weak self] online, unmetered in
                Task { @MainActor in
                    guard let self, let engine = self.engine else { return }
                    engine.perform {
                        $0.syncSetUnmetered(unmetered: unmetered)
                        if online { $0.syncNudge() }
                    }
                }
            }
        }
        await refreshPhotos()
        loading = false
    }

    /// The app is on screen: connect and catch up if the library is paired (as MainActivity.onStart).
    func sceneBecameActive() {
        Task {
            await start()
            await resumeSync()
            startPolling()
        }
    }

    /// The app left the screen: iOS will suspend us, so give the socket up and ask for a catch-up.
    func sceneWentBackground() {
        pollTask?.cancel()
        pollTask = nil
        guard let engine else { return }
        engine.perform {
            $0.syncSetForeground(foreground: false, editing: false)
            $0.syncStop()
        }
        BackgroundSync.schedule()
    }

    /// The background task's catch-up: connect, wait for the hub's records and this device's
    /// acknowledgements, stop. Bounded so iOS's expiry handler is not what ends it.
    func backgroundCatchUp() async -> Bool {
        guard let engine else { return false }
        guard await engine.query({ $0.syncPaired() }) else { return true }
        let name = Self.deviceName
        try? await engine.run { try $0.syncStart(deviceName: name, files: "previews") }
        engine.perform {
            $0.syncSetForeground(foreground: true, editing: false)
            $0.syncNudge()
        }
        let deadline = Date().addingTimeInterval(25)
        while Date() < deadline {
            let s = await engine.query { $0.syncStatus() }
            if s.connected && s.pending == 0 { break }
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
        engine.perform {
            $0.syncSetForeground(foreground: false, editing: false)
            $0.syncStop()
        }
        return true
    }

    // ------------------------------------------------------------------ library

    func refreshPhotos() async {
        guard let engine else { return }
        photos = await engine.query { $0.photos() }
    }

    func editor(for photo: PhotoInfo) -> EditorModel {
        EditorModel(photo: photo, engine: engine, app: self)
    }

    func show(_ text: String) {
        toast = text
        toastTask?.cancel()
        toastTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 3_500_000_000)
            guard !Task.isCancelled else { return }
            self?.toast = nil
        }
    }

    // ------------------------------------------------------------------ import

    /// Import what the person picked in the Photos picker: each item is copied into the app's
    /// staging folder, imported by move (so the library owns its file) and the copy removed.
    func importItems(_ items: [PhotosPickerItem]) async {
        guard let engine, !items.isEmpty else { return }
        importing = true
        defer { importing = false }
        let staging = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
            .appendingPathComponent("Import", isDirectory: true)
        try? FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
        var paths: [String] = []
        for (index, item) in items.enumerated() {
            guard let data = try? await item.loadTransferable(type: Data.self) else { continue }
            let ext = item.supportedContentTypes.first?.preferredFilenameExtension ?? "jpg"
            let url = staging.appendingPathComponent("import-\(UUID().uuidString)-\(index).\(ext)")
            guard (try? data.write(to: url)) != nil else { continue }
            paths.append(url.path)
        }
        guard !paths.isEmpty else {
            show("Those files couldn't be read.")
            return
        }
        do {
            let report = try await engine.run { try $0.import(paths: paths, moveFiles: true, importDuplicates: false) }
            show(importSummary(report))
        } catch {
            show("Import failed: \(engineErrorText(error))")
        }
        // whatever was not moved into the library (duplicates, failures) is tidied up
        for path in paths {
            try? FileManager.default.removeItem(atPath: path)
        }
        await refreshPhotos()
    }

    // ------------------------------------------------------------------ sync

    private func startPolling() {
        pollTask?.cancel()
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                await self?.refreshSync()
                try? await Task.sleep(nanoseconds: 2_000_000_000)
            }
        }
    }

    func refreshSync() async {
        guard let engine else { return }
        let s = await engine.query { $0.syncStatus() }
        status = s
        let set = await engine.query { $0.syncSettings() }
        settings = set
        pinPrompt = set.pinPrompt
        // the hub's records landed (catch-up, another device's edit): the grid's photos changed
        if s.position != lastPosition {
            lastPosition = s.position
            await refreshPhotos()
        }
    }

    private func resumeSync() async {
        guard let engine else { return }
        guard await engine.query({ $0.syncPaired() }) else { return }
        let name = Self.deviceName
        try? await engine.run { try $0.syncStart(deviceName: name, files: "previews") }
        engine.perform {
            $0.syncSetForeground(foreground: true, editing: false)
            $0.syncNudge()
        }
        await refreshSync()
    }

    /// Pair with the hub's PIN; returns the verification code both screens must show.
    func pairPin(host: String, port: UInt16, pin: String) async throws -> String {
        guard let engine else { throw MobileError.Library(message: "the library is still opening") }
        let code = try await engine.run { try $0.syncPairPin(host: host, port: port, pin: pin, expectedFp: nil) }
        await afterPairing()
        return code
    }

    /// Pair by scanning the hub's QR code (`lcsync://…`); the URL's fingerprint pins the certificate.
    func pairQR(url: String) async throws {
        guard let engine else { throw MobileError.Library(message: "the library is still opening") }
        let name = Self.deviceName
        try await engine.run { try $0.syncPairQr(url: url, deviceName: name) }
        await afterPairing()
    }

    private func afterPairing() async {
        guard let engine else { return }
        let name = Self.deviceName
        try? await engine.run { try $0.syncStart(deviceName: name, files: "previews") }
        engine.perform { $0.syncSetForeground(foreground: true, editing: false) }
        await refreshPhotos()
        await refreshSync()
    }

    func requestEdit() async {
        guard let engine else { return }
        engine.perform { $0.syncRequestEdit() }
        try? await Task.sleep(nanoseconds: 500_000_000)
        await refreshSync()
    }

    func unpair() async {
        guard let engine else { return }
        engine.perform { $0.syncStop() }
        try? await engine.run { try $0.syncUnpair() }
        await refreshPhotos()
        await refreshSync()
    }

    func setWifiOnly(_ on: Bool) async {
        guard let engine else { return }
        try? await engine.run { try $0.syncSetSettings(name: nil, wifiOnly: on, background: nil, cacheCap: nil, pinPicked: nil) }
        await refreshSync()
    }

    func rename(_ name: String) async {
        guard let engine, !name.trimmingCharacters(in: .whitespaces).isEmpty else { return }
        try? await engine.run {
            try $0.syncSetSettings(name: name.trimmingCharacters(in: .whitespaces), wifiOnly: nil, background: nil, cacheCap: nil, pinPicked: nil)
        }
        await refreshSync()
    }

    func setCacheCap(gigabytes: UInt64) async {
        guard let engine else { return }
        try? await engine.run { try $0.syncSetSettings(name: nil, wifiOnly: nil, background: nil, cacheCap: gigabytes << 30, pinPicked: nil) }
        await refreshSync()
    }

    func setPinPicked(_ on: Bool) async {
        guard let engine else { return }
        try? await engine.run { try $0.syncSetSettings(name: nil, wifiOnly: nil, background: nil, cacheCap: nil, pinPicked: on) }
        await refreshSync()
    }

    func answerPin(download: Bool) async {
        guard let engine else { return }
        pinPrompt = nil
        engine.perform { $0.syncAnswerPin(download: download) }
        await refreshSync()
    }

    /// The engine tells sync the editor is open, so this device keeps the lease while editing.
    func setEditing(_ on: Bool) {
        engine?.perform { $0.syncSetForeground(foreground: true, editing: on) }
    }
}

/// "Imported 3 photos, 1 already in the library", as the Android toast says it.
func importSummary(_ report: ImportReport) -> String {
    let n = report.imported.count
    if n == 0 && report.failed.isEmpty {
        return report.duplicates == 1 ? "Already in the library" : "Already in the library: \(report.duplicates) photos"
    }
    var text = n == 1 ? "Imported 1 photo" : "Imported \(n) photos"
    if report.duplicates > 0 { text += ", \(report.duplicates) already in the library" }
    if !report.failed.isEmpty { text += ", \(report.failed.count) failed" }
    return text
}

/// The grid's thumbnails, keyed by photo and develop-settings hash (as the Android BitmapCache).
@MainActor
final class ThumbnailCache {
    private let cache = NSCache<NSString, UIImage>()

    init() {
        cache.countLimit = 400
    }

    func image(for photo: PhotoInfo, engine: EngineCore?) async -> UIImage? {
        let key = "\(photo.id):\(photo.settingsHash)" as NSString
        if let hit = cache.object(forKey: key) { return hit }
        guard let engine,
              let rendered = try? await engine.run({ try $0.renderThumbnail(id: photo.id, longEdge: 384) }),
              let image = rendered.uiImage
        else { return nil }
        cache.setObject(image, forKey: key, cost: image.cgImage.map { $0.bytesPerRow * $0.height } ?? 0)
        return image
    }
}
