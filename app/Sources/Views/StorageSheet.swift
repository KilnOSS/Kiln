import AppKit
import SwiftUI
import Foundation

/// Native storage breakdown for `disk` and `disk json`. Docker reclaim actions
/// are destructive flows that require explicit confirmation.
@MainActor
struct StorageSheet: View {
    let runtime: Runtime
    @Binding var isPresented: Bool

    private enum Phase {
        case loading
        case rows([Item])
        case text(String)
        case empty
        case failed(String)
    }

    @State private var phase: Phase = .loading
    @State private var reload = UUID()
    @State private var confirmPrune = false
    @State private var confirmBuildCache = false
    @State private var pruneKind: ResourcePruneKind?
    @State private var pruning = false
    /// Largest resources first is the useful default; any column with a sort
    /// value becomes clickable in the table header.
    @State private var sortOrder = [KeyPathComparator(\Item.sortSize, order: .reverse)]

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
        .confirmationDialog(
            runtime == .apple
                ? "Prune unused Apple Container resources?"
                : "Prune unused Docker resources?",
            isPresented: $confirmPrune,
            titleVisibility: .visible
        ) {
            Button("Prune Resources", role: .destructive) { prune(["prune"]) }
        } message: {
            Text("This removes stopped containers, unused networks, unused images and anonymous volumes.")
        }
        .confirmationDialog(
            runtime == .apple
                ? "Prune Apple Container build cache?"
                : "Prune Docker build cache?",
            isPresented: $confirmBuildCache,
            titleVisibility: .visible
        ) {
            Button("Prune Build Cache", role: .destructive) {
                prune(["prune-build-cache"])
            }
        } message: {
            Text(runtime == .apple
                 ? "This deletes the shared builder container and its build cache. The builder is recreated on the next build."
                 : "This removes Docker build cache entries. Running builds are not affected.")
        }
        .confirmationDialog(
            pruneKind?.confirmationTitle ?? "Prune unused resources?",
            isPresented: Binding(
                get: { pruneKind != nil },
                set: { if !$0 { pruneKind = nil } }
            ),
            titleVisibility: .visible
        ) {
            if let kind = pruneKind {
                Button(kind.buttonTitle, role: .destructive) {
                    pruneKind = nil
                    prune(["prune-resource", kind.rawValue])
                }
            }
            Button("Cancel", role: .cancel) { pruneKind = nil }
        } message: {
            if let kind = pruneKind {
                Text(kind.message)
            }
        }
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
        case .empty:
            emptyState
        case .failed(let message):
            ContentUnavailableView {
                Label("Storage unavailable", systemImage: "internaldrive")
            } description: {
                Text(message)
            } actions: {
                Button("Try Again") { reload = UUID() }
                    .accessibilityLabel("Try reading storage usage again")
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
        }
    }

    private var emptyState: some View {
        ContentUnavailableView {
            Label("No storage data", systemImage: "internaldrive")
        } description: {
            Text("This runtime reported nothing to measure.")
        } actions: {
            Button("Refresh") { reload = UUID() }
                .accessibilityLabel("Refresh storage usage")
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    @ViewBuilder private func storageTable(_ items: [Item]) -> some View {
        if items.isEmpty {
            emptyState
        } else {
            let total = items.reduce(UInt64(0)) { $0 + ($1.size ?? 0) }
            let reclaimable = items.reduce(UInt64(0)) { $0 + ($1.reclaimable ?? 0) }
            VStack(alignment: .leading, spacing: 8) {
                Table(items.sorted(using: sortOrder), sortOrder: $sortOrder) {
                    TableColumn("Resource", value: \.name) { item in
                        Label(item.name, systemImage: symbol(for: item.key))
                    }
                    TableColumn("Total") { item in
                        Text(item.total.map { String($0) } ?? "—").monospacedDigit()
                    }
                    TableColumn("Active") { item in
                        Text(item.active.map { String($0) } ?? "—").monospacedDigit()
                    }
                    TableColumn("Size", value: \.sortSize) { item in
                        Text(item.sizeText ?? humanBytes(item.size ?? 0)).monospacedDigit()
                    }
                    TableColumn("Reclaimable", value: \.sortReclaimable) { item in
                        Text(item.reclaimableText ?? humanBytes(item.reclaimable ?? 0))
                            .monospacedDigit()
                    }
                    TableColumn("Capacity") { item in
                        capacityBar(item, total: total)
                    }
                }
                .tableStyle(.inset(alternatesRowBackgrounds: true))
                .accessibilityLabel("Storage usage by resource type")
                totalRow(total: total, reclaimable: reclaimable)
            }
        }
    }

    private func capacityBar(_ item: Item, total: UInt64) -> some View {
        let size = Double(item.size ?? 0)
        let fraction = total == 0 ? 0 : min(1, size / Double(total))
        let percent = Int((fraction * 100).rounded())
        return capacityBar(
            fraction: fraction,
            label: "\(item.name) share of storage",
            value: "\(percent) percent")
    }

    private func capacityBar(fraction: Double, label: String, value: String) -> some View {
        ProgressView(value: min(1, max(0, fraction)))
            .progressViewStyle(.linear)
            .accessibilityLabel(label)
            .accessibilityValue(value)
    }

    private func totalRow(total: UInt64, reclaimable: UInt64) -> some View {
        let fraction = total == 0 ? 0 : min(1, Double(reclaimable) / Double(total))
        let percent = Int((fraction * 100).rounded())
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text("Total").font(.callout.weight(.semibold))
                Spacer()
                Text("\(humanBytes(total)) used")
                    .font(.callout)
                    .monospacedDigit()
                Text("·").foregroundStyle(.secondary)
                Text("\(humanBytes(reclaimable)) reclaimable")
                    .font(.callout)
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
            }
            HStack(spacing: 8) {
                capacityBar(
                    fraction: fraction,
                    label: "Total storage",
                    value: "\(humanBytes(total)) used, \(percent) percent reclaimable")
                Text("\(percent)%")
                    .font(.caption)
                    .monospacedDigit()
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
            }
        }
        .padding(.top, 2)
        .accessibilityElement(children: .contain)
    }

    private var footer: some View {
        HStack(spacing: 12) {
            Button("Refresh", systemImage: "arrow.clockwise") { reload = UUID() }
                .disabled(isLoading)
                .help("Read storage usage again")
                .accessibilityLabel("Refresh storage usage")
            Button("Copy Summary", systemImage: "doc.on.doc") { copySummary() }
                .disabled(copyableSummary == nil)
                .help("Copy the storage summary to the clipboard")
                .accessibilityLabel("Copy storage summary")
            Menu("Prune", systemImage: "trash") {
                ForEach(ResourcePruneKind.allCases) { kind in
                    Button("\(kind.title)…", role: .destructive) { pruneKind = kind }
                }
                Divider()
                Button("Unused Resources…", role: .destructive) { confirmPrune = true }
                Button("Build Cache…", role: .destructive) { confirmBuildCache = true }
            }
            .disabled(pruning)
            .help("Remove unused resources from \(runtime.title)")
            Spacer()
            Button("Done") { isPresented = false }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.cancelAction)
                .accessibilityLabel("Close storage")
        }
    }

    private var isLoading: Bool {
        if case .loading = phase { return true }
        return false
    }

    private var copyableSummary: String? {
        switch phase {
        case .rows(let items): summary(items)
        case .text(let text): text
        case .loading, .empty, .failed: nil
        }
    }

    private func summary(_ items: [Item]) -> String {
        let total = items.reduce(UInt64(0)) { $0 + ($1.size ?? 0) }
        let reclaimable = items.reduce(UInt64(0)) { $0 + ($1.reclaimable ?? 0) }
        var lines = [
            "Storage · \(runtime.title)",
            "Used: \(humanBytes(total))",
            "Reclaimable: \(humanBytes(reclaimable))",
        ]
        for item in items.sorted(using: sortOrder) {
            let size = item.sizeText ?? humanBytes(item.size ?? 0)
            let reclaim = item.reclaimableText ?? humanBytes(item.reclaimable ?? 0)
            lines.append("• \(item.name): \(size) used, \(reclaim) reclaimable")
        }
        return lines.joined(separator: "\n")
    }

    private func copySummary() {
        guard let text = copyableSummary else { return }
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(text, forType: .string)
    }

    private func prune(_ args: [String]) {
        guard !pruning else { return }
        pruning = true
        Task {
            let reply = await Reply.request(
                runtime,
                args,
                timeout: Reply.actionTimeout
            )
            pruning = false
            if let error = reply.error {
                phase = .failed(error)
            } else {
                reload = UUID()
            }
        }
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
    /// a runtime that cannot produce JSON still shows something useful. When
    /// neither form has anything to say the sheet shows an explicit empty
    /// state instead of the literal "No output".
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
        } else if let output = plain.output,
                  !output.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            phase = .text(output)
        } else {
            phase = .empty
        }
    }
}

private extension Item {
    /// Non-optional numeric keys so the table can sort size and reclaimable
    /// columns while missing values sink to the bottom.
    var sortSize: UInt64 { size ?? 0 }
    var sortReclaimable: UInt64 { reclaimable ?? 0 }
}
