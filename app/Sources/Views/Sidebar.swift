import SwiftUI
struct Sidebar: View {
    @Binding var resource: Resource
    @Binding var runtime: Runtime
    let snapshot: Reply?
    let busy: Bool
    let onStorage: () -> Void
    let onStart: () -> Void
    let onStop: () -> Void

    var body: some View {
        // Status is read twice below (dot color and label); derive it once.
        let hasItems = snapshot?.items != nil
        let statusText = snapshot == nil ? "Checking…" : hasItems ? "Connected" : "Unavailable"
        let statusColor: Color = hasItems ? .green : .orange
        List(selection: $resource) {
            Section("Workspace") {
                ForEach(Resource.allCases) { page in
                    Label(title(for: page), systemImage: page.symbol).tag(page)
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
                    Text(statusText)
                        .font(.callout).foregroundStyle(.secondary)
                    Spacer()
                    Menu {
                        Button("Storage usage") { onStorage() }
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
        }
    }
}

// MARK: - Toolbar

