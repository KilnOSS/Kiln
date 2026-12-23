import SwiftUI
struct WorkspaceToolbar: View {
    let busy: Bool
    let resource: Resource
    let runtime: Runtime
    let hasSnapshot: Bool
    let reduceMotion: Bool
    let onUsage: () -> Void
    let onRefresh: () -> Void
    let onCompose: () -> Void
    let onNew: () -> Void
    let onPalette: () -> Void

    var body: some View {
        // Conditions and the help string were rebuilt for each control on every
        // pass; they are constant for a given resource/runtime.
        let isContainers = resource == .containers
        let isDocker = runtime == .docker
        let newHelp: String = switch resource {
        case .networks, .volumes: "Create a \(resource.rawValue.dropLast())"
        default: "Create a container (⌘N)"
        }
        if busy {
            if reduceMotion {
                Text("Working…")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .accessibilityLabel("Working")
            } else {
                ProgressView().controlSize(.small)
                    .accessibilityLabel("Working")
            }
        }
        if isContainers {
            Button("Resource snapshot", systemImage: "gauge.with.dots.needle.67percent") { onUsage() }
                .disabled(busy || !hasSnapshot)
                .help("Show live resource usage for running containers")
        }
        Button("Commands", systemImage: "command") { onPalette() }
            .disabled(busy)
            .help("Search every command (⌘K)")
            .accessibilityLabel("Command palette")
        Button("Refresh", systemImage: "arrow.clockwise") { onRefresh() }
            .disabled(busy)
            .help("Reload this list (⌘R)")
        if isDocker {
            Button("Compose", systemImage: "square.stack.3d.up") { onCompose() }
                .disabled(busy || !hasSnapshot)
                .help("Run a Docker Compose file in the VM")
        }
        Button("New", systemImage: "plus") { onNew() }
            .disabled(busy || !hasSnapshot)
            .help(newHelp)
    }
}

// MARK: - Content states

