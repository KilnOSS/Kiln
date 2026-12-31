import SwiftUI
import AppKit

/// Dev Containers sheet: pick a workspace folder, preview the engine's plan
/// (`devcontainer config`, no runtime calls), then optionally start it
/// (`devcontainer up`). The provider is explicit — Apple Container by
/// default, the Kiln Docker VM only when chosen here — and is never silently
/// swapped for the other runtime. Mirrors the Compose sheet's in-sheet
/// progress, error banner and bounded output, and keeps warnings in their
/// own section instead of burying them in the output text.
struct DevContainersSheet: View {
    /// Called after a successful `up`, and after a `postCreateCommand`
    /// failure that leaves the container running, so the workspace can
    /// refresh the right provider's inventory.
    let onUpFinished: (Runtime) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var folder = ""
    @State private var selectionError: String?
    /// Apple first, always: opening the sheet never inherits a Docker choice
    /// from the sidebar runtime picker.
    @State private var provider: Runtime = .apple
    @State private var plan: Item?
    @State private var output: String?
    @State private var error: String?
    @State private var busyAction: String?
    @State private var createdContainer: String?

    private var busy: Bool { busyAction != nil }
    private var canAct: Bool { !folder.isEmpty && selectionError == nil && !busy }

    /// The Docker staged-bind caveat is an engine output line today, not a
    /// structured warning, so the sheet also states it plainly whenever a
    /// Docker plan contains a bind mount.
    private var showsDockerBindCaveat: Bool {
        provider == .docker
            && plan?.devcontainerMounts?.contains { $0.kind == "bind" } == true
    }

    private var warnings: [String] { plan?.devcontainerWarnings ?? [] }

