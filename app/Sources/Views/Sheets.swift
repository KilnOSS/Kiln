import SwiftUI
import AppKit
import UniformTypeIdentifiers
struct CreateSheet: View {
    let resource: Resource
    let runtime: Runtime
    @Binding var name: String
    @Binding var ipv6Enabled: Bool
    @Binding var ipv6Subnet: String
    @Binding var isPresented: Bool
    let focused: FocusState<WorkspaceField?>.Binding
    let onCreate: () -> Void

    private var canCreate: Bool {
        !name.isEmpty
            && (!ipv6Enabled || runtime == .docker || !ipv6Subnet.isEmpty)
    }

    var body: some View {
        Form {
            Text(resource == .networks ? "Create network" : "Create volume").font(.headline)
            TextField("Name", text: $name)
                .focused(focused, equals: .name)
                .onSubmit {
                    if canCreate { onCreate() }
                }
            if resource == .networks {
                Section("IPv6") {
                    Toggle("Enable IPv6", isOn: $ipv6Enabled)
                    if ipv6Enabled {
                        TextField("IPv6 subnet", text: $ipv6Subnet,
                                  prompt: Text("fd00:1234::/64"))
                        Text(runtime == .apple
                             ? "Apple Container requires an IPv6 CIDR subnet."
                             : "Docker enables IPv6 on the bridge; the subnet is optional.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
            HStack {
                Button("Cancel") { isPresented = false }.keyboardShortcut(.cancelAction)
                Spacer()
                Button("Create") { onCreate() }
                    .disabled(!canCreate)
                    .keyboardShortcut(.defaultAction)
                    .accessibilityHint(
                        name.isEmpty
                            ? "Enter a name to enable Create"
                            : (ipv6Enabled && runtime == .apple && ipv6Subnet.isEmpty
                                ? "Enter an IPv6 subnet to enable Create"
                                : "Creates the network")
                    )
            }
        }.padding(24).frame(width: 390)
            .onAppear { focused.wrappedValue = .name }
    }
}

struct RunSheet: View {
    let runtime: Runtime
    @Binding var image: String
    @Binding var name: String
    @Binding var command: String
    @Binding var port: String
    @Binding var dockerHostNetwork: Bool
    @Binding var network: String
    @Binding var volume: String
    @Binding var folder: String
    @Binding var folderReadWrite: Bool
    @Binding var profile: String
    @Binding var isPresented: Bool
    let focused: FocusState<WorkspaceField?>.Binding
    let onPull: () -> Void
    let onRun: () -> Void
    @State private var confirmReadWrite = false

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(spacing: 12) {
                Image(systemName: "shippingbox")
                    .font(.title2).foregroundStyle(.tint)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    Text("New container").font(.title2.bold())
                    Text(runtime.title).font(.callout).foregroundStyle(.secondary)
                }
                Spacer()
            }.padding(20)
            Form {
                Section {
                    TextField("Image", text: $image, prompt: Text("nginx:alpine"))
                        .focused(focused, equals: .image)
                    TextField("Name", text: $name, prompt: Text("my-web"))
                }
                if runtime == .apple {
                    Section("Resources") {
                        Picker("Preset", selection: $profile) {
                            Text("Small · 1 CPU, 256 MiB").tag("small")
                            Text("Balanced · 2 CPUs, 512 MiB").tag("balanced")
                            Text("Apple defaults").tag("default")
                        }
                        Text("Use Apple defaults for memory-intensive builds and services.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                    Section("Storage and network") {
                        TextField("Network", text: $network, prompt: Text("Optional network name"))
                        TextField("Volume at /data", text: $volume, prompt: Text("Optional volume name"))
                        HStack {
                            Button {
                                let panel = NSOpenPanel()
                                panel.canChooseDirectories = true
                                panel.canChooseFiles = false
                                if panel.runModal() == .OK, let url = panel.url {
                                    folder = url.path
                                    folderReadWrite = false
                                }
                            } label: {
                                Label("Share folder…", systemImage: "folder")
                            }
                            if !folder.isEmpty {
                                Text(folder).lineLimit(1).truncationMode(.middle).help(folder)
                                Button("Clear") {
                                    folder = ""
                                    folderReadWrite = false
                                }
                            }
                        }
                        if !folder.isEmpty {
                            Toggle("Read-write access", isOn: $folderReadWrite)
                                .help("Let the container modify or delete files in the shared folder")
                            Text(folderReadWrite
                                 ? "The container can read and change files in this folder at /workspace. Changes go directly to this Mac folder."
                                 : "The container can read all files in this folder at /workspace.")
                                .font(.caption).foregroundStyle(.secondary)
                            if folderReadWrite {
                                Text("Read-write: the container can modify or delete files in \(folder). Share this only if you trust the image.")
                                    .font(.caption)
                                    .foregroundStyle(.orange)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                        TextField("Local TCP port", text: $port, prompt: Text("8080:80 (optional)"))
                    }
                } else {
                    // Docker has no per-container presets: the guest's own
                    // defaults (set in vm.json) apply, so only the published
                    // port is configurable here.
                    Section("Network") {
                        Toggle("Host network (Docker VM)", isOn: $dockerHostNetwork)
                            .help("Shares the Linux VM's network namespace, not macOS's.")
                        TextField("Published port", text: $port, prompt: Text("8080:80 (optional)"))
                            .disabled(dockerHostNetwork)
                        Text(dockerHostNetwork
                             ? "The container shares the Linux VM network namespace. This does not share macOS networking, and published-port forwarding is unavailable in host mode."
                             : "Forwards a guest port to 127.0.0.1 on this Mac, so http://127.0.0.1:8080 reaches the container. CPU and memory use the VM's guest defaults.")
                            .font(.caption).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
                Section {
                    TextField("Optional shell command", text: $command)
                }
            }
            .formStyle(.grouped)
            Divider()
            HStack {
                Button("Cancel") { isPresented = false }.keyboardShortcut(.cancelAction)
                Spacer()
                Button("Pull image") { onPull() }.disabled(image.isEmpty)
                Button("Run") {
                    if runtime == .apple && !folder.isEmpty && folderReadWrite {
                        confirmReadWrite = true
                    } else {
                        onRun()
                    }
                }
                .keyboardShortcut(.defaultAction)
                .disabled(image.isEmpty || name.isEmpty)
                .accessibilityHint(image.isEmpty || name.isEmpty ? "Enter an image and a name to enable Run" : "")
            }
            .modifier(GlassBar())
        }
        .frame(minWidth: 460, idealWidth: 480, maxWidth: 520, minHeight: 400, idealHeight: 520, maxHeight: 580)
        .onAppear { focused.wrappedValue = .image }
        .onChange(of: dockerHostNetwork) { _, enabled in
            if enabled { port = "" }
        }
        .confirmationDialog(
            "Share folder read-write?",
            isPresented: $confirmReadWrite,
            titleVisibility: .visible
        ) {
            Button("Run Read-Write", role: .destructive) { onRun() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Read-write: the container can modify or delete files in \(folder). Share this only if you trust the image.")
        }
    }
}

/// First-class Compose project sheet: remembered projects, per-project verbs,
/// in-sheet progress, a non-modal error banner and the last `ps` output.
struct ComposeSheet: View {
    /// Stop, Down and Down-with-volumes are three separate confirmations.
    private enum Confirmation: String, Identifiable {
        case stop, down, downKeepVolumes
        var id: String { rawValue }

        var title: String {
            switch self {
            case .stop: "Stop the Compose project?"
            case .down: "Down the Compose project?"
            case .downKeepVolumes: "Down and keep named volumes?"
            }
        }
        var message: String {
            switch self {
            case .stop:
                "Its containers are stopped but kept, along with networks, volumes and images."
            case .down:
                "This removes the project's containers and networks. Named volumes and images are kept."
            case .downKeepVolumes:
                "This removes the project's containers and networks and explicitly keeps every named volume. No stored data is deleted."
            }
        }
        var button: String {
            switch self {
            case .stop: "Stop Project"
            case .down: "Down Project"
            case .downKeepVolumes: "Down and Keep Volumes"
            }
        }
        var role: ButtonRole? { self == .stop ? nil : .destructive }
        var verb: String { self == .stop ? "stop" : "down" }
    }

    private struct Verb: Identifiable {
        let id: String
        let title: String
        let engineVerb: String
        let confirmation: Confirmation?
    }
    private static let verbs: [Verb] = [
        Verb(id: "config", title: "Config", engineVerb: "config", confirmation: nil),
        Verb(id: "pull", title: "Pull", engineVerb: "pull", confirmation: nil),
        Verb(id: "build", title: "Build", engineVerb: "build", confirmation: nil),
        Verb(id: "up", title: "Up", engineVerb: "up", confirmation: nil),
        Verb(id: "ps", title: "Ps", engineVerb: "ps", confirmation: nil),
        Verb(id: "logs", title: "Logs", engineVerb: "logs", confirmation: nil),
        Verb(id: "top", title: "Top", engineVerb: "top", confirmation: nil),
        Verb(id: "images", title: "Images", engineVerb: "images", confirmation: nil),
        Verb(id: "stop", title: "Stop…", engineVerb: "stop", confirmation: .stop),
        Verb(id: "down", title: "Down…", engineVerb: "down", confirmation: .down),
        Verb(id: "down-keep", title: "Down (keep volumes)…", engineVerb: "down",
             confirmation: .downKeepVolumes),
    ]
    private static let dockerOnlyVerbs: Set<String> = ["build", "images", "logs", "pull", "top"]

    let runtime: Runtime
    @Binding var composeFile: String
    @Binding var project: String
    @Binding var isPresented: Bool
    let projects: [ComposeProject]
    let busyVerb: String?
    let psOutput: String?
    let actionOutput: String?
    let error: String?
    let containerCount: Int?
    let focused: FocusState<WorkspaceField?>.Binding
    let onAction: (String) -> Void
    let onRemove: (ComposeProject) -> Void
    let onFilterContainers: () -> Void
    let onDismissError: () -> Void

    @State private var recentID = ""
    @State private var selectionError: String?
    @State private var showImporter = false
    @State private var confirmation: Confirmation?

    var body: some View {
        let missing = composeFile.isEmpty || project.isEmpty
        let busy = busyVerb != nil
        Form {
            Section {
                HStack(spacing: 12) {
                    Image(systemName: "square.stack.3d.up")
                        .font(.title2).foregroundStyle(.tint)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text(runtime == .docker ? "Docker Compose" : "Apple Container Compose").font(.title2.bold())
                        Text("Drop a project folder or YAML file here, then review it before running.")
                            .font(.callout).foregroundStyle(.secondary)
                    }
                }
            }

            if let error {
                Section {
                    ComposeErrorBanner(error: error, onDismiss: onDismissError)
                }
            }

            Section("Project") {
                if projects.isEmpty {
                    Text("No saved projects yet. Choose a Compose file to start one.")
                        .foregroundStyle(.secondary)
                } else {
                    HStack {
                        Picker("Recent project", selection: $recentID) {
                            Text("Choose…").tag("")
                            ForEach(projects) { entry in
                                Text("\(entry.name) · \(entry.fileName)").tag(entry.id)
                            }
                        }
                        .accessibilityLabel("Recent Compose projects")
                        .accessibilityHint("Selects a saved Compose file and project name")
                        Button("Remove", role: .destructive) {
                            guard let entry = projects.first(where: { $0.id == recentID })
                            else { return }
                            recentID = ""
                            onRemove(entry)
                        }
                        .disabled(recentID.isEmpty || busy)
                        .accessibilityLabel("Remove selected recent project")
                        .accessibilityHint("Forgets the saved file and name; containers are not touched")
                    }
                }
                HStack {
                    Text(composeFile.isEmpty ? "No file selected" : composeFile)
                        .lineLimit(1).truncationMode(.middle).help(composeFile)
                        .foregroundStyle(composeFile.isEmpty ? .secondary : .primary)
                        .accessibilityLabel("Compose file")
                        .accessibilityValue(composeFile.isEmpty ? "None selected" : composeFile)
                    Spacer()
                    Button("Choose File or Folder…") { showImporter = true }
                        .disabled(busy)
                        .accessibilityHint("Choose a project folder or YAML Compose file")
                }
                if let selectionError {
                    Label(selectionError, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(.secondary)
                }
                TextField("Project name", text: $project)
                    .focused(focused, equals: .project)
                    .disabled(busy)
                    .accessibilityLabel("Compose project name")
                    .accessibilityHint("Lowercase letters, digits, dashes and underscores")
                if missing {
                    Text("Choose a file and enter a project name to enable the actions.")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }

            if let busyVerb {
                Section("Progress") {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(progressTitle(busyVerb))
                    }
                    .accessibilityElement(children: .combine)
                    .accessibilityLabel("Compose \(busyVerb) in progress")
                    .accessibilityValue(progressTitle(busyVerb))
                }
            }

            Section("Actions") {
                LazyVGrid(
                    columns: [GridItem(.adaptive(minimum: 140), spacing: 8)],
                    alignment: .leading, spacing: 8
                ) {
                    ForEach(Self.verbs.filter {
                        runtime == .docker || !Self.dockerOnlyVerbs.contains($0.id)
                    }) { verb in
                        Button(verb.title) {
                            if let confirmation = verb.confirmation {
                                self.confirmation = confirmation
                            } else {
                                onAction(verb.engineVerb)
                            }
                        }
                        .disabled(missing || busy)
                        .accessibilityLabel(
                            "\(verb.title.replacingOccurrences(of: "…", with: "")) "
                                + (project.isEmpty ? "Compose project" : project)
                        )
                        .accessibilityHint(
                            missing
                                ? "Choose a Compose file and project name first"
                                : "Runs docker compose \(verb.engineVerb) for this project"
                        )
                    }
                }
                Text("Down never deletes named volumes with this engine. The explicit variant states that guarantee before it runs.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            if let containerCount, containerCount > 0 {
                Section("Containers") {
                    Button("Show \(containerCount) container\(containerCount == 1 ? "" : "s") in the table") {
                        onFilterContainers()
                    }
                    .accessibilityHint("Filters the Containers page to this Compose project")
                }
            }

            if let psOutput {
                Section("Last ps") {
                    ScrollView([.horizontal, .vertical]) {
                        Text(verbatim: psOutput)
                            .font(.body.monospaced())
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(minHeight: 80, maxHeight: 180)
                    .accessibilityLabel("Last Compose ps output")
                    .accessibilityValue(psOutput)
                }
            }

            if let actionOutput {
                Section("Last output") {
                    ScrollView([.horizontal, .vertical]) {
                        Text(verbatim: actionOutput)
                            .font(.body.monospaced())
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(minHeight: 60, maxHeight: 140)
                    .accessibilityLabel("Last Compose output")
                }
            }

            Section {
                HStack {
                    Button("Done") { isPresented = false }
                        .keyboardShortcut(.cancelAction)
                        .accessibilityHint("Closes this sheet; a running action continues in the background")
                    Spacer()
                    if busy {
                        Text("You can close this while the action runs.")
                            .font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        }
        .formStyle(.grouped)
        .padding(4)
        .frame(width: 560, height: 640)
        .onAppear {
            focused.wrappedValue = .project
            syncRecent()
        }
        .onChange(of: recentID) {
            guard let entry = projects.first(where: { $0.id == recentID }) else { return }
            selectionError = nil
            composeFile = entry.file
            project = entry.name
        }
        .onChange(of: composeFile) { syncRecent() }
        .onChange(of: project) { syncRecent() }
        .dropDestination(for: URL.self) { urls, _ in
            guard !busy, urls.count == 1, let url = urls.first, url.isFileURL else { return false }
            selectProject(url)
            return true
        }
        .fileImporter(isPresented: $showImporter, allowedContentTypes: [.yaml, .folder]) { result in
            if case let .success(url) = result { selectProject(url) }
        }
        .confirmationDialog(
            confirmation?.title ?? "Confirm",
            isPresented: Binding(
                get: { confirmation != nil },
                set: { if !$0 { confirmation = nil } }
            ),
            titleVisibility: .visible,
            presenting: confirmation
        ) { action in
            Button(action.button, role: action.role) { onAction(action.verb) }
            Button("Cancel", role: .cancel) {}
        } message: { action in
            Text(action.message)
        }
    }

    private func selectProject(_ url: URL) {
        guard let file = ComposeProject.resolve(url) else {
            selectionError = "Choose a readable YAML file or a folder containing compose.yaml, compose.yml, docker-compose.yaml or docker-compose.yml."
            composeFile = ""
            project = ""
            return
        }
        selectionError = nil
        onDismissError()
        if file.path != composeFile || project.isEmpty {
            project = ComposeProject.suggestedName(forFile: file.path)
        }
        composeFile = file.path
    }

    private func syncRecent() {
        let match = projects.first { $0.file == composeFile && $0.name == project }
        let id = match?.id ?? ""
        if recentID != id { recentID = id }
    }

    private func progressTitle(_ verb: String) -> String {
        switch verb {
        case "up": "Starting containers…"
        case "stop": "Stopping containers…"
        case "down": "Removing containers and networks…"
        case "pull": "Pulling images…"
        case "build": "Building images…"
        case "logs": "Loading recent logs…"
        case "ps": "Reading project status…"
        case "config": "Rendering configuration…"
        default: "Running \(verb)…"
        }
    }
}

/// Errors stay in the sheet as a dismissible banner instead of a modal alert.
private struct ComposeErrorBanner: View {
    let error: String
    let onDismiss: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("Compose action failed").font(.callout.weight(.semibold))
                Text(error)
                    .font(.callout)
                    .lineLimit(4)
                    .textSelection(.enabled)
                    .help(error)
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Compose error")
            .accessibilityValue(error)
            Spacer(minLength: 8)
            Button {
                onDismiss()
            } label: {
                Image(systemName: "xmark")
            }
            .buttonStyle(.borderless)
            .accessibilityLabel("Dismiss Compose error")
        }
        .padding(10)
        .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 8))
    }
}

struct ResultSheet: View {
    let title: String
    let message: String
    @Binding var command: String
    let selected: Item?
    let busy: Bool
    @Binding var isPresented: Bool
    let focused: FocusState<WorkspaceField?>.Binding
    let onExec: () -> Void
    let onCopy: () -> Void

    var body: some View {
        VStack(alignment: .leading) {
            Text(title).font(.headline)
            ScrollView([.horizontal, .vertical]) {
                Text(verbatim: message).font(.body.monospaced()).textSelection(.enabled)
            }.frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            HStack {
                if selected != nil {
                    TextField("Run one shell command", text: $command)
                        .focused(focused, equals: .command)
                        .onSubmit { onExec() }
                        .disabled(busy)
                }
                Spacer()
                Button("Copy") { onCopy() }.buttonStyle(.bordered).disabled(message.isEmpty)
                Button("Done") { isPresented = false }.buttonStyle(.borderedProminent).keyboardShortcut(.cancelAction)
            }
        }.padding(20).frame(width: 660, height: 390)
            .onAppear { focused.wrappedValue = selected == nil ? nil : .command }
    }
}

struct CheckpointSheet: View {
    let container: Item
    let isRunning: Bool
    let onChange: () -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var checkpointName = ""
    @State private var checkpointList = ""
    @State private var error = ""
    @State private var busy = false
    @State private var currentlyRunning = false
    @State private var confirmEnable = false

    private var controls: CheckpointControls {
        CheckpointControls(
            isRunning: currentlyRunning,
            isBusy: busy,
            checkpointName: checkpointName
        )
    }

    init(container: Item, isRunning: Bool, onChange: @escaping () -> Void) {
        self.container = container
        self.isRunning = isRunning
        self.onChange = onChange
        _currentlyRunning = State(initialValue: isRunning)
    }

    var body: some View {
        Form {
            Section("Docker checkpoints") {
                Text(container.name).font(.headline)
                Text("Checkpoints capture a running container's process state. Docker must have checkpoint support and CRIU enabled.")
                    .font(.caption).foregroundStyle(.secondary)
                Button("Refresh Checkpoints") { refresh() }
                    .disabled(busy)
                Button("Enable Checkpoint Support…") { confirmEnable = true }
                    .disabled(busy)
                    .confirmationDialog(
                        "Enable Docker checkpoint support?",
                        isPresented: $confirmEnable,
                        titleVisibility: .visible
                    ) {
                        Button("Enable and Restart Docker", role: .destructive) {
                            enableSupport()
                        }
                        Button("Cancel", role: .cancel) {}
                    } message: {
                        Text("If needed, Kiln installs CRIU and enables Docker experimental support. Applying the change restarts Docker, so setup is allowed only when no containers are running; existing daemon settings are preserved.")
                    }
                if !checkpointList.isEmpty {
                    ScrollView([.horizontal, .vertical]) {
                        Text(verbatim: checkpointList)
                            .font(.caption.monospaced())
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(minHeight: 50, maxHeight: 120)
                    .accessibilityLabel("Docker checkpoints for \(container.name)")
                }
            }

            Section("Create") {
                TextField("Checkpoint name", text: $checkpointName)
                    .disabled(busy)
                Button("Create Checkpoint") { perform("checkpoint-create") }
                    .disabled(!controls.canCreate)
                    .accessibilityHint(
                        currentlyRunning
                            ? "Saves this container's current process state"
                            : "Start the container before creating a checkpoint"
                    )
            }

            Section("Restore") {
                Button("Restore Checkpoint") { perform("checkpoint-restore") }
                    .disabled(!controls.canRestore)
                    .accessibilityHint(
                        currentlyRunning
                            ? "Stop the container before restoring a checkpoint"
                            : "Restores the named checkpoint and starts the container"
                    )
                Text("Restore requires a stopped container. Creating a checkpoint stops it unless Docker reports otherwise.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            if busy {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text("Working with Docker checkpoints…")
                }
                .accessibilityElement(children: .combine)
            }
            if !error.isEmpty {
                Text(error)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
                    .accessibilityLabel("Checkpoint operation failed")
            }

            HStack {
                Button("Done") { dismiss() }.keyboardShortcut(.cancelAction)
                Spacer()
            }
        }
        .formStyle(.grouped)
        .padding(16)
        .frame(width: 500, height: 520)
        .task { refresh() }
    }

    private func refresh() {
        guard !busy else { return }
        busy = true
        Task {
            await fetchCheckpoints()
            busy = false
        }
    }

    private func fetchCheckpoints() async {
        let reply = await Reply.request(.docker, ["checkpoint-list", container.key])
        checkpointList = reply.output ?? ""
        error = reply.error ?? ""
    }

    private func enableSupport() {
        guard !busy else { return }
        busy = true
        error = ""
        Task {
            let reply = await Reply.request(
                .docker,
                ["checkpoint-enable"],
                timeout: Reply.actionTimeout
            )
            if let failure = reply.error {
                busy = false
                error = failure
                return
            }
            await fetchCheckpoints()
            busy = false
            onChange()
        }
    }

    private func perform(_ action: String) {
        guard !busy else { return }
        let name = checkpointName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !name.isEmpty else { return }
        busy = true
        error = ""
        Task {
            let reply = await Reply.request(
                .docker,
                [action, container.key, name],
                timeout: Reply.actionTimeout
            )
            if let failure = reply.error {
                busy = false
                error = failure
                return
            }
            checkpointList = reply.output ?? "Checkpoint operation completed."
            if action == "checkpoint-create" {
                currentlyRunning = false
                await fetchCheckpoints()
            } else {
                currentlyRunning = true
            }
            busy = false
            onChange()
        }
    }
}

// MARK: - Live stats

