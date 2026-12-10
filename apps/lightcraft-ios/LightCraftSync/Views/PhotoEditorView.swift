// The editor: the photo as the engine renders it, rating and flag, and every develop slider. The
// photo's original is fetched from the hub first when this device keeps only previews.

import Foundation
import SwiftUI

struct PhotoEditorView: View {
    let photo: PhotoInfo
    @EnvironmentObject private var model: AppModel
    @State private var editor: EditorModel?

    var body: some View {
        Group {
            if let editor {
                EditorBody(editor: editor)
            } else {
                ProgressView()
            }
        }
        .navigationTitle(photo.fileName)
        .navigationBarTitleDisplayMode(.inline)
        .task {
            if editor == nil { editor = model.editor(for: photo) }
            await editor?.load()
        }
        .onDisappear {
            editor?.close()
        }
    }
}

private struct EditorBody: View {
    @ObservedObject var editor: EditorModel
    @EnvironmentObject private var app: AppModel

    var body: some View {
        VStack(spacing: 0) {
            photoArea
            cullingBar
            Divider()
            controls
        }
    }

    // ------------------------------------------------------------------ photo

    private var photoArea: some View {
        ZStack {
            Color.black
            if let image = editor.image {
                Image(uiImage: image)
                    .resizable()
                    .scaledToFit()
            } else {
                ProgressView()
                    .tint(.white)
            }
            if let fetch = editor.fetch {
                VStack(spacing: 8) {
                    if fetch.total > 0 {
                        ProgressView(value: Double(fetch.received), total: Double(fetch.total))
                            .tint(.white)
                            .frame(width: 180)
                    } else {
                        ProgressView().tint(.white)
                    }
                    Text(fetchText(fetch))
                        .font(.caption)
                        .foregroundStyle(.white)
                }
                .padding(12)
                .background(.black.opacity(0.55), in: RoundedRectangle(cornerRadius: 10))
            }
            if let error = editor.error {
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(.white)
                    .padding(10)
                    .background(.red.opacity(0.75), in: RoundedRectangle(cornerRadius: 8))
                    .padding()
            }
            if let status = app.status, status.readOnly, !status.holderIsUs {
                VStack {
                    Spacer()
                    Text(readOnlyLine(status))
                        .font(.caption)
                        .foregroundStyle(.white)
                        .padding(.horizontal, 10)
                        .padding(.vertical, 6)
                        .background(.black.opacity(0.6), in: Capsule())
                        .padding(.bottom, 8)
                }
            }
        }
        .frame(maxWidth: .infinity)
        .frame(height: 340)
    }

    private func fetchText(_ fetch: PhotoFetch) -> String {
        switch fetch.state {
        case "downloading":
            return "Downloading the original… \(byteText(fetch.received)) of \(byteText(fetch.total))"
        case "waiting":
            return "Waiting for the hub to list this photo…"
        case "failed":
            return "The original could not be downloaded."
        default:
            return "Fetching the original…"
        }
    }

    /// As AppViewModel.readOnlyMessage: who holds the lease and how to take it.
    private func readOnlyLine(_ status: SyncStatus) -> String {
        if status.holder.isEmpty {
            return "Read-only: nobody holds the edit lease. It has been requested — try again in a moment."
        }
        return "Read-only: \(status.holder) is editing. Request Edit on the Sync page to take over."
    }

    // ------------------------------------------------------------------ rating, flag, undo

    private var cullingBar: some View {
        HStack(spacing: 14) {
            ForEach(1...5, id: \.self) { star in
                Button {
                    let current = Int(editor.photo.rating)
                    Task { await editor.rate(star == current ? 0 : star) }
                } label: {
                    Image(systemName: star <= Int(editor.photo.rating) ? "star.fill" : "star")
                        .font(.system(size: 16))
                }
                .buttonStyle(.plain)
                .accessibilityLabel("\(star) stars")
            }
            Spacer()
            Button {
                Task { await editor.flag(editor.photo.flag == .pick ? .unflagged : .pick) }
            } label: {
                Image(systemName: editor.photo.flag == .pick ? "checkmark.circle.fill" : "checkmark.circle")
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Pick")
            Button {
                Task { await editor.flag(editor.photo.flag == .reject ? .unflagged : .reject) }
            } label: {
                Image(systemName: editor.photo.flag == .reject ? "xmark.circle.fill" : "xmark.circle")
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Reject")
            Spacer()
            Button {
                Task { await editor.undo() }
            } label: {
                Image(systemName: "arrow.uturn.backward")
            }
            .buttonStyle(.plain)
            .disabled(editor.history?.undo == nil)
            .accessibilityLabel(editor.history?.undo.map { "Undo \($0)" } ?? "Undo")
            Button {
                Task { await editor.redo() }
            } label: {
                Image(systemName: "arrow.uturn.forward")
            }
            .buttonStyle(.plain)
            .disabled(editor.history?.redo == nil)
            .accessibilityLabel(editor.history?.redo.map { "Redo \($0)" } ?? "Redo")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
    }

    // ------------------------------------------------------------------ develop sliders

    private var sections: [String] {
        var seen = Set<String>()
        var order: [String] = []
        for control in editor.controls where seen.insert(control.sectionLabel).inserted {
            order.append(control.sectionLabel)
        }
        return order
    }

    private var controls: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 20) {
                if let state = editor.state {
                    Text("\(state.profileName)\(state.blackAndWhite ? " · black & white" : "")")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if let why = state.previewOnly {
                        Text("Shown from its embedded preview: \(why)")
                            .font(.caption2)
                            .foregroundStyle(.orange)
                    }
                }
                ForEach(sections, id: \.self) { section in
                    VStack(alignment: .leading, spacing: 10) {
                        Text(section)
                            .font(.headline)
                        ForEach(editor.controls.filter { $0.sectionLabel == section }, id: \.id) { control in
                            ControlRow(editor: editor, control: control)
                        }
                    }
                }
            }
            .padding()
        }
    }
}

private struct ControlRow: View {
    @ObservedObject var editor: EditorModel
    let control: DevelopControl

    var body: some View {
        VStack(spacing: 2) {
            HStack {
                Text(control.label)
                    .font(.subheadline)
                Spacer()
                Text(valueText)
                    .font(.caption.monospacedDigit())
                    .foregroundStyle(.secondary)
                Button {
                    editor.reset(control)
                } label: {
                    Image(systemName: "arrow.counterclockwise")
                        .font(.caption2)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Reset \(control.label)")
            }
            Slider(
                value: Binding(
                    get: { editor.values[control.id] ?? control.value },
                    set: { editor.change(control, to: $0) }
                ),
                in: range,
                step: control.step > 0 ? control.step : 0.001,
                onEditingChanged: { editing in
                    if editing {
                        editor.sliderBegan(control)
                    } else {
                        editor.sliderEnded(control)
                    }
                }
            )
        }
    }

    private var range: ClosedRange<Double> {
        control.min < control.max ? control.min...control.max : 0...1
    }

    private var valueText: String {
        String(format: "%.\(control.decimals)f", editor.values[control.id] ?? control.value)
    }
}
