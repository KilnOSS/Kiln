import AppKit
import SwiftUI

// MARK: - Inline cluster status

/// Read-only status strip shared by the Pods and Services pages. It renders
/// only the last `k8s-status` reply (no polling) and offers an explicit Start
/// when the cluster is installed but stopped.
struct K8sStatusBar: View {
    let item: Item?
    let error: String?
    let busy: Bool
    let onStart: () -> Void
    let onEnable: () -> Void
    let onDisable: () -> Void
    let onKubeconfig: () -> Void

    private var presentation: K8sStatusPresentation {
        K8sStatusPresentation(item: item, error: error)
    }

    private var phase: String { presentation.phase }
    private var title: String { presentation.title }
    private var canStart: Bool { presentation.canStart }
    private var canManageKubeconfig: Bool { presentation.canManageKubeconfig }

    private var tint: Color {
        switch phase {
        case "running": .green
        case "starting": .blue
        case "stopped": .orange
        case "disabled": .gray
        default: .red
        }
    }

    private var symbol: String {
        presentation.symbol
    }

    private var detailText: String? { presentation.detail }

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: symbol)
                .foregroundStyle(tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 1) {
                Text(title).font(.callout.weight(.medium))
                if let detail = detailText {
                    Text(detail)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                        .help(detail)
                }
            }
            Spacer(minLength: 8)
            if phase == "disabled" {
                Button("Install Kubernetes") { onEnable() }
                    .disabled(busy)
                    .accessibilityHint("Installs single-node k3s inside the Docker VM")
            }
            if canStart {
                Button("Start Kubernetes") { onStart() }
                    .disabled(busy)
                    .accessibilityHint("Starts the Kubernetes cluster in the Docker VM")
            }
            if phase == "stopped" || phase == "running" {
                Button("Uninstall…") { onDisable() }
                    .disabled(busy)
                    .accessibilityHint("Removes k3s from the Docker VM")
            }
            Button("Kubeconfig…") { onKubeconfig() }
                .disabled(!canManageKubeconfig)
                .accessibilityLabel("Manage Kubernetes kubeconfig")
                .accessibilityHint(canManageKubeconfig
                    ? "Fetches the Kiln kubeconfig and offers to copy or reveal it"
                    : "Set up Kubernetes first")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
        .background(.quaternary.opacity(0.35))
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Kubernetes status")
        .accessibilityValue(title)
    }
}

// MARK: - Namespace filter

enum K8sResourceFilter {
    static func rows(_ rows: [Row], query: String, status: String) -> [Row] {
        let matchers = query.split(whereSeparator: { $0.isWhitespace }).map { RowMatcher(String($0)) }
        guard !matchers.isEmpty || !status.isEmpty else { return rows }
        return rows.filter { row in
            (status.isEmpty || row.item.state == status)
                && matchers.allSatisfy { $0.matches(row) }
        }
    }

    static func statuses(in rows: [Row]) -> [String] {
        Set(rows.map { $0.item.state }).subtracting([""]).sorted()
    }
}

/// Namespace argument for the Pods and Services listings. An empty value means
/// "All namespaces", which is the default and is persisted by the caller.
struct K8sNamespaceBar: View {
    @Binding var namespace: String
    var statuses: [String] = []
    var status: Binding<String>?