    var body: some View {
        Form {
            Section {
                HStack(spacing: 12) {
                    Image(systemName: "chevron.left.forwardslash.chevron.right")
                        .font(.title2).foregroundStyle(.tint)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Dev Container").font(.title2.bold())
                        Text("Preview or start a workspace from its devcontainer.json. Apple Container is the default; Kiln never falls back to the other runtime.")
                            .font(.callout).foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }

            if let error {
                Section {
                    DevContainerErrorBanner(error: error) { self.error = nil }
                }
            }

            Section("Project") {
                HStack {
                    Text(folder.isEmpty ? "No folder selected" : folder)
                        .lineLimit(1).truncationMode(.middle).help(folder)
                        .foregroundStyle(folder.isEmpty ? .secondary : .primary)
                        .accessibilityLabel("Dev Container workspace folder")
                        .accessibilityValue(folder.isEmpty ? "None selected" : folder)
                    Spacer()
                    Button("Choose Folder…") { chooseFolder() }
                        .disabled(busy)
                        .accessibilityHint("Choose a folder containing .devcontainer/devcontainer.json or .devcontainer.json")
                }
                if let selectionError {
                    Label(selectionError, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityLabel("Folder problem. \(selectionError)")
                } else if folder.isEmpty {
                    Text("Choose a folder containing .devcontainer/devcontainer.json or .devcontainer.json.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Picker("Provider", selection: $provider) {
                    Text("Apple Container").tag(Runtime.apple)
                    Text("Kiln Docker VM").tag(Runtime.docker)
                }
                .disabled(busy)
                .accessibilityLabel("Dev Container provider")
                .accessibilityHint("Apple Container is the default. Choosing the Docker VM runs only there and never falls back.")
                Text(provider == .docker
                     ? "The Docker VM must already be running; Kiln will not start it here and will not fall back to Apple Container. Bind mounts are staged into the guest (see Warnings) unless a folder is a configured live read-write share."
                     : "Runs with Apple Container. If this fails, Kiln reports the error instead of silently using the Docker VM.")
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }

            if let busyAction {
                Section("Progress") {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(busyAction == "up" ? "Starting the Dev Container…" : "Reading the devcontainer plan…")
                    }
                    .accessibilityElement(children: .combine)
                    .accessibilityLabel(busyAction == "up" ? "Starting Dev Container in progress" : "Reading Dev Container plan in progress")
                }
            }

            if let createdContainer {
                Section("Created") {
                    Label(
                        "\(createdContainer) is running detached on \(provider.title).",
                        systemImage: "checkmark.circle.fill"
                    )
                    .foregroundStyle(.green)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityLabel("Dev Container created. \(createdContainer) is running detached on \(provider.title).")
                    Text("Starting is additive: Kiln does not delete this container. There is no devcontainer down action — stop or remove it from the Containers list when you are done.")
                        .font(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            if let plan {
                planSection(plan)
            }

            if !warnings.isEmpty || showsDockerBindCaveat {
                Section("Warnings") {
                    ForEach(Array(warnings.enumerated()), id: \.offset) { _, warning in
                        Label(warning, systemImage: "exclamationmark.triangle.fill")
                            .foregroundStyle(.orange)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    if showsDockerBindCaveat {
                        Label(
                            "Docker bind mounts are staged into the guest at run time. A mount outside a configured live read-write share is a read-only snapshot, not a live view of the Mac folder — edits on the Mac will not appear inside the container, and files written in the container will not appear on the Mac.",
                            systemImage: "exclamationmark.triangle.fill"
                        )
                        .foregroundStyle(.orange)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityLabel("Warning. Docker bind mounts are staged into the guest at run time. A mount outside a configured live read-write share is a read-only snapshot, not a live view of the Mac folder.")
                    }
                }
                .accessibilityElement(children: .contain)
                .accessibilityLabel(
                    "Dev Container warnings. "
                        + warnings.joined(separator: " ")
                        + (showsDockerBindCaveat
                            ? " Docker bind mounts are staged read-only snapshots unless a configured live read-write share covers them."
                            : ""))
            }

            if let output, !output.isEmpty {
                Section("Output") {
                    ScrollView([.horizontal, .vertical]) {
                        Text(verbatim: output)
                            .font(.body.monospaced())
                            .textSelection(.enabled)
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .frame(minHeight: 60, maxHeight: 160)
                    .accessibilityLabel("Dev Container output")
                }
            }

            Section {
                footer()
            }
        }
        .formStyle(.grouped)
        .padding(4)
        .frame(minWidth: 540, idealWidth: 620, maxWidth: 720, minHeight: 400, idealHeight: 500, maxHeight: 620)
        .onChange(of: provider) {
            // A plan previewed for one provider must not be presented — or
            // started — as the other runtime's plan.
            plan = nil
            createdContainer = nil
            error = nil
        }
        .onChange(of: folder) {
            plan = nil
            output = nil
            createdContainer = nil
        }
    }

    @ViewBuilder
    private func planSection(_ plan: Item) -> some View {
        let containerName = plan.devcontainerContainer ?? plan.key
        let displayName = plan.name.isEmpty || plan.name == containerName ? nil : plan.name
        Section("Plan") {
            if let displayName {
                planRow("Name", displayName)
            }
            planRow("Container", containerName.isEmpty ? "—" : containerName)
            planRow("Provider", providerTitle(plan.devcontainerProvider ?? provider.rawValue))
            if let image = plan.devcontainerImage, !image.isEmpty {
                planRow("Image", plan.devcontainerBuilt == true ? "\(image) (built)" : image)
            }
            if let user = plan.devcontainerUser, !user.isEmpty {
                planRow("User", user)
            }
            if let config = plan.devcontainerConfig, !config.isEmpty {
                planRow("Config", config)
            }
            if let workspace = plan.devcontainerWorkspace, !workspace.isEmpty,
               let workspaceFolder = plan.devcontainerWorkspaceFolder, !workspaceFolder.isEmpty {
                planRow("Workspace", "\(workspace) → \(workspaceFolder)")
            } else if let workspaceFolder = plan.devcontainerWorkspaceFolder, !workspaceFolder.isEmpty {
                planRow("Workspace folder", workspaceFolder)
            }
            if let count = plan.devcontainerPostCreateCommandCount, count > 0 {
                planRow("postCreateCommand", "\(count) step\(count == 1 ? "" : "s")")
            }
            if let ports = plan.devcontainerPorts, !ports.isEmpty {
                planRowLabel("Ports (loopback only)")
                ForEach(Array(ports.enumerated()), id: \.offset) { _, port in
                    portRow(port)
                }
            }
            if let mounts = plan.devcontainerMounts, !mounts.isEmpty {
                planRowLabel("Mounts")
                ForEach(Array(mounts.enumerated()), id: \.offset) { _, mount in
                    let access = (mount.readOnly ?? false) ? "read-only" : "read-write"
                    let kind = mount.kind.map { "\($0), " } ?? ""
                    planRow(mount.target, "\(mount.source) (\(kind)\(access))")
                }
            }
        }
    }

    private func planRow(_ label: String, _ value: String) -> some View {
        LabeledContent(label) {
            Text(value)
                .lineLimit(3)
                .truncationMode(.middle)
                .help(value)
                .textSelection(.enabled)
                .accessibilityLabel(label)
                .accessibilityValue(value)
        }
        .accessibilityElement(children: .contain)
    }

    private func planRowLabel(_ label: String) -> some View {
        Text(label).font(.callout.weight(.semibold))
    }

    private func portText(_ port: DevContainerPort) -> String {
        switch (port.hostPort, port.containerPort) {
        case let (host?, guest?) where host != guest:
            return "127.0.0.1:\(host) → container:\(guest)"
        case let (host?, _):
            return "127.0.0.1:\(host)"
        case let (_, guest?):
            return "container:\(guest)"
        default:
            return port.url ?? "—"
        }
    }

    @ViewBuilder
    private func portRow(_ port: DevContainerPort) -> some View {
        let text = portText(port)
        if let urlString = port.url, let url = URL(string: urlString) {
            Link(destination: url) {
                Label(text, systemImage: "link")
            }
            .accessibilityLabel("Open \(text)")
            .help(urlString)
        } else {
            Text(text).textSelection(.enabled)
        }
    }

    private func providerTitle(_ raw: String) -> String {
        switch raw {
        case "apple": Runtime.apple.title
        case "docker": Runtime.docker.title
        default: raw
        }
    }

    private func footer() -> some View {
        HStack {
            Button("Done") { dismiss() }
                .keyboardShortcut(.cancelAction)
                .accessibilityHint("Closes this sheet; a running action continues in the background")
            Spacer()
            if busy {
                Text("You can close this while the action runs.")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Button("Preview") { preview() }
                .disabled(!canAct)
                .accessibilityHint(
                    !canAct
                        ? "Choose a valid Dev Container folder first"
                        : "Asks the engine for the plan; no runtime calls are made")
            Button("Up") { up() }
                .buttonStyle(.borderedProminent)
                .disabled(!canAct)
                .accessibilityHint(
                    !canAct
                        ? "Choose a valid Dev Container folder first"
                        : "Builds or pulls the image, starts the container detached and runs postCreateCommand")
        }
    }

    // MARK: - Actions

    private func chooseFolder() {
        let panel = NSOpenPanel()
        panel.title = "Choose Dev Container Folder"
        panel.prompt = "Choose"
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        folder = url.path(percentEncoded: false)
        selectionError = Self.selectionError(forFolder: folder)
        error = nil
    }

    /// Local mirror of the engine's discovery: exactly one of
    /// `.devcontainer/devcontainer.json` or `.devcontainer.json` must exist.
    /// The engine still validates everything else and its error text wins.
    static func selectionError(forFolder folder: String) -> String? {
        let nested = (folder as NSString)
            .appendingPathComponent(".devcontainer/devcontainer.json")
        let flat = (folder as NSString).appendingPathComponent(".devcontainer.json")
        let manager = FileManager.default
        func isUsableConfig(_ path: String) -> Bool {
            var isDirectory = ObjCBool(false)
            return manager.fileExists(atPath: path, isDirectory: &isDirectory)
                && !isDirectory.boolValue
                && manager.isReadableFile(atPath: path)
        }
        let hasNested = isUsableConfig(nested)
        let hasFlat = isUsableConfig(flat)
        if hasNested && hasFlat {
            return "Both \(nested) and \(flat) exist; remove or rename one so Kiln does not guess which devcontainer to use."
        }
        if !hasNested && !hasFlat {
            return "No .devcontainer/devcontainer.json or .devcontainer.json found under \(folder). Choose the project folder that contains the devcontainer config."
        }
        return nil
    }

    private func preview() {
        guard canAct else { return }
        let target = folder
        let selectedProvider = provider
        busyAction = "config"
        error = nil
        createdContainer = nil
        Task {
            let reply = await Reply.request(
                provider: "devcontainer",
                ["config", target, selectedProvider.rawValue],
                timeout: Reply.listingTimeout
            )
            busyAction = nil
            if let failure = reply.error {
                error = failure
                AccessibilityNotification.Announcement(
                    "Dev Container preview failed. " + String(failure.suffix(200))
                ).post()
                return
            }
            plan = reply.items?.first
            output = reply.output ?? ""
            AccessibilityNotification.Announcement("Dev Container plan ready").post()
        }
    }

    private func up() {
        guard canAct else { return }
        let target = folder
        let selectedProvider = provider
        busyAction = "up"
        error = nil
        createdContainer = nil
        Task {
            let reply = await Reply.request(
                provider: "devcontainer",
                ["up", target, selectedProvider.rawValue],
                timeout: Reply.actionTimeout
            )
            busyAction = nil
            if let failure = reply.error {
                error = failure
                // A postCreateCommand failure leaves the container running;
                // refresh so it appears in the Containers list.
                if failure.contains("left running") {
                    onUpFinished(selectedProvider)
                }
                AccessibilityNotification.Announcement(
                    "Dev Container up failed. " + String(failure.suffix(200))
                ).post()
                return
            }
            plan = reply.items?.first
            output = reply.output ?? ""
            let name = plan?.devcontainerContainer ?? plan?.key
            createdContainer = (name?.isEmpty == false) ? name : nil
            onUpFinished(selectedProvider)
            AccessibilityNotification.Announcement(
                createdContainer.map { "Dev Container \($0) created on \(selectedProvider.title)" }
                    ?? "Dev Container created on \(selectedProvider.title)"
            ).post()
        }
    }
}

/// Errors stay in the sheet as a dismissible banner, showing the engine's
/// own text verbatim (same pattern as the Compose sheet).
private struct DevContainerErrorBanner: View {
    let error: String
    let onDismiss: () -> Void

    var body: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(.orange)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text("Dev Container action failed").font(.callout.weight(.semibold))
                Text(error)
                    .font(.callout)
                    .lineLimit(6)
                    .textSelection(.enabled)
                    .help(error)
            }
            .accessibilityElement(children: .combine)
            .accessibilityLabel("Dev Container error")
            .accessibilityValue(error)
            Spacer(minLength: 8)
            Button {
                onDismiss()
            } label: {
                Image(systemName: "xmark")
            }
            .buttonStyle(.borderless)
            .accessibilityLabel("Dismiss Dev Container error")
        }
        .padding(10)
        .background(Color.orange.opacity(0.12), in: RoundedRectangle(cornerRadius: 8))
    }
}
