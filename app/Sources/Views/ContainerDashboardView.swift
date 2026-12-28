import SwiftUI
import Charts

struct ContainerDashboard: View {
    let runtime: Runtime
    let item: Item

    @Environment(\.dismiss) private var dismiss
    @State private var stats: ContainerDashboardStats?
    @State private var error: String?

    @State private var history: [Sample] = []
    @State private var visible = false

    private struct SamplingID: Equatable {
        let runtime: Runtime
        let key: String
        let visible: Bool
    }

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
                           symbol: "cpu", series: \.cpu)
                    metric("Memory", value: stats?.memory ?? "Sampling…",
                           symbol: "memorychip", series: \.memory)
                    metric("Network received", value: stats?.networkRx ?? "—",
                           symbol: "arrow.down.circle", series: \.received)
                    metric("Network sent", value: stats?.networkTx ?? "—",
                           symbol: "arrow.up.circle", series: \.sent)
                    metric("Processes", value: stats?.processes ?? "—",
                           symbol: "list.number")
                    metric("Health", value: stats?.health ?? "Not reported",
                           symbol: "heart.text.square")
                    metric("Restarts", value: stats?.restartCount.map(String.init) ?? "Not reported",
                           symbol: "arrow.clockwise")
                }
            }
            Text("Samples every 2 seconds while visible. Charts show the last 30 samples. Network values are the runtime-reported totals.")
                .font(.caption).foregroundStyle(.secondary)
        }
        .padding(20)
        .frame(minWidth: 620, minHeight: 300)
        .background(WindowVisibility(visible: $visible))
        .task(id: SamplingID(runtime: runtime, key: item.key, visible: visible)) {
            history.removeAll(keepingCapacity: true)
            stats = nil
            error = nil
            guard visible else { return }
            while !Task.isCancelled {
                let reply = await Reply.request(runtime, ["dashboard", item.key])
                guard !Task.isCancelled else { break }
                if let failure = reply.error {
                    error = failure
                } else if let output = reply.output,
                          let parsed = ContainerDashboardStats.parse(output) {
                    if history.count >= 30 { history.removeFirst() }
                    history.append(Sample(parsed))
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

    private func metric(
        _ title: String, value: String, symbol: String,
        series: KeyPath<Sample, Double?>? = nil
    ) -> some View {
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
            if let series {
                Chart(history) { sample in
                    if let amount = sample[keyPath: series] {
                        LineMark(
                            x: .value("Time", sample.id),
                            y: .value(title, amount)
                        )
                        .symbol(.circle)
                        .symbolSize(6)
                    }
                }
                .chartXAxis(.hidden)
                .chartYAxis(.hidden)
                .frame(width: 80, height: 34)
                .accessibilityHidden(true)
            }
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary, in: RoundedRectangle(cornerRadius: 10))
        .accessibilityElement(children: .combine)
    }
}

private struct Sample: Identifiable {
    let id = Date()
    let cpu, memory, received, sent: Double?

    init(_ stats: ContainerDashboardStats) {
        cpu = Self.amount(stats.cpu, units: ["%": 1, "ms": 0.001, "s": 1])
        memory = Self.amount(stats.memory, units: Self.bytes)
        received = Self.amount(stats.networkRx, units: Self.bytes)
        sent = Self.amount(stats.networkTx, units: Self.bytes)
    }

    private static let bytes: [String: Double] = [
        "b": 1, "kb": 1e3, "mb": 1e6, "gb": 1e9, "tb": 1e12,
        "kib": 1024, "mib": 1048576, "gib": 1073741824, "tib": 1099511627776
    ]

    private static func amount(_ text: String?, units: [String: Double]) -> Double? {
        guard let raw = text?.prefix(while: { $0 != "/" })
            .trimmingCharacters(in: .whitespaces) else { return nil }
        let number = raw.prefix { $0.isNumber || $0 == "." }
        let unit = raw.dropFirst(number.count).trimmingCharacters(in: .whitespaces).lowercased()
        guard let value = Double(number), let multiplier = units[unit] else { return nil }
        let result = value * multiplier
        return result.isFinite ? result : nil
    }
}

private struct WindowVisibility: NSViewRepresentable {
    @Binding var visible: Bool

    func makeNSView(context: Context) -> Observer {
        let observer = Observer()
        observer.visibility = $visible
        return observer
    }

    func updateNSView(_ nsView: Observer, context: Context) {}

    final class Observer: NSView {
        var visibility: Binding<Bool>?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            NotificationCenter.default.removeObserver(self, name: NSWindow.didChangeOcclusionStateNotification, object: nil)
            if let window {
                NotificationCenter.default.addObserver(
                    self, selector: #selector(refresh(_:)),
                    name: NSWindow.didChangeOcclusionStateNotification, object: window
                )
            }
            refresh(nil)
        }

        @objc private func refresh(_ notification: Notification?) {
            Task { @MainActor [weak self] in
                guard let self else { return }
                visibility?.wrappedValue = window?.occlusionState.contains(.visible) == true
            }
        }
    }
}
