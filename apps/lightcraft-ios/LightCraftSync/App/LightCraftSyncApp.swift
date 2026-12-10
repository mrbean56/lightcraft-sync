// LightCraft Sync for iPhone — PREVIEW, uncompiled on this machine (see docs/ios-preview.md).
//
// The UI is a small SwiftUI frontend over the same UniFFI crate as the Android app
// (apps/lightcraft-android): the grid, one photo editor with the develop sliders, rating and flag,
// live sync settings with PIN/QR pairing, and import from Photos.

import SwiftUI

@main
struct LightCraftSyncApp: App {
    @StateObject private var model = AppModel.shared
    @Environment(\.scenePhase) private var scenePhase

    init() {
        // must happen before launch finishes, or iOS throws the background task requests away
        BackgroundSync.register()
        BackgroundSync.handler = { await AppModel.shared.backgroundCatchUp() }
    }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environmentObject(model)
                .preferredColorScheme(.dark)
        }
        .onChange(of: scenePhase) { _, phase in
            switch phase {
            case .active:
                model.sceneBecameActive()
            case .background:
                model.sceneWentBackground()
            default:
                break
            }
        }
    }
}

struct RootView: View {
    @EnvironmentObject private var model: AppModel

    private var pinPromptShown: Binding<Bool> {
        Binding(
            get: { model.pinPrompt != nil },
            set: { shown in if !shown { model.pinPrompt = nil } }
        )
    }

    var body: some View {
        NavigationStack {
            LibraryView()
        }
        .alert("Download on mobile data?", isPresented: pinPromptShown) {
            Button("Download") { Task { await model.answerPin(download: true) } }
            Button("Wait for Wi-Fi", role: .cancel) { Task { await model.answerPin(download: false) } }
        } message: {
            if let prompt = model.pinPrompt {
                Text("\(prompt.photos) picked or starred photos' originals (\(byteText(prompt.bytes))) are waiting. Download them now?")
            }
        }
    }
}
