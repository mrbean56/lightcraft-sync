// One photo open in the editor: its original (fetched from the hub if this device is a previews
// replica), its view, its develop sliders, rating, flag and undo. Mirrors the Android app's
// EditorState + the calls AppViewModel makes for it.

import Foundation
import UIKit

@MainActor
final class EditorModel: ObservableObject, Identifiable {
    private let engine: EngineCore?
    private weak var app: AppModel?

    @Published private(set) var photo: PhotoInfo
    @Published var image: UIImage?
    @Published var fetch: PhotoFetch?
    @Published var error: String?
    @Published var controls: [DevelopControl] = []
    @Published var state: DevelopState?
    @Published var history: EditHistory?
    /// Slider values by control id, so a drag is drawn before the engine answers.
    @Published var values: [String: Double] = [:]
    @Published var working = false

    var id: UInt64 { photo.id }

    private var pending: [String: Task<Void, Never>] = [:]

    init(photo: PhotoInfo, engine: EngineCore?, app: AppModel?) {
        self.photo = photo
        self.engine = engine
        self.app = app
    }

    deinit {
        engine?.perform { $0.releaseView() }
    }

    // ------------------------------------------------------------------ open

    func load() async {
        guard let engine else {
            error = "The library is still opening."
            return
        }
        working = true
        defer { working = false }
        let photoID = photo.id
        do {
            try await engine.run { try $0.openPhoto(id: photoID) }
        } catch {
            self.error = error.localizedDescription
            return
        }
        app?.setEditing(true)
        await fetchOriginalIfNeeded()
        await loadView(draft: false)
        await reloadControls()
        state = await engine.query { $0.developState() }
        await refreshHistory()
    }

    /// A previews replica has the hub's small JPEGs, not the originals: opening a photo downloads
    /// just that original (as AppViewModel.maybeFetchOriginal/ensureOriginal on Android).
    private func fetchOriginalIfNeeded() async {
        guard let engine else { return }
        let photoID = photo.id
        if await engine.query({ $0.syncPhotoLocal(id: photoID) }) { return }
        engine.perform { $0.syncFetchPhoto(id: photoID) }
        let started = Date()
        while Date().timeIntervalSince(started) < 180 {
            let state = await engine.query { $0.syncPhotoFetch(id: photoID) }
            fetch = state
            switch state.state {
            case "local":
                fetch = nil
                return
            case "failed":
                error = "The original couldn't be downloaded from the hub."
                return
            default:
                break
            }
            try? await Task.sleep(nanoseconds: 500_000_000)
        }
        error = "The original is taking too long to download."
    }

    func loadView(draft: Bool) async {
        guard let engine else { return }
        let photoID = photo.id
        // something to show at once: the last view render, the camera's embedded JPEG, or a thumbnail
        if image == nil, let quick = await engine.query({ $0.renderQuickView(id: photoID, maxEdge: 1024) }), let ui = quick.uiImage {
            image = ui
        }
        do {
            let rendered = try await engine.run {
                try $0.renderView(id: photoID, maxWidth: 2048, maxHeight: 2048, draft: draft, before: false, maskOverlay: nil)
            }
            if let ui = rendered.uiImage { image = ui }
        } catch {
            if image == nil { self.error = error.localizedDescription }
        }
    }

    // ------------------------------------------------------------------ develop

    private func reloadControls() async {
        guard let engine else { return }
        let list = await engine.query { $0.developControls() }
        controls = list
        for control in list {
            values[control.id] = control.value
        }
    }

    /// A slider moved: draw it now, send the value a moment later (one command per settle, not one
    /// per pixel of drag). The drag's begin/end wrap the batch into one undo step.
    func change(_ control: DevelopControl, to value: Double) {
        values[control.id] = value
        let id = control.id
        pending[id]?.cancel()
        pending[id] = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 80_000_000)
            guard !Task.isCancelled, let engine = self?.engine else { return }
            try? await engine.run { try $0.setControl(control: id, value: value) }
        }
    }

    func sliderBegan(_ control: DevelopControl) {
        guard let engine else { return }
        let label = control.label
        Task {
            try? await engine.run { try $0.beginAdjustment(label: label) }
        }
    }

    func sliderEnded(_ control: DevelopControl) {
        pending[control.id]?.cancel()
        pending[control.id] = nil
        let id = control.id
        let value = values[id] ?? control.value
        Task {
            guard let engine = self.engine else { return }
            try? await engine.run { try $0.setControl(control: id, value: value) }
            try? await engine.run { try $0.endAdjustment() }
            await self.loadView(draft: false)
            await self.refreshHistory()
            await self.refreshAfterEdit()
        }
    }

    func reset(_ control: DevelopControl) {
        let id = control.id
        Task {
            guard let engine = self.engine else { return }
            try? await engine.run { try $0.resetControl(control: id) }
            await self.reloadControls()
            await self.loadView(draft: true)
            await self.refreshHistory()
        }
    }

    // ------------------------------------------------------------------ culling

    func rate(_ stars: Int) async {
        guard let engine else { return }
        try? await engine.run { try $0.execute(command: "photo.rate", paramsJson: "{\"rating\": \(stars)}") }
        await refreshAfterEdit()
    }

    func flag(_ flag: PhotoFlag) async {
        guard let engine else { return }
        let name: String
        switch flag {
        case .pick: name = "pick"
        case .reject: name = "reject"
        case .unflagged: name = "none"
        }
        try? await engine.run { try $0.execute(command: "photo.flag", paramsJson: "{\"flag\": \"\(name)\"}") }
        await refreshAfterEdit()
    }

    // ------------------------------------------------------------------ history

    private func refreshHistory() async {
        guard let engine else { return }
        history = await engine.query { $0.history() }
    }

    func undo() async {
        guard let engine else { return }
        if let h = try? await engine.run({ try $0.undo() }) { history = h }
        await afterHistoryStep()
    }

    func redo() async {
        guard let engine else { return }
        if let h = try? await engine.run({ try $0.redo() }) { history = h }
        await afterHistoryStep()
    }

    private func afterHistoryStep() async {
        await reloadControls()
        await loadView(draft: false)
        await refreshAfterEdit()
    }

    /// The photo's info (rating, settings hash), the grid's cells and the panel's switches.
    private func refreshAfterEdit() async {
        guard let engine else { return }
        let photoID = photo.id
        if let info = await engine.query({ $0.photo(id: photoID) }) { photo = info }
        state = await engine.query { $0.developState() }
        await app?.refreshPhotos()
    }

    /// Leaving the editor: the whole history is reachable again (the library's Undo) and sync
    /// knows this device is no longer editing.
    func close() {
        guard let engine else { return }
        engine.perform { $0.closeEditor() }
        app?.setEditing(false)
        app?.engine?.perform { $0.releaseView() }
    }
}
