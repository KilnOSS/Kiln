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

    var body: some View {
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
        if resource == .containers {
            Button("Resource snapshot", systemImage: "gauge.with.dots.needle.67percent") { onUsage() }
                .disabled(busy || !hasSnapshot)
                .help("Show live resource usage for running containers")
        }
        Button("Refresh", systemImage: "arrow.clockwise") { onRefresh() }
            .disabled(busy)
            .help("Reload this list (⌘R)")
        if runtime == .docker {
            Button("Compose", systemImage: "square.stack.3d.up") { onCompose() }
                .disabled(busy || !hasSnapshot)
                .help("Run a Docker Compose file in the VM")
        }
        Button("New", systemImage: "plus") { onNew() }
            .disabled(busy || !hasSnapshot)
            .help(resource == .networks || resource == .volumes ? "Create a \(resource.rawValue.dropLast())" : "Create a container (⌘N)")
    }
}

// MARK: - Content states

