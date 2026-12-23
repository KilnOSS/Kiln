import SwiftUI
import AppKit

/// A native menu-bar extra: provider status, a short list of running
/// containers and quick actions, loaded on demand when the menu opens. It
/// never polls, never boots a runtime by itself and never removes anything.
struct MenuBarView: View {
    /// What is known about one provider in this presentation. Counts are only
    /// filled in after an explicit listing; the other provider stays
    /// "Not checked" instead of being queried in the background.
    private struct ProviderSummary: Equatable {
        var running: Int?
        var total: Int?
        var note: String?

        static let unchecked = ProviderSummary()

        var text: String {
            if let running, let total { return "\(running) running · \(total) total" }
            return note ?? "Not checked"
        }

        var isAvailable: Bool { total != nil }
    }

    @Environment(\.openWindow) private var openWindow
    @State private var runtime = Runtime.apple
    /// Shared with the main window; owned by the app scene.
    let inventory: Inventory
    @State private var snapshot: Reply?
    @State private var summaries: [Runtime: ProviderSummary] = [:]
    @State private var busy = false

    private static let dockerHost = "DOCKER_HOST=unix://$HOME/.kiln/docker.sock"

    /// The engine returns `running` as text; compare it case-insensitively but
    /// do not extend `Item`, which other views own.
    private static func isRunning(_ item: Item) -> Bool {
        item.state.caseInsensitiveCompare("running") == .orderedSame
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            header
            providers
            if runtime == .docker { dockerHostAction }
            Divider()
            runningSection
            Divider()
            footer
        }
        .padding(12)
        .frame(width: 330)
        .task(id: runtime) { await load() }
    }

    private var header: some View {
        HStack {
            Label("Kiln", systemImage: "shippingbox").font(.headline)
            Spacer()
            Picker("Runtime", selection: $runtime) {
                ForEach(Runtime.allCases) { Text($0.title).tag($0) }
            }
            .labelsHidden().fixedSize()
            .accessibilityLabel("Runtime")
        }
    }

    private var providers: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(Runtime.allCases) { provider in
                let summary = summaries[provider] ?? .unchecked
                HStack(spacing: 6) {
                    Circle()
                        .fill(indicator(for: summary))
                        .frame(width: 6, height: 6)
                        .accessibilityHidden(true)
                    Text(provider.title)
                        .font(.caption)
                        .lineLimit(1)
                    Spacer()
                    Text(summary.text)
                        .font(.caption).monospacedDigit()
                        .foregroundStyle(.secondary)
                        .lineLimit(1).truncationMode(.tail)
                    if busy, provider == runtime {
                        ProgressView().controlSize(.mini)
                    }
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel("\(provider.title): \(summary.text)")
            }
        }
    }

    @ViewBuilder private var runningSection: some View {
        if let items = snapshot?.items {
            let running = items.filter(Self.isRunning)
            HStack {
                Text("Running")
                    .font(.caption).foregroundStyle(.secondary)
                    .accessibilityAddTraits(.isHeader)
                Spacer()
                Text("\(running.count)")
                    .font(.caption).monospacedDigit().foregroundStyle(.secondary)
                    .accessibilityLabel("\(running.count) running containers")
            }
            if running.isEmpty {
                Text("No running containers")
                    .font(.caption).foregroundStyle(.secondary)
            } else {
                ForEach(Array(running.prefix(5))) { item in
                    containerRow(item)
                }
                if running.count > 5 {
                    Text("\(running.count - 5) more in Kiln")
                        .font(.caption2).foregroundStyle(.secondary)
                }
            }
        } else if let error = snapshot?.error {
            Text(error)
                .font(.caption).foregroundStyle(.secondary)
                .lineLimit(2).truncationMode(.tail)
                .accessibilityLabel("Provider error: \(error)")
        } else {
            Text("Checking…")
                .font(.caption).foregroundStyle(.secondary)
        }
    }

    private func containerRow(_ item: Item) -> some View {
        HStack(spacing: 6) {
            Image(systemName: "shippingbox.fill")
                .accessibilityHidden(true)
            Text(item.name)
                .lineLimit(1).truncationMode(.middle)
                .help(item.key)
            Spacer()
            Button("Stop") { Task { await stop(item) } }
                .controlSize(.small)
                .disabled(busy)
                .help("Stops the container; its volumes are kept")
                .accessibilityLabel("Stop \(item.name)")
        }
        .accessibilityElement(children: .contain)
    }

    private var dockerHostAction: some View {
        VStack(alignment: .leading, spacing: 2) {
            Button("Copy DOCKER_HOST") { copyDockerHost() }
                .controlSize(.small)
                .accessibilityLabel("Copy DOCKER_HOST for the Docker API socket")
            Text("Start the Docker socket from the runtime menu first.")
                .font(.caption2).foregroundStyle(.secondary)
                .accessibilityLabel("The Docker socket must be started from the runtime menu before use.")
        }
    }

    private var footer: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Button("Open Kiln") {
                    openWindow(id: "kiln")
                    NSApp.activate(ignoringOtherApps: true)
                }
                Spacer()
                Button("Refresh") { Task { await load(force: true) } }
                    .disabled(busy)
                    .accessibilityLabel("Refresh \(runtime.title) containers")
            }
            HStack {
                Button("Start") { Task { await act("boot") } }
                    .accessibilityLabel("Start \(runtime.title) runtime")
                Button("Stop") { Task { await act("shutdown") } }
                    .accessibilityLabel("Stop \(runtime.title) runtime")
                Spacer()
                Button("Quit") { NSApp.terminate(nil) }
            }
            .disabled(busy)
        }
    }

    private func indicator(for summary: ProviderSummary) -> Color {
        if summary.isAvailable { return .green }
        if summary.note != nil { return .orange }
        return .secondary
    }

    private func load(force: Bool = false) async {
        let provider = runtime
        if force { inventory.invalidate(provider) }
        busy = true
        // Always clear: a runtime switch cancels this task and starts a new
        // one, so a conditional clear could leave the spinner running forever.
        defer { busy = false }
        let reply = await inventory.load(provider, .containers) {
            await Reply.request(provider, ["containers"])
        }
        // A runtime switch cancels this task; never paint an old reply onto
        // the newly selected provider.
        guard provider == runtime else { return }
        snapshot = reply
        if let items = reply.items {
            summaries[provider] = ProviderSummary(
                running: items.filter(Self.isRunning).count,
                total: items.count)
        } else {
            summaries[provider] = ProviderSummary(
                note: ProviderStatus(runtime: provider, reply: reply).title)
        }
    }

    private func act(_ action: String) async {
        let provider = runtime
        busy = true
        let reply = await Reply.request(provider, [action], timeout: Reply.actionTimeout)
        busy = false
        AccessibilityNotification.Announcement(
            reply.error.map { "\(runtime.title) failed. \($0)" } ?? "\(action) finished"
        ).post()
        inventory.invalidate(provider)
        if provider == runtime { await load() }
    }

    private func stop(_ item: Item) async {
        let provider = runtime
        busy = true
        let reply = await Reply.request(provider, ["stop", item.key],
                                        timeout: Reply.actionTimeout)
        busy = false
        AccessibilityNotification.Announcement(
            reply.error.map { "Stop \(item.name) failed. \($0)" } ?? "Stopped \(item.name)"
        ).post()
        inventory.invalidate(provider)
        if provider == runtime { await load() }
    }

    private func copyDockerHost() {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(Self.dockerHost, forType: .string)
        AccessibilityNotification.Announcement(
            "DOCKER_HOST copied. Start the Docker socket from the runtime menu if it is not running."
        ).post()
    }
}
