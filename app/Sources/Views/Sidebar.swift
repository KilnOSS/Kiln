import SwiftUI
struct Sidebar: View {
    @Binding var resource: Resource
    @Binding var runtime: Runtime
    let snapshot: Reply?
    let busy: Bool
    let onStorage: () -> Void
    let onOpenPorts: () -> Void
    let onSocket: () -> Void
    let onSocketStop: () -> Void
    let onCreateDockerContext: () -> Void
    let onGuestShell: () -> Void
    let onTrim: () -> Void
    let onCleanShares: () -> Void
    let onK8sStart: () -> Void
    let onK8sStop: () -> Void
    let onStart: () -> Void
    let onStop: () -> Void

    var body: some View {
        // Status is read twice below (dot color and label); derive it once.
        // It comes only from the last reply, so there is no polling.
        let status = ProviderStatus(runtime: runtime, reply: snapshot)
        let statusColor: Color = switch status {
        case .connected: .green
        case .checking: .gray
        case .vmStopped, .sshRefused, .failed: .orange
        }
        List(selection: $resource) {
            Section("Workspace") {
                ForEach(Resource.allCases.filter { !$0.isKubernetes }) { page in
                    Label(title(for: page), systemImage: page.symbol).tag(page)
                }
            }
            if runtime == .docker {
                Section("Kubernetes") {
                    ForEach(Resource.allCases.filter(\.isKubernetes)) { page in
                        Label(title(for: page), systemImage: page.symbol).tag(page)
                    }
                }
            }
        }
        .safeAreaInset(edge: .bottom) {
            VStack(alignment: .leading, spacing: 10) {
                Picker("Runtime", selection: $runtime) {
                    ForEach(Runtime.allCases) { Text($0.title).tag($0) }
                }.labelsHidden().frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityLabel("Runtime")
                HStack {
                    Circle().fill(statusColor).frame(width: 7, height: 7)
                        .accessibilityHidden(true)
                    Text(status.title)
                        .font(.callout).foregroundStyle(.secondary)
                        .accessibilityLabel("Provider status: \(status.title)")
                    Spacer()
                    Menu {
                        Button("Storage usage") { onStorage() }
                        Button("Open Ports") { onOpenPorts() }
                        if runtime == .docker {
                            Divider()
                            Button("Start Docker socket") { onSocket() }
                            Button("Stop Docker socket") { onSocketStop() }
                            Button("Create Docker context") { onCreateDockerContext() }
                            Button("Open guest shell") { onGuestShell() }
                            Button("Trim disk") { onTrim() }
                            Button("Clean share cache") { onCleanShares() }
                            Divider()
                            Button("Start Kubernetes") { onK8sStart() }
                            Button("Stop Kubernetes") { onK8sStop() }
                        }
                        Divider()
                        Button("Start runtime") { onStart() }
                        Button("Stop runtime", role: .destructive) { onStop() }
                    } label: { Image(systemName: "power") }
                    .menuStyle(.borderlessButton).fixedSize()
                    .help("Runtime actions")
                    .accessibilityLabel("Runtime actions")
                    .accessibilityHint("Start or stop \(runtime.title)")
                }
            }.modifier(GlassFooter())
        }
        .navigationSplitViewColumnWidth(min: 190, ideal: 205)
        .disabled(busy)
    }

    /// Literal titles instead of `rawValue.capitalized`, which is locale-aware
    /// and allocates on every row of every body pass.
    private func title(for page: Resource) -> String {
        switch page {
        case .containers: "Containers"
        case .images: "Images"
        case .volumes: "Volumes"
        case .networks: "Networks"
        case .pods: "Pods"
        case .services: "Services"
        case .machines: "Machines"
        }
    }
}

// MARK: - Toolbar

