import SwiftUI
import AppKit

// MARK: - State badge

/// Text plus a symbol, never color alone. The text is always visible and is
/// also the accessibility label.
struct MachineStateBadge: View {
    let state: MachineState

    private var tone: Color {
        switch state {
        case .running: .green
        case .stopped: .secondary
        case .unreachable: .orange
        case .absent: .red
        }
    }

    var body: some View {
        Label(state.title, systemImage: state.symbol)
            .font(.caption.weight(.medium))
            .foregroundStyle(tone)
            .padding(.horizontal, 7)
            .padding(.vertical, 2)
            .background(tone.opacity(0.14), in: Capsule())
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("State: \(state.title)")
    }
}

// MARK: - Table

struct MachineTable: View {
    let rows: [Row]
    @Binding var selection: Item.ID?
    let sortOrder: Binding<[KeyPathComparator<Row>]>
    let busy: Set<String>
    let onStart: (Item) -> Void
    let onStop: (Item) -> Void
    let onClone: (Item) -> Void
    let onExport: (Item) -> Void
    let onSnapshots: (Item) -> Void
    let onResources: (Item) -> Void
    let onPassthrough: (Item) -> Void
    let onDelete: (Item) -> Void
    let onSSHConfig: (Item) -> Void
    let onLogs: (Item) -> Void
    let onPrimary: (Row) -> Void

    @State private var stateFilter: MachineState?

