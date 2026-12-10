// The library: a grid of the hub's previews (or of local thumbnails), import from Photos, and the
// way into the Sync page and the editor.

import PhotosUI
import SwiftUI

struct LibraryView: View {
    @EnvironmentObject private var model: AppModel
    @State private var selection: [PhotosPickerItem] = []
    @State private var showSync = false

    private let columns = [GridItem(.adaptive(minimum: 108), spacing: 2)]

    var body: some View {
        ScrollView {
            if model.loading {
                ProgressView("Opening the library…")
                    .padding(.top, 120)
            } else if model.photos.isEmpty {
                ContentUnavailableView(
                    "No photos",
                    systemImage: "photo.on.rectangle",
                    description: Text("Import photos from Photos with the + button, or pair a hub to see its library.")
                )
                .padding(.top, 80)
            } else {
                LazyVGrid(columns: columns, spacing: 2) {
                    ForEach(model.photos, id: \.id) { photo in
                        NavigationLink(value: photo) {
                            PhotoCell(photo: photo)
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
        }
        .navigationTitle("Library")
        .navigationBarTitleDisplayMode(.inline)
        .navigationDestination(for: PhotoInfo.self) { photo in
            PhotoEditorView(photo: photo)
        }
        .toolbar {
            ToolbarItem(placement: .topBarLeading) {
                PhotosPicker(selection: $selection, maxSelectionCount: 30, matching: .images) {
                    Image(systemName: "plus")
                }
                .accessibilityLabel("Import photos")
            }
            ToolbarItem(placement: .topBarTrailing) {
                Button {
                    showSync = true
                } label: {
                    Image(systemName: model.status?.paired == true ? "arrow.triangle.2.circlepath" : "antenna.radiowaves.left.and.right.slash")
                }
                .accessibilityLabel("Sync")
            }
        }
        .safeAreaInset(edge: .bottom) {
            statusLine
        }
        .overlay(alignment: .bottom) {
            if let toast = model.toast {
                Text(toast)
                    .font(.footnote)
                    .padding(.horizontal, 14)
                    .padding(.vertical, 8)
                    .background(.thinMaterial, in: Capsule())
                    .padding(.bottom, 28)
                    .transition(.opacity)
            }
        }
        .task {
            await model.start()
        }
        .refreshable {
            await model.refreshPhotos()
            await model.refreshSync()
        }
        .sheet(isPresented: $showSync) {
            SyncView()
        }
        .onChange(of: selection) { _, items in
            guard !items.isEmpty else { return }
            Task {
                await model.importItems(items)
                selection = []
            }
        }
    }

    private var statusLine: some View {
        Group {
            if let problem = model.libraryProblem {
                HStack(spacing: 6) {
                    Image(systemName: "exclamationmark.triangle")
                    Text("The saved library could not be opened: \(problem)")
                        .lineLimit(2)
                }
                .font(.caption2)
                .foregroundStyle(.orange)
                .padding(8)
                .frame(maxWidth: .infinity)
                .background(.thinMaterial)
            } else if let status = model.status, status.paired {
                HStack(spacing: 6) {
                    Circle()
                        .fill(status.connected ? Color.green : Color.orange)
                        .frame(width: 6, height: 6)
                    Text(syncLine(status))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .padding(6)
                .frame(maxWidth: .infinity)
                .background(.thinMaterial)
            }
        }
    }

    private func syncLine(_ status: SyncStatus) -> String {
        if !status.connected {
            if let seconds = status.offlineSecs {
                return "Hub offline since \(seconds / 60) min"
            }
            return "Connecting to the hub…"
        }
        if status.pending > 0 { return "\(status.pending) changes waiting for the hub" }
        return status.holder.isEmpty ? "Synced" : "Synced · \(status.holder) is editing"
    }
}

struct PhotoCell: View {
    let photo: PhotoInfo
    @EnvironmentObject private var model: AppModel
    @State private var image: UIImage?

    var body: some View {
        ZStack {
            Rectangle()
                .fill(Color.secondary.opacity(0.15))
            if let image {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFill()
            }
        }
        .aspectRatio(photo.aspect > 0 ? photo.aspect : 1, contentMode: .fit)
        .clipped()
        .overlay(alignment: .bottomLeading) {
            if photo.rating > 0 {
                HStack(spacing: 1) {
                    Image(systemName: "star.fill")
                    Text("\(photo.rating)")
                }
                .font(.system(size: 9, weight: .semibold))
                .padding(.horizontal, 4)
                .padding(.vertical, 2)
                .background(.black.opacity(0.55), in: Capsule())
                .foregroundStyle(.white)
                .padding(4)
            }
        }
        .task(id: "\(photo.id):\(photo.settingsHash)") {
            image = await model.thumbnails.image(for: photo, engine: model.engine)
        }
    }
}