    var body: some View {
        HStack(spacing: 8) {
            Label("Namespace", systemImage: "square.grid.2x2")
                .font(.callout)
                .labelStyle(.titleAndIcon)
                .accessibilityHidden(true)
            TextField("Namespace", text: $namespace, prompt: Text("All namespaces"))
                .textFieldStyle(.roundedBorder)
                .frame(width: 220)
                .accessibilityLabel("Kubernetes namespace")
                .accessibilityValue(namespace.isEmpty ? "All namespaces" : namespace)
                .accessibilityHint("Leave empty to list every namespace")
            if !namespace.isEmpty {
                Button {
                    namespace = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                }
                .buttonStyle(.borderless)
                .help("Show all namespaces")
                .accessibilityLabel("Show all namespaces")
            }
            if let status {
                Picker("Status", selection: status) {
                    Text("All statuses").tag("")
                    ForEach(statuses, id: \.self) { value in
                        Text(value).tag(value)
                    }
                    // Keep an active filter selectable when the last match disappears.
                    if !status.wrappedValue.isEmpty && !statuses.contains(status.wrappedValue) {
                        Text(status.wrappedValue).tag(status.wrappedValue)
                    }
                }
                .labelsHidden()
                .frame(maxWidth: 180)
                .accessibilityLabel("Kubernetes status")
            }
            Spacer()
            Text(namespace.isEmpty ? "All namespaces" : "Namespace \(namespace)")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(.horizontal, 12)
        .padding(.bottom, 6)
    }
}

// MARK: - Active forwards

struct K8sForwardBar: View {
    let forwards: [K8sForward]
    let busyPort: UInt16?
    let onStop: (K8sForward) -> Void

    var body: some View {
        if !forwards.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                ForEach(forwards) { forward in
                    HStack(spacing: 8) {
                        Image(systemName: "arrow.left.arrow.right")
                            .foregroundStyle(.tint)
                            .accessibilityHidden(true)
                        Link(forward.url.absoluteString, destination: forward.url)
                            .accessibilityLabel("Open \(forward.url.absoluteString)")
                        Text(forward.mapping)
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        Spacer()
                        Button("Stop") { onStop(forward) }
                            .disabled(busyPort != nil)
                            .accessibilityLabel("Stop forward on port \(forward.localPort)")
                            .accessibilityHint("Removes this forward only after the tunnel stops")
                    }
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(.quaternary.opacity(0.2))
        }
    }
}

// MARK: - Kubeconfig

struct KubeconfigSheet: View {
    let info: KubeconfigInfo
    @Environment(\.dismiss) private var dismiss
    @State private var copied = false

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Kubeconfig").font(.headline)
            Text("Kiln keeps its own kubeconfig and never changes ~/.kube/config. The file holds cluster credentials, so only its path is shown here.")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            HStack(spacing: 8) {
                Image(systemName: "doc.text")
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
                Text(info.path)
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .help(info.path)
                    .accessibilityLabel("Kubeconfig path")
                    .accessibilityValue(info.path)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 8))
            if copied {
                Text("Copied to the clipboard.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            HStack {
                Button("Copy KUBECONFIG") { copy() }
                    .accessibilityHint("Copies export KUBECONFIG with this path")
                Button("Reveal in Finder") { reveal() }
                    .accessibilityHint("Shows the kubeconfig file in Finder")
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 560, height: 300)
    }

    private func copy() {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString("export KUBECONFIG=\(info.path)", forType: .string)
        copied = true
        AccessibilityNotification.Announcement("KUBECONFIG copied").post()
    }

    private func reveal() {
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: info.path)])
    }
}

// MARK: - Forward sheet

struct ForwardSheet: View {
    let request: K8sForwardRequest
    let provider: Runtime
    @Binding var forwards: [K8sForward]
    @Environment(\.dismiss) private var dismiss

    @State private var localPort: String
    @State private var remotePort: UInt16
    @State private var busy = false
    @State private var error: String?

    init(request: K8sForwardRequest, provider: Runtime, forwards: Binding<[K8sForward]>) {
        self.request = request
        self.provider = provider
        self._forwards = forwards
        let taken = Set(forwards.wrappedValue.map(\.localPort))
        self._localPort = State(initialValue: String(K8sPorts.firstFree(from: 8080, taken: taken)))
        self._remotePort = State(initialValue: request.remotePorts.first ?? 80)
    }

    private var existing: K8sForward? {
        forwards.first { $0.namespace == request.namespace && $0.target == request.target }
    }

    private var remoteOptions: [UInt16] {
        let options = Array(Set(request.remotePorts)).sorted()
        return options.isEmpty ? [remotePort] : options
    }