    var body: some View {
        let visible = stateFilter.map { state in rows.filter { $0.machineState == state } } ?? rows
        Table(visible, selection: $selection, sortOrder: sortOrder) {
            TableColumn("Name", value: \.name) { row in
                let summary = MachinePresentation.summary(
                    row.machineInfo, fallback: row.limits)
                HStack(spacing: 8) {
                    Image(systemName: MachinePresentation.distroSymbol(
                        row.machineInfo?.distro))
                        .foregroundStyle(.tint)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(row.name).fontWeight(.medium).lineLimit(1).help(row.name)
                        if !summary.isEmpty {
                            Text(summary).font(.caption).foregroundStyle(.secondary)
                                .lineLimit(1).truncationMode(.middle).help(summary)
                        }
                    }
                }
                .accessibilityElement(children: .combine)
                .accessibilityLabel(row.name)
                .accessibilityValue(value(row))
            }
            TableColumn("Distro / State", value: \.source) { row in
                HStack(spacing: 6) {
                    Text(row.source.isEmpty ? "Unknown" : row.source)
                        .lineLimit(1).truncationMode(.middle).help(row.source)
                    MachineStateBadge(state: row.machineState)
                }
            }
            TableColumn("SSH", value: \.detail) { row in
                let endpoint = row.detail.isEmpty ? "Unavailable" : row.detail
                Text(endpoint)
                    .lineLimit(1).truncationMode(.middle).help(endpoint)
                    .accessibilityLabel("SSH endpoint")
                    .accessibilityValue(endpoint)
            }
            TableColumn("Actions") { row in
                if busy.contains(row.item.key) {
                    ProgressView()
                        .controlSize(.small)
                        .accessibilityLabel("Working on \(row.name)")
                } else {
                    Menu {
                        machineMenu(row)
                    } label: {
                        Image(systemName: "ellipsis.circle")
                    }
                    .menuStyle(.borderlessButton)
                    .menuIndicator(.hidden)
                    .accessibilityLabel("Actions for \(row.name)")
                    .accessibilityHint("Start, stop, clone, export, copy SSH, view logs or delete this machine")
                }
            }.width(56)
        }
        .tableStyle(.inset(alternatesRowBackgrounds: true))
        .safeAreaInset(edge: .top, spacing: 0) {
            HStack {
                Picker("State", selection: $stateFilter) {
                    Text("All").tag(nil as MachineState?)
                    ForEach(MachineState.allCases, id: \.self) { state in
                        Text(state.title).tag(Optional(state))
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
                Spacer()
                Text("\(visible.count) of \(rows.count) machines")
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
            }
            .padding(.horizontal)
            .padding(.vertical, 6)
        }
        .overlay {
            if visible.isEmpty, let stateFilter {
                ContentUnavailableView {
                    Label("No matching machines", systemImage: "line.3.horizontal.decrease.circle")
                } description: {
                    Text("No machines in the current results have the state “\(stateFilter.title)”.")
                } actions: {
                    Button("Show All States") { self.stateFilter = nil }
                }
            }
        }
        .onChange(of: selection.map { id in visible.contains { $0.id == id } }, initial: true) { _, isVisible in
            if isVisible == false { selection = nil }
        }
        .onDeleteCommand {
            guard let row = visible.first(where: { $0.id == selection }) else { return }
            onDelete(row.item)
        }
        .contextMenu(forSelectionType: Item.ID.self) { ids in
            if let row = visible.first(where: { ids.contains($0.id) }) {
                machineMenu(row)
            }
        } primaryAction: { ids in
            guard let row = visible.first(where: { ids.contains($0.id) }) else { return }
            onPrimary(row)
        }
    }

    private func value(_ row: Row) -> String {
        let state = row.machineState.title
        let source = row.source.isEmpty ? "" : ". \(row.source)"
        let ssh = row.detail.isEmpty ? "" : ". SSH \(row.detail)"
        return "\(state)\(source)\(ssh)"
    }

    @ViewBuilder
    private func machineMenu(_ row: Row) -> some View {
        let state = row.machineState
        let working = busy.contains(row.item.key)
        Button("Start") { onStart(row.item) }
            .disabled(!state.canStart || working)
            .help(state.canStart ? "Boot this machine" : "Only a stopped machine can start")
        Button("Stop") { onStop(row.item) }
            .disabled(!state.canStop || working)
            .help(state.canStop ? "Shut this machine down; its disk is kept" : "The machine is already stopped")
        Button("Clone…") { onClone(row.item) }
            .disabled(state != .stopped || working)
            .help(state == .stopped ? "Create an independent copy of this stopped machine" : "Stop the machine before cloning it")
        Button("Export…") { onExport(row.item) }
            .disabled(state != .stopped || working)
            .help(state == .stopped ? "Save a package without Kiln's SSH private key; guest files are included" : "Stop the machine before exporting it")
        Button("Snapshots…") { onSnapshots(row.item) }
            .disabled(state != .stopped || working)
            .help(state == .stopped ? "Create or restore an offline disk snapshot" : "Stop the machine before managing disk snapshots")
        Button("Resources…") { onResources(row.item) }
            .disabled(state != .stopped || working)
            .help(state == .stopped ? "Change CPU and memory for the next start" : "Stop the machine before changing resources")
        Button("Devices…") { onPassthrough(row.item) }
            .disabled(state != .stopped || working)
            .help(state == .stopped ? "Configure USB or serial passthrough for the next start" : "Stop the machine before changing device passthrough")
        Button("SSH Config") { onSSHConfig(row.item) }
            .disabled(!state.canSSH || working)
            .help(state.canSSH ? "Copy the SSH stanza to the clipboard" : "Start the machine first")
        Button("Logs") { onLogs(row.item) }
            .disabled(state == .absent)
            .help("Show the tail of the serial log")
        Divider()
        Button("Delete…", role: .destructive) { onDelete(row.item) }
            .disabled(state == .absent)
    }
}

struct MachinePassthroughTarget: Identifiable {
    let item: Item
    var id: String { item.key }
}

struct MachinePassthroughSheet: View {
    let item: Item
    let onApply: (String, String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var usb: String
    @State private var serial: String
    @FocusState private var usbFocused: Bool

    init(item: Item, onApply: @escaping (String, String) -> Void) {
        self.item = item
        self.onApply = onApply
        _usb = State(initialValue: item.machine?.usbPassthrough ?? "")
        _serial = State(initialValue: item.machine?.serialPassthrough ?? "")
    }

    private var usbProblem: String? {
        guard !usb.isEmpty else { return nil }
        let parts = usb.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 2,
              parts.allSatisfy({ part in
                  part.count == 4 && part.allSatisfy {
                      "0123456789abcdefABCDEF".contains($0)
                  }
              })
        else { return "Use four hex digits for each ID, as vendor:product." }
        return nil
    }

    private var serialProblem: String? {
        guard !serial.isEmpty else { return nil }
        guard serial.hasPrefix("/dev/cu."),
              !serial.contains(" "),
              !serial.contains("..")
        else { return "Use an absolute /dev/cu.* serial device path." }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Devices for \(item.name)", systemImage: "cable.connector")
                .font(.title2.bold())
            Text("Choose host devices before the machine starts. USB and serial passthrough is applied only at boot; starting the machine while a device is unavailable may fail.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("USB vendor:product", text: $usb, prompt: Text("046d:c534"))
                .textFieldStyle(.roundedBorder)
                .focused($usbFocused)
                .accessibilityLabel("USB vendor and product IDs")
                .accessibilityHint("Four hex digits, separated by a colon")
            if let problem = usbProblem {
                Text(problem).font(.caption).foregroundStyle(.red)
                    .accessibilityLabel("USB device problem: \(problem)")
            }
            TextField("Serial device", text: $serial, prompt: Text("/dev/cu.usbserial-123"))
                .textFieldStyle(.roundedBorder)
                .accessibilityLabel("Serial device path")
                .accessibilityHint("An absolute /dev/cu device path")
            if let problem = serialProblem {
                Text(problem).font(.caption).foregroundStyle(.red)
                    .accessibilityLabel("Serial device problem: \(problem)")
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Apply") { onApply(usb, serial) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(usbProblem != nil || serialProblem != nil)
                    .accessibilityHint("Updates host device passthrough for this machine")
            }
        }
        .padding(24)
        .frame(width: 500)
        .onAppear { usbFocused = true }
    }
}

// MARK: - Clone

struct MachineCloneSheet: View {
    let item: Item
    let existing: [String]
    let onClone: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @FocusState private var nameFocused: Bool

