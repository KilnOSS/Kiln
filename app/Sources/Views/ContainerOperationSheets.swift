import SwiftUI

struct RenameContainerSheet: View {
    let item: Item
    let onRename: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @FocusState private var nameFocused: Bool

    private var trimmedName: String {
        name.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.renameProblem(current: item.name, newName: trimmedName)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Rename Container", systemImage: "pencil")
                .font(.title2.bold())
            Text("Current name: \(item.name)")
                .font(.callout)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
            TextField("New name", text: $name, prompt: Text("my-container"))
                .textFieldStyle(.roundedBorder)
                .focused($nameFocused)
                .onSubmit { submit() }
                .accessibilityLabel("New container name")
                .accessibilityHint("Letters, digits, '.', '_' and '-'")
            if !trimmedName.isEmpty, let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Rename") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 460)
        .onAppear { nameFocused = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onRename(trimmedName)
    }
}

struct ResourceLimitsSheet: View {
    let item: Item
    let onApply: (Int, Int) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var cpus = 2
    @State private var memoryMiB = 512

    private var problem: String? {
        ContainerOperations.resourceLimitsProblem(cpus: cpus, memoryMiB: memoryMiB)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Label("Resource Limits for \(item.name)", systemImage: "slider.horizontal.3")
                .font(.title2.bold())
            Text("Changes apply to the existing container without recreating it. Limits are upper bounds, not reservations; keep them within the Docker VM's memory.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)

            Form {
                Stepper("CPUs: \(cpus)", value: $cpus, in: ContainerOperations.cpuRange)
                    .accessibilityLabel("Container CPU limit")
                    .accessibilityValue("\(cpus) CPUs")
                Stepper("Memory: \(memoryMiB) MiB", value: $memoryMiB,
                        in: ContainerOperations.memoryRange, step: 64)
                    .accessibilityLabel("Container memory limit")
                    .accessibilityValue("\(memoryMiB) mebibytes")
            }
            .formStyle(.grouped)

            if let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }

            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Update Limits") { onApply(cpus, memoryMiB) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(20)
        .frame(width: 460, height: 300)
    }
}

struct CommitContainerSheet: View {
    let item: Item
    let onCommit: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var reference: String
    @FocusState private var referenceFocused: Bool

    init(item: Item, onCommit: @escaping (String) -> Void) {
        self.item = item
        self.onCommit = onCommit
        _reference = State(initialValue: ContainerOperations.defaultCommitReference(containerName: item.name))
    }