    private var parsedLocal: UInt16? {
        guard let port = UInt16(localPort), (1024...65535).contains(port) else { return nil }
        return port
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Forward Service").font(.headline)
            Text("\(request.namespace) / \(request.target)")
                .font(.callout)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)

            if let existing {
                HStack(spacing: 8) {
                    Image(systemName: "link")
                        .foregroundStyle(.tint)
                        .accessibilityHidden(true)
                    Link(existing.url.absoluteString, destination: existing.url)
                        .accessibilityLabel("Open \(existing.url.absoluteString)")
                    Button("Copy URL") { copy(existing.url.absoluteString) }
                        .accessibilityHint("Copies the loopback URL")
                }
                Text(existing.mapping)
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                Text("The tunnel keeps running until you stop it. Removing the row never kills it silently.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Button("Stop Forward", role: .destructive) { stop(existing) }
                    .disabled(busy)
                    .accessibilityHint("Stops the tunnel and then removes this forward")
            } else {
                Form {
                    TextField("Local port", text: $localPort)
                        .accessibilityLabel("Local port")
                        .accessibilityHint("A free port on 127.0.0.1, 1024 or higher")
                    Picker("Remote port", selection: $remotePort) {
                        ForEach(remoteOptions, id: \.self) { port in
                            Text(String(port)).tag(port)
                        }
                    }
                    .accessibilityLabel("Remote service port")
                }
                .formStyle(.grouped)
                .frame(height: 100)

                Text("127.0.0.1:\(parsedLocal.map(String.init) ?? "?") → \(request.target):\(remotePort)")
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                Text("Binds to 127.0.0.1 only; nothing is exposed to the network.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Button("Start Forward") { start() }
                    .disabled(busy || parsedLocal == nil)
                    .accessibilityHint(parsedLocal == nil
                        ? "Enter a local port between 1024 and 65535"
                        : "Starts a loopback forward to this service")
            }

            if let error {
                HStack(alignment: .top, spacing: 6) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                        .accessibilityHidden(true)
                    Text(error)
                        .font(.callout)
                        .textSelection(.enabled)
                        .accessibilityLabel("Forward error")
                        .accessibilityValue(error)
                }
            }
            if busy {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Working…").font(.callout)
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel("Forward action in progress")
            }
            Spacer()
            HStack {
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
        }
        .padding(20)
        .frame(width: 480, height: 360)
    }

    private func start() {
        guard let local = parsedLocal, !busy else { return }
        busy = true
        error = nil
        let remote = remotePort
        let target = request.target
        let namespace = request.namespace
        Task {
            let reply = await Reply.request(
                provider,
                ["k8s-forward-start", namespace, target, String(local), String(remote)]
            )
            busy = false
            if let message = reply.error {
                error = message
                AccessibilityNotification.Announcement("Forward failed. \(message)").post()
                return
            }
            let meta = reply.items?.first?.k8s
            let forward = K8sForward(
                localPort: meta?.localPort ?? local,
                remotePort: meta?.remotePort ?? remote,
                target: target,
                namespace: namespace
            )
            if !forwards.contains(where: { $0.localPort == forward.localPort }) {
                forwards.append(forward)
            }
            AccessibilityNotification.Announcement(
                "Forwarding 127.0.0.1:\(forward.localPort) to \(target)").post()
        }
    }

    private func stop(_ forward: K8sForward) {
        guard !busy else { return }
        busy = true
        error = nil
        Task {
            let reply = await Reply.request(
                provider, ["k8s-forward-stop", String(forward.localPort)]
            )
            busy = false
            if let message = reply.error {
                error = message
                AccessibilityNotification.Announcement("Stopping the forward failed. \(message)").post()
                return
            }
            forwards.removeAll { $0.localPort == forward.localPort }
            AccessibilityNotification.Announcement(
                "Stopped forwarding on 127.0.0.1:\(forward.localPort)").post()
        }
    }

    private func copy(_ value: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        AccessibilityNotification.Announcement("Local URL copied").post()
    }
}

