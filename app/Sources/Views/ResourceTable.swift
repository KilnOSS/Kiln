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
        let sourceTitle = resource.source
        let detailTitle = isContainers ? "Address / Ports" : "Details"
        let actionsHint = "Start, stop, inspect or view logs for this \(resource.rawValue.dropLast())"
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
            if let row = rows.first(where: { ids.contains($0.id) }) {
                contextMenu(row)
            }
        } primaryAction: { ids in
            guard let row = rows.first(where: { ids.contains($0.id) }) else { return }
            onPrimary(row)
        }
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

