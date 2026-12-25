import SwiftUI

struct MachineSnapshotsSheet: View {
    let item: Item
    let onChanged: () -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var snapshots: [String] = []
    @State private var name = ""
    @State private var status = ""
    @State private var error: String?
    @State private var busy = false
    @State private var restoreTarget = ""
    @State private var deleteTarget = ""
    @State private var showingRestoreConfirmation = false
    @State private var showingDeleteConfirmation = false

    private var nameProblem: String? {
        guard !name.isEmpty else { return "Enter a snapshot name." }
        guard name.count <= 64,
              name.first?.isASCIIAlphanumeric == true,
              name.allSatisfy({
                  $0.isASCII && ($0.isLetter || $0.isNumber || "_.-".contains($0))
              })
        else {
            return "Use up to 64 ASCII letters, digits, '.', '_' or '-'."
        }
        if snapshots.contains(name) { return "A snapshot with that name already exists." }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Disk Snapshots for \(item.name)", systemImage: "externaldrive")
                .font(.title2.bold())
            Text("Snapshots contain the machine disk only, not running memory. The machine must stay stopped while you create, restore or delete one. Restoring discards disk changes made after the snapshot.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)

            HStack(spacing: 8) {
                TextField("Snapshot name", text: $name, prompt: Text("before-upgrade"))
                    .textFieldStyle(.roundedBorder)
                    .accessibilityLabel("Snapshot name")
                    .accessibilityHint("Up to 64 ASCII letters, digits, dots, underscores or hyphens")
                Button("Create Snapshot", systemImage: "camera") {
                    Task { await perform("snapshot-create", snapshot: name) }
                }
                .disabled(busy || nameProblem != nil)
                .keyboardShortcut(.defaultAction)
            }

            if let error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .font(.callout)
                    .foregroundStyle(.red)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Snapshot error: \(error)")
            } else if !status.isEmpty {
                Text(status)
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }

            List {
                if snapshots.isEmpty && !busy {
                    ContentUnavailableView(
                        "No Snapshots",
                        systemImage: "externaldrive",
                        description: Text("Create a snapshot before making risky disk changes.")
                    )
                }
                ForEach(snapshots, id: \.self) { snapshot in
                    HStack {
                        Label(snapshot, systemImage: "externaldrive")
                            .lineLimit(1)
                            .help(snapshot)
                        Spacer()
                        Button("Restore", systemImage: "arrow.uturn.backward") {
                            restoreTarget = snapshot
                            showingRestoreConfirmation = true
                        }
                        .disabled(busy)
                        Button("Delete", systemImage: "trash", role: .destructive) {
                            deleteTarget = snapshot
                            showingDeleteConfirmation = true
                        }
                        .disabled(busy)
                    }
                    .accessibilityElement(children: .contain)
                }
            }
            .overlay {
                if busy {
                    ProgressView("Working with disk snapshot…")
                        .padding()
                        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
                }
            }

            HStack {
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Refresh", systemImage: "arrow.clockwise") {
                    Task { await refreshSnapshots() }
                }
                .disabled(busy)
            }
        }
        .padding(20)
        .frame(width: 640, height: 520)
        .task { await refreshSnapshots() }
        .confirmationDialog(
            "Restore disk snapshot?",
            isPresented: $showingRestoreConfirmation,
            titleVisibility: .visible
        ) {
            Button("Restore \(restoreTarget)", role: .destructive) {
                Task { await perform("snapshot-restore", snapshot: restoreTarget) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("All disk changes after \(restoreTarget) will be discarded.")
        }
        .confirmationDialog(
            "Delete disk snapshot?",
            isPresented: $showingDeleteConfirmation,
            titleVisibility: .visible
        ) {
            Button("Delete \(deleteTarget)", role: .destructive) {
                Task { await perform("snapshot-delete", snapshot: deleteTarget) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The snapshot cannot be recovered after deletion.")
        }
    }

    @MainActor
    private func refreshSnapshots() async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        let reply = await Reply.request(
            provider: "machine", ["snapshots", item.name],
            timeout: Reply.listingTimeout
        )
        if let error = reply.error {
            self.error = error
            status = ""
            return
        }
        snapshots = reply.items?.map(\.name) ?? []
        error = nil
        status = reply.output ?? "Loaded disk snapshots."
    }

    @MainActor
    private func perform(_ action: String, snapshot: String) async {
        guard !busy else { return }
        busy = true
        defer { busy = false }
        error = nil
        let reply = await Reply.request(
            provider: "machine", [action, item.name, snapshot],
            timeout: Reply.actionTimeout
        )
        if let error = reply.error {
            self.error = error
            status = ""
            return
        }
        status = reply.output ?? "Disk snapshot operation completed."
        if action == "snapshot-create" {
            name = ""
        }
        onChanged()
        let refreshed = await Reply.request(
            provider: "machine", ["snapshots", item.name],
            timeout: Reply.listingTimeout
        )
        if let error = refreshed.error {
            self.error = error
        } else {
            snapshots = refreshed.items?.map(\.name) ?? []
        }
    }
}

private extension Character {
    var isASCIIAlphanumeric: Bool {
        isASCII && (isLetter || isNumber)
    }
}
