import SwiftUI
struct ResourceTable<RowMenu: View, ContextMenu: View>: View {
    let rows: [Row]
    let resource: Resource
    @Binding var selection: Item.ID?
    let sortOrder: Binding<[KeyPathComparator<Row>]>
    let busy: Bool
    let differentiateWithoutColor: Bool
    let onDelete: () -> Void
    let onRunImage: (Row) -> Void
    let onPrimary: (Row) -> Void
    let rowMenu: (Row) -> RowMenu
    let contextMenu: (Row) -> ContextMenu

    var body: some View {
        Table(rows, selection: $selection, sortOrder: sortOrder) {
            TableColumn("Name", value: \.name) { row in
                HStack {
                    if !row.state.isEmpty {
                        StatusIndicator(running: row.running, state: row.state, useSymbol: differentiateWithoutColor)
                    }
                    VStack(alignment: .leading, spacing: 1) {
                        Text(row.name).fontWeight(.medium).lineLimit(1).help(row.name)
                            .accessibilityLabel(row.name)
                            .accessibilityValue(row.state.isEmpty ? "Unknown state" : row.state)
                        if let limits = row.limits, !limits.isEmpty {
                            Text(limits).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                }
            }
            TableColumn(resource.source, value: \.source)
            TableColumn(resource == .containers ? "Address / Ports" : "Details", value: \.detail)
            TableColumn("Actions") { row in
                if resource == .containers {
                    Menu {
                        rowMenu(row)
                    } label: { Image(systemName: "ellipsis.circle") }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .accessibilityLabel("Actions for \(row.name)")
                    .accessibilityHint("Start, stop, inspect or view logs for this \(resource.rawValue.dropLast())")
                } else if resource == .images {
                    Button("Run") { onRunImage(row) }
                }
            }.width(56)
        }
        .tableStyle(.inset(alternatesRowBackgrounds: true))
        .disabled(busy)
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

// MARK: - Sheets

