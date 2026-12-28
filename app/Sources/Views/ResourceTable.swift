import AppKit
import SwiftUI
struct ResourceTable<RowMenu: View, ContextMenu: View>: View {
    let rows: [Row]
    let resource: Resource
    @Binding var selection: Set<Item.ID>
    let sortOrder: Binding<[KeyPathComparator<Row>]>
    let differentiateWithoutColor: Bool
    let onDelete: () -> Void
    let onRunImage: (Row) -> Void
    let onPrimary: (Row) -> Void
    let rowMenu: (Row) -> RowMenu
    let contextMenu: (Row) -> ContextMenu

    var body: some View {
        // Derived once per pass instead of once per visible row.
        let isContainers = resource == .containers
        let isImages = resource == .images
        let isPods = resource == .pods
        let isNetworks = resource == .networks
        let sourceTitle = resource.source
        let detailTitle = isContainers ? "Address / Ports" : "Details"
        let actionsHint = isNetworks
            ? "Connect, disconnect, inspect or remove this network"
            : "Start, stop, inspect or view logs for this \(resource.rawValue.dropLast())"
        Table(rows, selection: $selection, sortOrder: sortOrder) {
            TableColumn("Name", value: \.name) { row in
                NameCell(row: row, differentiateWithoutColor: differentiateWithoutColor)
                    .equatable()
            }
            TableColumn(sourceTitle, value: \.source)
            TableColumn(detailTitle, value: \.detail) { row in
                DetailCell(row: row, isContainers: isContainers).equatable()
            }
            TableColumn("Actions") { row in
                if row.isPending {
                    // Scoped progress: only the affected row shows it.
                    ProgressView()
                        .controlSize(.small)
                        .accessibilityLabel(row.state)
                } else if isContainers {
                    Menu {
                        rowMenu(row)
                    } label: { Image(systemName: "ellipsis.circle") }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .accessibilityLabel("Actions for \(row.name)")
                    .accessibilityHint(actionsHint)
                } else if isPods {
                    Button("Logs") { onPrimary(row) }
                    .accessibilityLabel("Logs for pod \(row.name)")
                } else if isNetworks {
                    Menu {
                        rowMenu(row)
                    } label: { Image(systemName: "ellipsis.circle") }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .accessibilityLabel("Actions for network \(row.name)")
                    .accessibilityHint(actionsHint)
                } else if resource == .services {
                    Menu {
                        rowMenu(row)
                    } label: { Image(systemName: "ellipsis.circle") }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .accessibilityLabel("Actions for service \(row.name)")
                    .accessibilityHint("Forward a port, copy the address or stop a forward")
                } else if isImages {
                    Button("Run") { onRunImage(row) }
                }
            }.width(56)
        }
        .tableStyle(.inset(alternatesRowBackgrounds: true))
        .onDeleteCommand { onDelete() }
        .contextMenu(forSelectionType: Item.ID.self) { ids in
            if ids.count == 1, let row = rows.first(where: { ids.contains($0.id) }) {
                contextMenu(row)
            }
            if !ids.isEmpty {
                if ids.count > 1 || !isContainers {
                    Button(ids.count == 1 ? "Copy ID" : "Copy IDs") {
                        copyRows(ids) { $0.item.key }
                    }
                }
                if ids.count > 1 || (!isPods && resource != .services) {
                    Button(ids.count == 1 ? "Copy Name" : "Copy Names") {
                        copyRows(ids) { $0.name }
                    }
                }
                Button("Copy Details") {
                    copyRows(ids) { row in
                        [row.name, row.item.key, row.state, row.source, row.detail]
                            .map { $0.components(separatedBy: .newlines.union(.init(charactersIn: "\t"))).joined(separator: " ") }
                            .joined(separator: "\t")
                    }
                }
            }
        } primaryAction: { ids in
            guard let row = rows.first(where: { ids.contains($0.id) }) else { return }
            onPrimary(row)
        }
    }

    private func copyRows(_ ids: Set<Item.ID>, format: (Row) -> String) {
        // Keep the table's sort order and exclude hidden or stale selections.
        let text = rows.compactMap { ids.contains($0.id) ? format($0) : nil }
            .joined(separator: "\n")
        guard !text.isEmpty else { return }
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(text, forType: .string)
    }
}

// MARK: - Equatable cells

/// The name cell is the most expensive one (status indicator, project and
/// limits). Equatable lets SwiftUI skip its body when the row is unchanged.
private struct NameCell: View, Equatable {
    let row: Row
    let differentiateWithoutColor: Bool

    var body: some View {
        HStack {
            if !row.state.isEmpty {
                StatusIndicator(running: row.running, state: row.state, useSymbol: differentiateWithoutColor)
            }
            VStack(alignment: .leading, spacing: 1) {
                Text(row.name).fontWeight(.medium).lineLimit(1).help(row.name)
                    .accessibilityLabel(row.name)
                    .accessibilityValue(row.state.isEmpty ? "Unknown state" : row.state)
                if let project = row.item.project, !project.isEmpty, !row.isPending {
                    Text("Compose · \(project)")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .accessibilityLabel("Compose project \(project)")
                }
                if let limits = row.limits, !limits.isEmpty, !row.isPending {
                    Text(limits).font(.caption).foregroundStyle(.secondary)
                }
                if row.isPending {
                    Text(row.state).font(.caption).foregroundStyle(.secondary)
                }
            }
        }
    }
}

/// Address/ports cell: plain text for most resources, clickable loopback
/// links for containers. Equatable for the same reason as `NameCell`.
private struct DetailCell: View, Equatable {
    let row: Row
    let isContainers: Bool

    var body: some View {
        if isContainers {
            // Both providers fill `detail` with their published-port text.
            // Apple also reports loopback host ports, which become clickable;
            // Docker rows keep the plain text.
            VStack(alignment: .leading, spacing: 2) {
                if !row.detail.isEmpty {
                    Text(row.detail)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(row.detail)
                        .accessibilityLabel("Address or published ports: \(row.detail)")
                }
                if !row.portLinks.isEmpty {
                    HStack(spacing: 8) {
                        ForEach(row.portLinks) { link in
                            Link(destination: link.url) {
                                Label("localhost:\(link.port)", systemImage: "arrow.up.forward.square")
                                    .font(.caption)
                            }
                            .help("Open http://127.0.0.1:\(link.port)")
                            .accessibilityLabel("Open localhost port \(link.port)")
                        }
                    }
                }
            }
        } else {
            Text(row.detail)
        }
    }
}

// MARK: - Sheets

