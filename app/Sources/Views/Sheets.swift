import SwiftUI
import AppKit
struct CreateSheet: View {
    let resource: Resource
    @Binding var name: String
    @Binding var isPresented: Bool
    let focused: FocusState<WorkspaceField?>.Binding
    let onCreate: () -> Void

    var body: some View {
        Form {
            Text(resource == .networks ? "Create network" : "Create volume").font(.headline)
            TextField("Name", text: $name)
                .focused(focused, equals: .name)
                .onSubmit { onCreate() }
            HStack {
                Button("Cancel") { isPresented = false }.keyboardShortcut(.cancelAction)
                Spacer()
                Button("Create") { onCreate() }
                    .disabled(name.isEmpty)
                    .keyboardShortcut(.defaultAction)
                    .accessibilityHint(name.isEmpty ? "Enter a name to enable Create" : "")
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
    @Binding var network: String
    @Binding var volume: String
    @Binding var folder: String
    @Binding var profile: String
    @Binding var isPresented: Bool
    let focused: FocusState<WorkspaceField?>.Binding
    let onPull: () -> Void
    let onRun: () -> Void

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
                                if panel.runModal() == .OK, let url = panel.url { folder = url.path }
                            } label: {
                                Label("Share folder…", systemImage: "folder")
                            }
                            if !folder.isEmpty {
                                Text(folder).lineLimit(1).truncationMode(.middle).help(folder)
                                Button("Clear") { folder = "" }
                            }
                        }
                        Text("The container can read all files in this folder at /workspace.")
                            .font(.caption).foregroundStyle(.secondary)
                        TextField("Local TCP port", text: $port, prompt: Text("8080:80 (optional)"))
                    }
                } else {
                    // Docker has no per-container presets: the guest's own
                    // defaults (set in vm.json) apply, so only the published
                    // port is configurable here.
                    Section("Network") {
                        TextField("Published port", text: $port, prompt: Text("8080:80 (optional)"))
                        Text("Forwards a guest port to 127.0.0.1 on this Mac, so http://127.0.0.1:8080 reaches the container. CPU and memory use the VM's guest defaults.")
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
                Button("Run") { onRun() }.keyboardShortcut(.defaultAction).disabled(image.isEmpty || name.isEmpty)
                    .accessibilityHint(image.isEmpty || name.isEmpty ? "Enter an image and a name to enable Run" : "")
            }
            .modifier(GlassBar())
        }
        .frame(width: 480, height: 620)
        .onAppear { focused.wrappedValue = .image }
    }
}

struct ComposeSheet: View {
    /// Built once instead of recreating the array literal and calling
    /// `.capitalized` for every action on every body pass.
    private struct ComposeAction: Identifiable {
        let id: String
        let title: String
    }
    private static let actions = [
        ComposeAction(id: "config", title: "Config"),
        ComposeAction(id: "pull", title: "Pull"),
        ComposeAction(id: "up", title: "Up"),
        ComposeAction(id: "ps", title: "Ps"),
        ComposeAction(id: "stop", title: "Stop"),
        ComposeAction(id: "down", title: "Down"),
    ]

    let composeFile: String
    @Binding var project: String
    @Binding var isPresented: Bool
    let focused: FocusState<WorkspaceField?>.Binding
    let onAction: (String) -> Void

    var body: some View {
        let missingProject = project.isEmpty
        Form {
            Text("Docker Compose").font(.title2.bold())
            Text(composeFile).lineLimit(2).truncationMode(.middle)
            Text("Only use trusted, self-contained projects. Kiln validates paths and stages local files; unsupported keys stop with an error.").foregroundStyle(.secondary)
            TextField("Project name", text: $project)
                .focused(focused, equals: .project)
                .onSubmit { onAction("up") }
            HStack {
                Button("Cancel") { isPresented = false }.keyboardShortcut(.cancelAction)
                Spacer()
                ForEach(Self.actions) { action in
                    let hint = missingProject ? "Enter a project name to enable \(action.title)" : ""
                    if action.id == "up" {
                        Button(action.title) { onAction(action.id) }
                            .keyboardShortcut(.defaultAction)
                            .disabled(missingProject)
                            .accessibilityHint(hint)
                    } else {
                        Button(action.title) { onAction(action.id) }
                            .disabled(missingProject)
                            .accessibilityHint(hint)
                    }
                }
            }
        }.padding(24).frame(width: 460)
            .onAppear { focused.wrappedValue = .project }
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

// MARK: - Live stats

