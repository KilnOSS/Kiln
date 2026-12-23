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
        List(selection: $resource) {
            Section("Workspace") {
                ForEach(Resource.allCases) { page in
                    Label(page.rawValue.capitalized, systemImage: page.symbol).tag(page)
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
                    Circle().fill(snapshot?.items == nil ? Color.orange : .green).frame(width: 7, height: 7)
                        .accessibilityHidden(true)
                    Text(snapshot == nil ? "Checking…" : snapshot?.items == nil ? "Unavailable" : "Connected")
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
}

// MARK: - Toolbar