// MARK: - Bounded pod logs

/// One-shot `pod-logs` viewer. The engine bounds the output; the sheet adds a
/// search field with an explicit clear button and Copy for the shown text.
struct PodLogSheet: View {
    let target: PodLogTarget
    let provider: Runtime
    @Environment(\.dismiss) private var dismiss

    @State private var text = ""
    @State private var query = ""
    @State private var shown = K8sLogText.result("", query: "")
    @State private var lines = 500
    @State private var busy = false
    @State private var error: String?
    @FocusState private var searchFocused: Bool

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                Image(systemName: "text.alignleft")
                    .font(.title3)
                    .foregroundStyle(.tint)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text(target.pod).font(.headline)
                    Text("namespace \(target.namespace) · bounded pod logs")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Picker("Lines", selection: $lines) {
                    ForEach([100, 500, 1000, 5000], id: \.self) { Text(String($0)).tag($0) }
                }
                .frame(width: 120)
                .accessibilityLabel("Log line limit")
                Button("Refresh") { Task { await load() } }
                    .disabled(busy)
                    .accessibilityHint("Reloads this pod's logs")
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)

            Divider()

            HStack(spacing: 8) {
                TextField("Search logs", text: $query)
                    .textFieldStyle(.roundedBorder)
                    .frame(minWidth: 160, maxWidth: 280)
                    .focused($searchFocused)
                    .accessibilityLabel("Search pod logs")
                if !query.isEmpty {
                    Button {
                        query = ""
                        searchFocused = true
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                    }
                    .buttonStyle(.borderless)
                    .help("Clear the search")
                    .accessibilityLabel("Clear log search")
                    Text("\(shown.matches) matching line\(shown.matches == 1 ? "" : "s")")
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                }
                Spacer()
                if busy {
                    ProgressView().controlSize(.small)
                        .accessibilityLabel("Loading logs")
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 8)

            Divider()

            ScrollView {
                Text(displayText(shown))
                    .font(.system(.body, design: .monospaced))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(8)
            }
            .accessibilityLabel("Log output for pod \(target.pod)")
            .accessibilityValue("\(shown.lines) lines shown")

            Divider()

            HStack(spacing: 10) {
                if let error {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.orange)
                        .accessibilityHidden(true)
                    Text(error)
                        .font(.callout)
                        .lineLimit(2)
                        .textSelection(.enabled)
                        .accessibilityLabel("Log error")
                        .accessibilityValue(error)
                } else {
                    Text("Copy takes exactly the text shown. The engine caps the output.")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button("Copy") { copy(shown.text) }
                    .disabled(shown.text.isEmpty)
                    .keyboardShortcut("c", modifiers: [.command, .shift])
                    .accessibilityHint("Copies the displayed bounded log text")
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
        }
        .frame(width: 780, height: 540)
        .onAppear { shown = K8sLogText.result(text, query: query) }
        .onChange(of: text) { _, newText in
            shown = K8sLogText.result(newText, query: query)
        }
        .onChange(of: query) { _, newQuery in
            shown = K8sLogText.result(text, query: newQuery)
        }
        .task(id: lines) { await load() }
    }

    private func displayText(_ shown: K8sLogText.Result) -> String {
        if !error.isNilOrEmpty { return "" }
        if text.isEmpty { return busy ? "Loading…" : "No log output" }
        if shown.text.isEmpty { return "No lines match “\(query)”." }
        return shown.text
    }

    private func load() async {
        busy = true
        error = nil
        let reply = await Reply.request(
            provider, ["pod-logs", target.namespace, target.pod, "--lines", String(lines)]
        )
        busy = false
        if let message = reply.error {
            error = message
            text = ""
        } else {
            text = reply.output ?? ""
        }
    }

    private func copy(_ value: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        AccessibilityNotification.Announcement("Logs copied").post()
    }
}

private extension Optional where Wrapped == String {
    var isNilOrEmpty: Bool { self?.isEmpty ?? true }
}
