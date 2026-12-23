import SwiftUI
import AppKit

/// A native menu-bar extra: status and quick actions, loaded on demand when
/// the menu opens. It never polls and never boots a runtime by itself.
struct MenuBarView: View {
    @Environment(\.openWindow) private var openWindow
    @State private var runtime = Runtime.apple
    @State private var inventory = Inventory()
    @State private var snapshot: Reply?
    @State private var busy = false

    private var running: Int { snapshot?.items?.filter { $0.state == "running" }.count ?? 0 }
    private var total: Int { snapshot?.items?.count ?? 0 }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Label("Kiln", systemImage: "shippingbox").font(.headline)
                Spacer()
                Picker("Runtime", selection: $runtime) {
                    ForEach(Runtime.allCases) { Text($0.title).tag($0) }
                }
                .labelsHidden().fixedSize()
                .accessibilityLabel("Runtime")
            }
            HStack(spacing: 6) {
                Circle().fill(snapshot?.items == nil ? Color.orange : .green)
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
                Text(status)
                    .font(.callout).foregroundStyle(.secondary)
                    .accessibilityLabel("Provider status: \(status)")
                if busy {
                    Spacer()
                    ProgressView().controlSize(.small)
                        .accessibilityLabel("Working")
                }
            }
            Divider()
            HStack {
                Button("Open Kiln") {
                    openWindow(id: "kiln")
                    NSApp.activate(ignoringOtherApps: true)
                }
                Spacer()
                Button("Refresh") { Task { await load(force: true) } }
                    .disabled(busy)
            }
            HStack {
                Button("Start") { Task { await act("boot") } }
                Button("Stop") { Task { await act("shutdown") } }
                Spacer()
                Button("Quit") { NSApp.terminate(nil) }
            }
            .disabled(busy)
        }
        .padding(12)
        .frame(width: 310)
        .task(id: runtime) { await load() }
    }

    private var status: String {
        if snapshot == nil { return "Checking…" }
        if snapshot?.items == nil { return "Unavailable" }
        return "\(running) running · \(total) total"
    }

    private func load(force: Bool = false) async {
        if force { inventory.invalidate(runtime) }
        busy = true
        defer { busy = false }
        snapshot = await inventory.load(runtime, .containers) {
            await Reply.request(runtime, ["containers"])
        }
    }

    private func act(_ action: String) async {
        busy = true
        _ = await Reply.request(runtime, [action], timeout: Reply.actionTimeout)
        busy = false
        inventory.invalidate(runtime)
        await load()
    }
}