    private var trimmedReference: String {
        reference.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.imageReferenceProblem(trimmedReference)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Commit Container to Image", systemImage: "camera")
                .font(.title2.bold())
            Text("Creates a new image from \(item.name)'s current filesystem without stopping or changing the container. Ports, volumes and environment settings are not stored in the image.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("Image reference", text: $reference)
                .textFieldStyle(.roundedBorder)
                .focused($referenceFocused)
                .onSubmit { submit() }
                .accessibilityLabel("Committed image reference")
            if let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Commit Image") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 500)
        .onAppear { referenceFocused = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onCommit(trimmedReference)
    }
}

struct RegistryLoginSheet: View {
    let runtime: Runtime
    let onLogin: (String, String, String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var server = "docker.io"
    @State private var username = ""
    @State private var password = ""
    @State private var edited = false
    @FocusState private var focused: Field?

    private enum Field { case server, username, password }

    private var trimmedServer: String {
        server.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var trimmedUsername: String {
        username.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.registryServerProblem(trimmedServer)
            ?? ContainerOperations.registryUsernameProblem(trimmedUsername)
            ?? ContainerOperations.registryPasswordProblem(password)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Registry Login", systemImage: "key")
                .font(.title2.bold())
            Text("Signs \(runtime.title) in to a registry. The password or access token is sent to the engine on standard input and is stored only by the runtime; Kiln does not save it.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            Form {
                TextField("Registry", text: $server, prompt: Text("docker.io"))
                    .focused($focused, equals: .server)
                    .onSubmit { focused = .username }
                TextField("Username", text: $username)
                    .focused($focused, equals: .username)
                    .onSubmit { focused = .password }
                SecureField("Password or access token", text: $password)
                    .focused($focused, equals: .password)
                    .onSubmit { submit() }
            }
            .formStyle(.grouped)
            if edited, let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Log In") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 480)
        .onAppear { focused = .username }
        .onChange(of: server) { edited = true }
        .onChange(of: username) { edited = true }
        .onChange(of: password) { edited = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onLogin(trimmedServer, trimmedUsername, password)
    }
}

struct RegistryLogoutSheet: View {
    let runtime: Runtime
    let onLogout: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var server = ""
    @State private var edited = false
    @FocusState private var serverFocused: Bool

    private var trimmedServer: String {
        server.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.registryServerProblem(trimmedServer)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Registry Logout", systemImage: "key.slash")
                .font(.title2.bold())
            Text("Removes the stored credentials for a registry from \(runtime.title). Running containers are not affected.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("Registry", text: $server, prompt: Text("ghcr.io"))
                .textFieldStyle(.roundedBorder)
                .focused($serverFocused)
                .onSubmit { submit() }
                .accessibilityLabel("Registry server to log out of")
            if edited, let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Log Out") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 460)
        .onAppear { serverFocused = true }
        .onChange(of: server) { edited = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onLogout(trimmedServer)
    }
}

struct NetworkAttachTarget: Identifiable {
    let item: Item
    let connect: Bool

    var id: String { item.key + (connect ? ":connect" : ":disconnect") }
}

struct NetworkAttachSheet: View {
    let target: NetworkAttachTarget
    let onApply: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var container = ""
    @State private var edited = false
    @FocusState private var containerFocused: Bool

    private var trimmedContainer: String {
        container.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.containerNameProblem(trimmedContainer)
    }

    private var verb: String {
        target.connect ? "Connect" : "Disconnect"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("\(verb) Container", systemImage: target.connect ? "link.badge.plus" : "link.badge.minus")
                .font(.title2.bold())
            Text(target.connect
                 ? "Connects a container to the network \(target.item.name)."
                 : "Disconnects a container from the network \(target.item.name). Other networks the container belongs to are unchanged, and Kiln never forces the disconnect.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("Container name or ID", text: $container, prompt: Text("my-container"))
                .textFieldStyle(.roundedBorder)
                .focused($containerFocused)
                .onSubmit { submit() }
                .accessibilityLabel("Container name or ID")
            if edited, let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button(verb) { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 480)
        .onAppear { containerFocused = true }
        .onChange(of: container) { edited = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onApply(trimmedContainer)
    }
}

struct TagImageSheet: View {
    let source: String
    let runtime: Runtime
    let onTag: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var target = ""
    @FocusState private var targetFocused: Bool

    private var trimmedTarget: String {
        target.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.imageTagProblem(source: source, target: trimmedTarget)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Tag Image", systemImage: "tag")
                .font(.title2.bold())
            Text("Creates another reference for the same image in \(runtime.title). No image data is copied.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            VStack(alignment: .leading, spacing: 4) {
                Text("Source image").font(.caption).foregroundStyle(.secondary)
                Text(source)
                    .font(.callout.monospaced())
                    .textSelection(.enabled)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }
            TextField("New reference", text: $target,
                      prompt: Text("registry.example.com/my-app:latest"))
                .textFieldStyle(.roundedBorder)
                .focused($targetFocused)
                .onSubmit { submit() }
                .accessibilityLabel("New image reference")
            if !trimmedTarget.isEmpty, let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Tag") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 500)
        .onAppear { targetFocused = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onTag(trimmedTarget)
    }
}

struct PushImageSheet: View {
    let runtime: Runtime
    let onPush: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var reference: String
    @FocusState private var referenceFocused: Bool

    init(reference: String, runtime: Runtime, onPush: @escaping (String) -> Void) {
        self.runtime = runtime
        self.onPush = onPush
        _reference = State(initialValue: reference)
    }

    private var trimmedReference: String {
        reference.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private var problem: String? {
        ContainerOperations.imageReferenceProblem(trimmedReference)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Push Image", systemImage: "arrow.up.circle")
                .font(.title2.bold())
            Text("Uploads the image to its registry from \(runtime.title). Make sure the reference includes the registry repository and tag, and use Registry Login… first if the registry needs credentials.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("Image reference", text: $reference,
                      prompt: Text("registry.example.com/my-app:latest"))
                .textFieldStyle(.roundedBorder)
                .focused($referenceFocused)
                .onSubmit { submit() }
                .accessibilityLabel("Image reference to push")
            if let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Push Image") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 520)
        .onAppear { referenceFocused = true }
    }

    private func submit() {
        guard problem == nil else { return }
        onPush(trimmedReference)
    }
}

struct StopTimeoutSheet: View {
    let item: Item
    let runtime: Runtime
    let onStop: (Int) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var seconds = ContainerOperations.defaultStopTimeout

    private var problem: String? {
        ContainerOperations.stopTimeoutProblem(seconds)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Stop with Timeout", systemImage: "timer")
                .font(.title2.bold())
            Text("Stops \(item.name) on \(runtime.title) and waits up to \(seconds) second\(seconds == 1 ? "" : "s") for it to exit cleanly before forcing it down.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            Form {
                Stepper("Grace period: \(seconds) s", value: $seconds,
                        in: ContainerOperations.stopTimeoutRange)
                    .accessibilityLabel("Stop grace period")
                    .accessibilityValue("\(seconds) seconds")
            }
            .formStyle(.grouped)
            if let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Stop Container") { submit() }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(20)
        .frame(width: 470, height: 270)
    }

    private func submit() {
        guard problem == nil else { return }
        onStop(seconds)
    }
}

struct KillContainerSheet: View {
    let item: Item
    let runtime: Runtime
    let onKill: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var signal = "KILL"

    private var normalizedSignal: String {
        ContainerOperations.normalizedKillSignal(signal) ?? "KILL"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Kill Container", systemImage: "xmark.octagon")
                .font(.title2.bold())
            Text("Sends SIG\(normalizedSignal) to the main process of \(item.name) on \(runtime.title). The container and its data are kept; KILL terminates immediately while TERM asks the process to exit cleanly.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            Form {
                Picker("Signal", selection: $signal) {
                    ForEach(ContainerOperations.killSignals, id: \.self) { value in
                        Text("SIG\(value)").tag(value)
                    }
                }
                .accessibilityLabel("Kill signal")
            }
            .formStyle(.grouped)
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Send Signal", role: .destructive) { submit() }
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(20)
        .frame(width: 500, height: 300)
    }

    private func submit() {
        onKill(normalizedSignal)
    }
}
