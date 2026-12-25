import SwiftUI

struct ContainerDashboard: View {
    let runtime: Runtime
    let item: Item

    @Environment(\.dismiss) private var dismiss
    @State private var stats: ContainerDashboardStats?
    @State private var error: String?

    private let columns = [GridItem(.flexible()), GridItem(.flexible())]

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text(item.name).font(.title2.bold())
                    Text(runtime.title + " container")
                        .font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            if let error {
                ContentUnavailableView(
                    "Metrics unavailable",
                    systemImage: "exclamationmark.triangle",
                    description: Text(error)
                )
            } else {
                LazyVGrid(columns: columns, alignment: .leading, spacing: 12) {
                    metric("CPU", value: stats?.cpu ?? "Sampling…",
                           symbol: "cpu")
                    metric("Memory", value: stats?.memory ?? "Sampling…",
                           symbol: "memorychip")
                    metric("Network received", value: stats?.networkRx ?? "—",
                           symbol: "arrow.down.circle")
                    metric("Network sent", value: stats?.networkTx ?? "—",
                           symbol: "arrow.up.circle")
                    metric("Processes", value: stats?.processes ?? "—",
                           symbol: "list.number")
                    metric("Health", value: stats?.health ?? "Not reported",
                           symbol: "heart.text.square")
                    metric("Restarts", value: stats?.restartCount.map(String.init) ?? "Not reported",
                           symbol: "arrow.clockwise")
                }
            }
            Text("Samples every 2 seconds while this dashboard is open. Network values are the runtime-reported totals.")
                .font(.caption).foregroundStyle(.secondary)
        }
        .padding(20)
        .frame(minWidth: 620, minHeight: 300)
        .task {
            while !Task.isCancelled {
                let reply = await Reply.request(runtime, ["dashboard", item.key])
                guard !Task.isCancelled else { break }
                if let failure = reply.error {
                    error = failure
                } else if let output = reply.output,
                          let parsed = ContainerDashboardStats.parse(output) {
                    if stats != parsed { stats = parsed }
                    if error != nil { error = nil }
                } else {
                    error = "The runtime returned an unsupported metrics response."
                }
                do {
                    try await Task.sleep(for: .seconds(2))
                } catch is CancellationError {
                    break
                } catch {
                    self.error = error.localizedDescription
                    break
                }
            }
        }
    }

    private func metric(_ title: String, value: String, symbol: String) -> some View {
        HStack(spacing: 10) {
            Image(systemName: symbol)
                .font(.title3)
                .foregroundStyle(.tint)
                .frame(width: 28)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(title).font(.caption).foregroundStyle(.secondary)
                Text(value).font(.headline.monospaced()).lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }
            Spacer(minLength: 0)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary, in: RoundedRectangle(cornerRadius: 10))
        .accessibilityElement(children: .combine)
    }
}
