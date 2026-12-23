import SwiftUI
import Foundation

/// Native storage breakdown for `disk json`. Read-only: reclaiming space is a
/// destructive flow that needs explicit confirmation, so this sheet reports
/// usage and never prunes.
@MainActor
struct StorageSheet: View {
    let runtime: Runtime
    @Binding var isPresented: Bool

    private enum Phase {
        case loading
        case rows([Item])
        case text(String)
        case failed(String)
    }

    @State private var phase: Phase = .loading
    @State private var reload = UUID()

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            content
            Divider()
            footer
        }
        .padding(20)
        .frame(width: 700, height: 480)
        .task(id: reload) { await load() }
    }

    private var header: some View {
        HStack(spacing: 12) {
            Image(systemName: "internaldrive")
                .font(.title2)
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("Storage").font(.title2.bold())
                Text(runtime.title).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
        }
    }

    @ViewBuilder private var content: some View {
        switch phase {
        case .loading:
            ProgressView("Reading storage usage…")
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .accessibilityLabel("Reading storage usage")
        case .rows(let items):
            storageTable(items)
        case .text(let text):
            VStack(alignment: .leading, spacing: 8) {
                Text("Detailed breakdown unavailable. Showing the runtime's summary.")
                    .font(.caption)
                    .foregroundStyle(.secondary)
                ScrollView([.horizontal, .vertical]) {
                    Text(verbatim: text)
                        .font(.body.monospaced())
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                }
            }
        case .failed(let message):
            ContentUnavailableView {
                Label("Storage unavailable", systemImage: "internaldrive")
            } description: {
                Text(message)
            } actions: {
                Button("Try Again") { reload = UUID() }
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private func storageTable(_ items: [Item]) -> some View {
        let total = items.reduce(UInt64(0)) { $0 + ($1.size ?? 0) }
        let reclaimable = items.reduce(UInt64(0)) { $0 + ($1.reclaimable ?? 0) }
        return VStack(alignment: .leading, spacing: 8) {
            Table(items) {
                TableColumn("Resource") { item in
                    Label(item.name, systemImage: symbol(for: item.key))
                }
                TableColumn("Total") { item in
                    Text(item.total.map { String($0) } ?? "—").monospacedDigit()
                }
                TableColumn("Active") { item in
                    Text(item.active.map { String($0) } ?? "—").monospacedDigit()
                }
                TableColumn("Size") { item in
                    Text(item.sizeText ?? "—").monospacedDigit()
                }
                TableColumn("Reclaimable") { item in
                    Text(item.reclaimableText ?? "—").monospacedDigit()
                }
                TableColumn("Capacity") { item in
                    capacityBar(item, total: total)
                }
            }
            .accessibilityLabel("Storage usage by resource type")
            HStack(spacing: 6) {
                Text("Total").font(.callout.weight(.semibold))
                Spacer()
                Text("\(humanBytes(total)) used · \(humanBytes(reclaimable)) reclaimable")
                    .font(.callout)
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel(
                "Total storage: \(humanBytes(total)) used, \(humanBytes(reclaimable)) reclaimable")
        }
    }

    private func capacityBar(_ item: Item, total: UInt64) -> some View {
        let size = Double(item.size ?? 0)
        let fraction = total == 0 ? 0 : min(1, size / Double(total))
        let percent = Int((fraction * 100).rounded())
        return ProgressView(value: fraction)
            .progressViewStyle(.linear)
            .accessibilityLabel("\(item.name) share of storage")
            .accessibilityValue("\(percent) percent")
    }

    private var footer: some View {
        HStack {
            Button("Refresh", systemImage: "arrow.clockwise") { reload = UUID() }
                .disabled(isLoading)
                .help("Read storage usage again")
            Spacer()
            Button("Done") { isPresented = false }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.cancelAction)
        }
    }

    private var isLoading: Bool {
        if case .loading = phase { return true }
        return false
    }

    private func symbol(for key: String) -> String {
        switch key {
        case "images": "square.3.layers.3d"
        case "containers": "shippingbox"
        case "volumes": "externaldrive"
        default: "internaldrive"
        }
    }

    /// Matches the engine's binary units so the footer and the per-row text
    /// agree.
    private func humanBytes(_ n: UInt64) -> String {
        let units = ["B", "KiB", "MiB", "GiB", "TiB"]
        var value = Double(n)
        var unit = 0
        while value >= 1024, unit + 1 < units.count {
            value /= 1024
            unit += 1
        }
        return unit == 0 ? "\(n) B" : String(format: "%.0f %@", value, units[unit])
    }

    /// Structured rows are preferred; the plain `disk` text is the fallback so
    /// a runtime that cannot produce JSON still shows something useful.
    private func load() async {
        phase = .loading
        let structured = await Reply.request(runtime, ["disk", "json"])
        if Task.isCancelled { return }
        if let items = structured.items, !items.isEmpty {
            phase = .rows(items)
            return
        }
        let plain = await Reply.request(runtime, ["disk"])
        if Task.isCancelled { return }
        if let error = plain.error {
            phase = .failed(error)
        } else {
            phase = .text(plain.output ?? "No output")
        }
    }
}