    private var problem: String? {
        MachinePresentation.nameProblem(name, existing: existing)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Clone \(item.name)", systemImage: "plus.square.on.square")
                .font(.title2.bold())
            Text("Kiln copies the stopped machine into an independent disk. The clone stays stopped; its machine ID and SSH identity are refreshed on its first boot.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("New machine name", text: $name, prompt: Text("dev-copy"))
                .textFieldStyle(.roundedBorder)
                .focused($nameFocused)
                .accessibilityLabel("Clone machine name")
                .accessibilityHint("Lowercase letters, digits and hyphens")
            if let problem, !name.isEmpty {
                Text(problem)
                    .font(.caption).foregroundStyle(.red)
                    .accessibilityLabel("Name problem: \(problem)")
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Clone Machine") { onClone(name) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
                    .accessibilityHint(problem ?? "Creates a stopped independent copy")
            }
        }
        .padding(24)
        .frame(width: 460)
        .onAppear { nameFocused = true }
    }
}

struct MachinePackageURL: Identifiable {
    let url: URL
    var id: URL { url }
}

struct MachineImportSheet: View {
    let package: URL
    let existing: [String]
    let onImport: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var name: String
    @FocusState private var nameFocused: Bool

    init(package: URL, existing: [String], onImport: @escaping (String) -> Void) {
        self.package = package
        self.existing = existing
        self.onImport = onImport
        _name = State(initialValue: package.deletingPathExtension().lastPathComponent)
    }

