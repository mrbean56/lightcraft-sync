// Live sync, as a sheet: pair with the hub (6-digit PIN or its QR code), see the connection, the
// place in the library's history, who holds the edit lease and ask for it; the switches the engine
// keeps (Wi-Fi only, cache size, pinned originals) and Unpair.

import SwiftUI

struct SyncView: View {
    @EnvironmentObject private var model: AppModel
    @Environment(\.dismiss) private var dismiss

    @State private var host = ""
    @State private var port = "7991"
    @State private var pin = ""
    @State private var name = ""
    @State private var code: String?
    @State private var error: String?
    @State private var busy = false
    @State private var scanning = false
    @State private var confirmingForget = false

    var body: some View {
        NavigationStack {
            ScrollView {
                if model.status == nil {
                    ProgressView("Reading the library…")
                        .padding(.top, 60)
                } else if model.status?.paired != true {
                    pairForm
                } else {
                    pairedForm
                }
                let shown = error ?? model.status?.error
                if let shown {
                    Text(shown)
                        .font(.footnote)
                        .foregroundStyle(.orange)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(.top, 12)
                }
            }
            .padding(.horizontal)
            .navigationTitle("Sync")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                }
            }
            .task {
                await model.refreshSync()
                if name.isEmpty { name = model.settings?.name ?? "" }
                while !Task.isCancelled {
                    await model.refreshSync()
                    try? await Task.sleep(nanoseconds: 1_000_000_000)
                }
            }
            .sheet(isPresented: $scanning) {
                ScanSheet { url in
                    pairQR(url)
                }
            }
            .confirmationDialog("Stop syncing this library?", isPresented: $confirmingForget, titleVisibility: .visible) {
                Button("Unpair", role: .destructive) {
                    Task {
                        await model.unpair()
                        dismiss()
                    }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("The library stays as it is on this device; the hub keeps its copy.")
            }
        }
    }

    // ------------------------------------------------------------------ not paired

    private var pairForm: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("This library is not paired with a hub yet.")
                .font(.headline)
            Text("The hub on your server shows a 6-digit PIN, or a QR code: either pairs this device for good. The hub's certificate is pinned, so no certificate authority is involved.")
                .font(.footnote)
                .foregroundStyle(.secondary)

            HStack {
                TextField("Hub (host or IP)", text: $host)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .textFieldStyle(.roundedBorder)
                TextField("Port", text: $port)
                    .keyboardType(.numberPad)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 84)
            }
            TextField("6-digit PIN", text: $pin)
                .keyboardType(.numberPad)
                .textFieldStyle(.roundedBorder)

            HStack {
                Button {
                    pairPIN()
                } label: {
                    if busy { ProgressView() } else { Text("Pair with PIN") }
                }
                .buttonStyle(.borderedProminent)
                .disabled(busy || pin.count < 4 || host.trimmingCharacters(in: .whitespaces).isEmpty)

                Button("Scan QR code") {
                    scanning = true
                }
                .buttonStyle(.bordered)
            }

            if let code {
                VStack(alignment: .leading, spacing: 4) {
                    Text("Verification code: \(code)")
                        .font(.system(.body, design: .monospaced))
                    Text("The hub shows the same 8 hex digits. If it does not, someone is in the middle.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                .padding(.top, 6)
            }
        }
        .padding(.top, 16)
    }

    private func pairPIN() {
        guard let parsed = UInt16(port), !pin.isEmpty else {
            error = "The port must be 1 to 65535."
            return
        }
        busy = true
        error = nil
        code = nil
        Task {
            do {
                code = try await model.pairPin(
                    host: host.trimmingCharacters(in: .whitespaces),
                    port: parsed,
                    pin: pin.trimmingCharacters(in: .whitespaces)
                )
            } catch {
                self.error = error.localizedDescription
            }
            busy = false
        }
    }

    private func pairQR(_ url: String) {
        busy = true
        error = nil
        Task {
            do {
                try await model.pairQR(url: url)
            } catch {
                self.error = error.localizedDescription
            }
            busy = false
        }
    }

    // ------------------------------------------------------------------ paired

    private var pairedForm: some View {
        VStack(alignment: .leading, spacing: 12) {
            if let status = model.status {
                row("Hub", status.hub)
                row("Device", status.device)
                row("Editing", editingLine(status))
                row("Connection", connectionLine(status))
                row("Applied", "\(status.position) changes")
                row("Pending", "\(status.pending) not yet on the hub")

                if status.readOnly && !status.holderIsUs {
                    Text(
                        status.holder.isEmpty
                            ? "Read-only: no device holds the edit lease."
                            : "Read-only: \(status.holder) is editing."
                    )
                    .font(.footnote)
                    .foregroundStyle(.orange)
                }

                HStack {
                    Button("Request Edit") {
                        Task { await model.requestEdit() }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!status.connected || status.holderIsUs)

                    Button("Forget pairing…", role: .destructive) {
                        confirmingForget = true
                    }
                    .buttonStyle(.bordered)
                }
                .padding(.top, 4)
            }

            if let settings = model.settings {
                Divider().padding(.vertical, 4)

                HStack {
                    TextField("This device's name", text: $name)
                        .textFieldStyle(.roundedBorder)
                    Button("Rename") {
                        Task { await model.rename(name) }
                    }
                    .buttonStyle(.bordered)
                    .disabled(name.trimmingCharacters(in: .whitespaces).isEmpty)
                }

                Toggle(isOn: Binding(
                    get: { model.settings?.wifiOnly ?? true },
                    set: { on in Task { await model.setWifiOnly(on) } }
                )) {
                    Text("Wi-Fi only")
                }
                Text(wifiNote(settings))
                    .font(.caption)
                    .foregroundStyle(.secondary)

                if settings.toUpload > 0 {
                    row("To upload", "\(settings.toUpload) file(s) the hub does not have yet")
                }

                Toggle(isOn: Binding(
                    get: { model.settings?.pinPicked ?? false },
                    set: { on in Task { await model.setPinPicked(on) } }
                )) {
                    Text("Keep picked & starred")
                }
                Text("Picked and starred photos' originals download here on their own, outside the cache below.")
                    .font(.caption)
                    .foregroundStyle(.secondary)

                if settings.pinned > 0 {
                    row("Pinned", "\(settings.pinned) photo(s), \(byteText(settings.pinnedBytes))")
                }

                Text("Downloads: \(byteText(settings.cacheUsed)) of \(byteText(settings.cacheCap)) kept")
                    .font(.subheadline)
                    .padding(.top, 4)
                HStack(spacing: 8) {
                    ForEach([5, 10, 20, 50], id: \.self) { gigabytes in
                        Button("\(gigabytes) GB") {
                            Task { await model.setCacheCap(gigabytes: UInt64(gigabytes)) }
                        }
                        .buttonStyle(.bordered)
                        .tint(settings.cacheCap == UInt64(gigabytes) << 30 ? .accentColor : .secondary)
                    }
                }

                Text("The grid shows small JPEGs synced from a device that has the originals; opening a photo downloads just that original, kept up to the cache size above. iOS suspends a backgrounded app, so sync catches up when the app is opened (and, best effort, when iOS runs the app's background task).")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.top, 8)
            }
        }
        .padding(.top, 16)
    }

    private func editingLine(_ status: SyncStatus) -> String {
        if status.holderIsUs { return "this device" }
        return status.holder.isEmpty ? "nobody (no lease)" : status.holder
    }

    private func connectionLine(_ status: SyncStatus) -> String {
        if status.connected { return "online" }
        if let seconds = status.offlineSecs { return "offline, as of \(seconds / 60) min ago" }
        return "offline"
    }

    private func wifiNote(_ settings: SyncSettings) -> String {
        if !settings.wifiOnly { return "Uploads and downloads use any network." }
        if settings.unmetered { return "On Wi-Fi now; transfers wait if this network becomes metered." }
        return "Waiting for Wi-Fi: the current network is metered."
    }

    private func row(_ label: String, _ value: String) -> some View {
        HStack(alignment: .firstTextBaseline) {
            Text(label)
                .font(.subheadline)
                .foregroundStyle(.secondary)
                .frame(minWidth: 96, alignment: .leading)
            Text(value)
                .font(.subheadline)
            Spacer(minLength: 0)
        }
    }
}
