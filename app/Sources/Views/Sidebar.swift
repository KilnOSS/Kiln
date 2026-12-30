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
    let starting: Bool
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
        .listStyle(.sidebar)
        .safeAreaInset(edge: .bottom) {
            VStack(alignment: .leading, spacing: 10) {
                Picker("Runtime", selection: $runtime) {
                    ForEach(Runtime.allCases) { provider in
                        Label(provider.title, systemImage: provider == .apple ? "shippingbox" : "desktopcomputer")
                            .tag(provider)
                    }
                }
                    .pickerStyle(.menu)
                    .labelsHidden()
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityLabel("Runtime")
                HStack(spacing: 8) {
                    ZStack {
                        Circle()
                            .fill(statusColor.opacity(0.28))
                            .frame(width: 14, height: 14)
                        Circle()
                            .fill(statusColor)
                            .frame(width: 7, height: 7)
                    }
                    .shadow(color: statusColor.opacity(0.45), radius: 3)
                    .accessibilityHidden(true)
                    Text(status.title)
                        .font(.callout.weight(.medium))
                        .foregroundStyle(.primary.opacity(0.85))
                        .accessibilityLabel("Provider status: \(status.title)")
                    Spacer()
                    Button("Open Ports", systemImage: "network") { onOpenPorts() }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.borderless)
                        .help("Show listening ports on this Mac")
                    runtimeMenu(status: status)
                }
            }.modifier(GlassFooter())
        }
        .navigationSplitViewColumnWidth(min: 210, ideal: 230)
        .disabled(busy)
    }

    private func runtimeMenu(status: ProviderStatus) -> some View {
        Menu {
            Button("Storage Usage", systemImage: "internaldrive", action: onStorage)
            Button("Open Ports", systemImage: "network", action: onOpenPorts)
            if runtime == .docker {
                Section("Docker") {
                    Button("Open Guest Shell", systemImage: "terminal", action: onGuestShell)
                    Button("Start Docker Socket", systemImage: "play", action: onSocket)
                    Button("Stop Docker Socket", systemImage: "stop", action: onSocketStop)
                    Button("Create Docker Context", systemImage: "plus.square", action: onCreateDockerContext)
                }
                Section("Kubernetes") {
                    Button("Start Kubernetes", systemImage: "play", action: onK8sStart)
                    Button("Stop Kubernetes", systemImage: "stop", action: onK8sStop)
                }
            }
            Section("Maintenance") {
                Button("Trim Disk", systemImage: "internaldrive", action: onTrim)
                Button("Clean Share Cache", systemImage: "folder", action: onCleanShares)
            }
            Divider()
            if status == .connected {
                Button("Stop Runtime…", systemImage: "poweroff", role: .destructive, action: onStop)
            } else if starting {
                Button("Starting Runtime…", systemImage: "hourglass") {}
                    .disabled(true)
            } else {
                Button("Start Runtime", systemImage: "power", action: onStart)
            }
        } label: {
            Label("Runtime Actions", systemImage: "ellipsis.circle")
                .labelStyle(.iconOnly)
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .help("Manage \(runtime.title)")
        .accessibilityLabel("Runtime actions")
        .accessibilityHint("Manage storage and services, or start or stop \(runtime.title)")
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