    private var problem: String? {
        MachinePresentation.nameProblem(name, existing: existing)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Import Linux Machine", systemImage: "square.and.arrow.down")
                .font(.title2.bold())
            Text(package.path)
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(2)
                .textSelection(.enabled)
            Text("The package includes the guest disk and pinned Ubuntu base image, but not Kiln's SSH private key. Kiln creates a new key and refreshes the guest identity on first boot.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("New machine name", text: $name)
                .textFieldStyle(.roundedBorder)
                .focused($nameFocused)
                .accessibilityLabel("Imported machine name")
                .accessibilityHint("Lowercase letters, digits and hyphens")
            if let problem, !name.isEmpty {
                Text(problem)
                    .font(.caption).foregroundStyle(.red)
                    .accessibilityLabel("Name problem: \(problem)")
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Import Machine") { onImport(name) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
                    .accessibilityHint(problem ?? "Creates a stopped machine from this package")
            }
        }
        .padding(24)
        .frame(width: 500)
        .onAppear { nameFocused = true }
    }
}

// MARK: - Create

struct MachineCreateSheet: View {
    @Binding var name: String
    @Binding var cpus: Int
    @Binding var memoryMiB: Int
    @Binding var isPresented: Bool
    let existing: [String]
    let onCreate: () -> Void

    @FocusState private var nameFocused: Bool

    private var problem: String? {
        MachinePresentation.nameProblem(name, existing: existing)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                Image(systemName: "desktopcomputer")
                    .font(.title2).foregroundStyle(.tint)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text("New machine").font(.title2.bold())
                    Text("A full Linux VM with its own kernel, disk and SSH server.")
                        .font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
            }
            .padding(20)

            Form {
                Section("Identity") {
                    TextField("Name", text: $name, prompt: Text("dev"))
                        .focused($nameFocused)
                        .accessibilityLabel("Machine name")
                        .accessibilityHint("Lowercase letters, digits and hyphens")
                    if let problem, !name.isEmpty {
                        Text(problem)
                            .font(.caption).foregroundStyle(.red)
                            .accessibilityLabel("Name problem: \(problem)")
                    }
                }
                Section("Resources") {
                    Stepper("CPUs: \(cpus)", value: $cpus, in: 1...8)
                        .accessibilityLabel("CPUs")
                        .accessibilityValue("\(cpus)")
                    Stepper("Memory: \(memoryMiB) MiB", value: $memoryMiB,
                            in: 1024...8192, step: 1024)
                        .accessibilityLabel("Memory in mebibytes")
                        .accessibilityValue("\(memoryMiB) MiB")
                    Text("The disk is 32 GiB sparse: only changed blocks use space on this Mac.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Section("Before you create") {
                    Text("The first create downloads a ~600 MB Ubuntu image into ~/.kiln/machines/_images. Later machines reuse it.")
                        .font(.callout)
                    Text("The machine is created stopped. Nothing boots until you press Start.")
                        .font(.callout)
                }
            }
            .formStyle(.grouped)

            Divider()
            HStack {
                Button("Cancel") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                    .accessibilityHint("Closes without creating a machine")
                Spacer()
                Button("Create") { onCreate() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
                    .accessibilityHint(problem ?? "Creates the machine, stopped")
            }
            .padding(16)
        }
        .frame(width: 480, height: 520)
        .onAppear { nameFocused = true }
    }
}

// MARK: - Delete

/// Typed confirmation: the destructive button stays disabled until the exact
/// machine name is entered, and a running machine additionally needs the
/// explicit stop toggle.
struct MachineDeleteSheet: View {
    let item: Item
    let onDelete: (_ stopFirst: Bool) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var typed = ""
    @State private var stopFirst = false
    @FocusState private var typedFocused: Bool

