import SwiftUI
struct WorkspaceToolbar: View {
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    let busy: Bool
    let resource: Resource
    let runtime: Runtime
    let hasSnapshot: Bool
    let reduceMotion: Bool
    let onUsage: () -> Void
    let onRefresh: () -> Void
    let onCompose: () -> Void
    let onDevContainer: () -> Void
    let onQuickDatabase: () -> Void
    let onNew: () -> Void
    let onMachineImport: () -> Void
    let onContainerFilesystemImport: () -> Void
    let selectedContainerCount: Int
    let onBatchAction: (String) -> Void
    let onPalette: () -> Void
    let onLoadImage: () -> Void

    var body: some View {
        // Conditions and the help string were rebuilt for each control on every
        // pass; they are constant for a given resource/runtime.
        let isContainers = resource == .containers
        let newHelp: String = switch resource {
        case .networks, .volumes: "Create a \(resource.rawValue.dropLast())"
        case .pods, .services: "Kubernetes resources are created with kubectl"
        case .machines: "Create a Linux machine (⌘N)"
        default: "Create a container (⌘N)"
        }
        if busy {
            if reduceMotion {
                Text("Working…")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 6)
                    .accessibilityLabel("Working")
            } else {
                ProgressView()
                    .controlSize(.small)
                    .frame(width: 24, height: 24)
                    .padding(.leading, 6)
                    .accessibilityLabel("Working")
            }
        }
        if isContainers {
            Button("Resource snapshot", systemImage: "gauge.with.dots.needle.67percent") { onUsage() }
                .disabled(busy || !hasSnapshot)
                .help("Show live resource usage for running containers")
            Button("Quick Database", systemImage: "cylinder.split.1x2") { onQuickDatabase() }
                .disabled(busy || !hasSnapshot)
                .help("Start PostgreSQL, MySQL, MariaDB, MongoDB, Redis, or Valkey with persistent storage")
            if runtime == .docker {
                Button("Import FS", systemImage: "shippingbox") { onContainerFilesystemImport() }
                    .disabled(busy)
                    .help("Import a container filesystem tar as a Docker image")
            }
            if selectedContainerCount > 1 {
                Menu("Batch (\(selectedContainerCount))", systemImage: "checklist") {
                    Button("Start Selected") { onBatchAction("start") }
                    Button("Stop Selected") { onBatchAction("stop") }
                    Button("Restart Selected") { onBatchAction("restart") }
                    Divider()
                    Button("Remove Selected…", role: .destructive) {
                        onBatchAction("delete")
                    }
                }
                .disabled(busy)
                .help("Apply a lifecycle action to \(selectedContainerCount) selected containers")
            }
        }
        if resource == .images {
            Button("Load Image", systemImage: "square.and.arrow.down") { onLoadImage() }
                .disabled(busy)
                .help("Load an image archive (tar) into this runtime")
        }
        Button("Commands", systemImage: "command") { onPalette() }
            .disabled(busy)
            .help("Search every command (⌘K)")
            .accessibilityLabel("Command palette")
        Button("Refresh", systemImage: "arrow.clockwise") { onRefresh() }
            .disabled(busy)
            .help("Reload this list (⌘R)")
        if !resource.isKubernetes {
            // Machines have their own create sheet and no Compose concept.
            if resource != .machines {
                Button("Compose", systemImage: "square.stack.3d.up") { onCompose() }
                    .disabled(busy || !hasSnapshot)
                    .help(runtime == .docker ? "Run a Compose file in the Docker VM" : "Run a Compose project with Apple Container")
                if resource == .containers {
                    Button("Dev Container…", systemImage: "chevron.left.forwardslash.chevron.right") { onDevContainer() }
                        .disabled(busy || !hasSnapshot)
                        .help("Preview or start a Dev Container workspace (Apple Container by default)")
                        .accessibilityHint("Opens the Dev Container sheet; Docker VM is used only if chosen there")
                }
            } else {
                Button("Import", systemImage: "square.and.arrow.down") { onMachineImport() }
                    .disabled(busy)
                    .help("Import a portable Linux machine package")
            }
            newButton
                .disabled(busy || !hasSnapshot)
                .help(newHelp)
                .accessibilityLabel(newHelp.replacingOccurrences(of: " (⌘N)", with: ""))
        }
    }

    @ViewBuilder
    private var newButton: some View {
        let button = Button("New", systemImage: "plus", action: onNew)
        if #available(macOS 26, *), !reduceTransparency {
            button.buttonStyle(.glassProminent)
        } else {
            button.buttonStyle(.borderedProminent)
        }
    }
}
