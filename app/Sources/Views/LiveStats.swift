import SwiftUI
struct LiveStats: View {
    let runtime: Runtime
    let item: Item
    @Environment(\.dismiss) private var dismiss
    @State private var text = "Sampling…"

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(item.name).font(.headline)
                Spacer()
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
            }
            ScrollView([.horizontal, .vertical]) {
                Text(verbatim: text).font(.body.monospaced()).textSelection(.enabled)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
            Text("Updates every 2 seconds while this window is open.")
                .font(.caption).foregroundStyle(.secondary)
        }
        .padding(20).frame(width: 620, height: 320)
        .task {
            while !Task.isCancelled {
                let reply = await Reply.request(runtime, ["stats", item.key])
                if Task.isCancelled { break }
                let next = reply.error ?? reply.output ?? "No output"
                // Stats text is often identical between samples; assigning it
                // anyway would invalidate the body every 2 seconds.
                if next != text { text = next }
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }
}

// MARK: - Menu commands