    private var state: MachineState { MachineState(item.state) }
    private var needsStop: Bool { state.canStop }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Delete \(item.name)?", systemImage: "trash")
                .font(.title2.bold())
            Text("This permanently deletes the machine’s disk and every file in it. This cannot be undone.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            if needsStop {
                Toggle("Stop \(item.name) first (it is \(state.title.lowercased()))",
                       isOn: $stopFirst)
                    .accessibilityHint("The machine is stopped gracefully before its disk is deleted")
                Text("Deletion waits for the VM to stop. If it does not stop, nothing is deleted.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            TextField("Type \(item.name) to confirm", text: $typed)
                .textFieldStyle(.roundedBorder)
                .focused($typedFocused)
                .accessibilityLabel("Type the machine name to confirm")
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Delete Machine", role: .destructive) {
                    onDelete(needsStop ? stopFirst : false)
                }
                .disabled(typed != item.name || (needsStop && !stopFirst))
                .accessibilityHint(
                    typed != item.name
                        ? "Type \(item.name) exactly to enable deletion"
                        : (needsStop && !stopFirst
                            ? "Turn on the stop toggle first"
                            : "Deletes the machine and its disk"))
            }
        }
        .padding(24)
        .frame(width: 460)
        .onAppear { typedFocused = true }
    }
}

// MARK: - Logs

/// One bounded read of the serial log. No timer and no stream: reopening the
/// sheet asks again, and the engine already caps the tail it returns.
struct MachineLogsSheet: View {
    let item: Item
    @Environment(\.dismiss) private var dismiss
    @State private var text = ""
    @State private var error: String?
    @State private var loading = true

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Label("Serial log · \(item.name)", systemImage: "text.alignleft")
                    .font(.headline)
                Spacer()
                Button("Copy") {
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(text, forType: .string)
                    AccessibilityNotification.Announcement("Serial log copied").post()
                }
                .disabled(text.isEmpty)
                .accessibilityLabel("Copy serial log")
                Button("Done") { dismiss() }
                    .keyboardShortcut(.cancelAction)
            }
            Divider()
            ScrollView([.horizontal, .vertical]) {
                Text(verbatim: text.isEmpty ? (loading ? "Loading…" : "No serial output.") : text)
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
            .accessibilityLabel("Serial log output")
            .accessibilityValue(text.isEmpty ? "Empty" : "\(text.count) characters")
            if let error {
                Text(error)
                    .font(.callout)
                    .foregroundStyle(.orange)
                    .textSelection(.enabled)
                    .accessibilityLabel("Log error: \(error)")
            }
        }
        .padding(20)
        .frame(width: 700, height: 460)
        .task {
            let reply = await Reply.request(
                provider: "machine", ["logs", item.key, "200"])
            loading = false
            if let error = reply.error { self.error = error }
            text = reply.output ?? ""
        }
    }
}

// MARK: - Empty and error states

struct MachineEmptyState: View {
    let query: String
    let onNew: () -> Void
    let onClear: () -> Void

    var body: some View {
        if query.isEmpty {
            ContentUnavailableView {
                Label("No machines", systemImage: "desktopcomputer")
            } description: {
                VStack(spacing: 6) {
                    Text("A machine is a full Linux VM with its own kernel, disk and SSH server, not a container. Its files survive between starts.")
                    Text("The first create downloads a ~600 MB Ubuntu image; later machines reuse it.")
                }
            } actions: {
                Button("New Machine…") { onNew() }
                    .accessibilityHint("Opens the create machine sheet")
            }
        } else {
            ContentUnavailableView {
                Label("No matches", systemImage: "desktopcomputer")
            } description: {
                Text("Try a different filter.")
            } actions: {
                Button("Clear Search") { onClear() }
            }
        }
    }
}

struct MachineErrorView: View {
    let error: String
    let onRetry: () -> Void

    var body: some View {
        ContentUnavailableView {
            Label("Machines unavailable", systemImage: "exclamationmark.triangle")
        } description: {
            Text(error)
                .textSelection(.enabled)
        } actions: {
            Button("Retry") { onRetry() }
                .accessibilityHint("Asks the engine for the machine list again")
        }
    }
}
