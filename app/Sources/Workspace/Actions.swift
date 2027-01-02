import AppKit
import SwiftUI
import UniformTypeIdentifiers

extension Workspace {
    func namespace(of item: Item) -> String {
        if let namespace = item.k8s?.namespace, !namespace.isEmpty { return namespace }
        let parts = item.key.split(separator: "/")
        return parts.count >= 3 ? String(parts[1]) : "default"
    }

    func podLogs(_ item: Item) {
        logTarget = PodLogTarget(namespace: namespace(of: item), pod: item.name)
    }

    @ViewBuilder func serviceActions(_ row: Row) -> some View {
        let item = row.item
        let namespace = namespace(of: item)
        let target = "svc/\(item.name)"
        if let forward = forwards.first(where: {
            $0.namespace == namespace && $0.target == target
        }) {
            Button("Open \(forward.url.absoluteString)") {
                NSWorkspace.shared.open(forward.url)
            }
            Button("Copy Local URL") { copy(forward.url.absoluteString) }
            Button("Stop Forward on \(forward.localPort)") { stopForward(forward) }
                .disabled(forwardBusy != nil)
        } else {
            Button("Forward Port…") {
                forwardRequest = K8sForwardRequest(
                    namespace: namespace,
                    service: item.name,
                    remotePorts: K8sPorts.numbers(item.k8s?.ports)
                )
            }
        }
        if let clusterIP = item.k8s?.clusterIP, !clusterIP.isEmpty {
            Button("Copy Cluster IP") { copy(clusterIP) }
        }
        Button("Copy Service Name") { copy(item.name) }
    }

    /// Stops the tunnel first and only forgets the forward when the engine
    /// reports success. A failure keeps the row so nothing is removed silently.
    func stopForward(_ forward: K8sForward) {
        guard forwardBusy == nil else { return }
        forwardBusy = forward.localPort
        Task {
            let reply = await Reply.request(
                runtime, ["k8s-forward-stop", String(forward.localPort)]
            )
            forwardBusy = nil
            if let error = reply.error {
                title = "Stop Forward"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Stopping the forward failed. \(error)").post()
            } else {
                forwards.removeAll { $0.localPort == forward.localPort }
                AccessibilityNotification.Announcement(
                    "Stopped forwarding on 127.0.0.1:\(forward.localPort)").post()
            }
        }
    }

    func fetchKubeconfig() {
        guard !kubeconfigBusy else { return }
        kubeconfigBusy = true
        Task {
            let reply = await Reply.request(
                runtime, ["k8s-kubeconfig"], timeout: Reply.actionTimeout)
            kubeconfigBusy = false
            if let error = reply.error {
                title = "Kubeconfig"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Kubeconfig failed. \(error)").post()
                return
            }
            let output = reply.output ?? ""
            if let path = Self.kubeconfigPath(in: output) {
                kubeconfig = KubeconfigInfo(path: path)
                AccessibilityNotification.Announcement("Kubeconfig ready").post()
            } else {
                // Never guess a path, and never show file contents.
                title = "Kubeconfig"
                message = output.isEmpty
                    ? "The engine returned no kubeconfig path." : output
                showResult = true
            }
        }
    }

    private static func kubeconfigPath(in output: String) -> String? {
        for line in output.split(separator: "\n") {
            let text = line.trimmingCharacters(in: .whitespaces)
            if text.hasPrefix("Wrote ") {
                let path = String(text.dropFirst("Wrote ".count))
                if !path.isEmpty { return path }
            }
        }
        return nil
    }

    func copy(_ value: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        AccessibilityNotification.Announcement("Copied \(value)").post()
    }

    var stopTitle: String {
        "Stop " + runtime.title + " and interrupt its workloads?"
    }

    var removalTitle: String {
        "Remove \(removal?.item.name ?? "resource")?"
    }

    func resetForResource() {
        // Backstop for every navigation path (menu ⌘6/⌘7 and the palette
        // bypass the catalog's Apple gate): Kubernetes pages are Docker-only,
        // so an Apple session restored or steered onto one lands on Containers.
        // Setting `resource` here re-fires `onChange(of: resource)` once.
        if runtime == .apple && resource.isKubernetes {
            resource = .containers
            return
        }
        query = ""
        k8sStatusFilter = ""
        k8sStatuses = []
        snapshot = nil
        baseRows = []
        rows = []
        selection = nil
        selectedRows = []
        pending = [:]
        settled = []
        inFlight = []
    }

    func resetForRuntime(_ old: Runtime, _ new: Runtime) {
        // A runtime switch must never be served from a warm cache, and it
        // cancels work aimed at the runtime being left behind.
        inventory.invalidate(old)
        inventory.invalidate(new)
        resetForResource()
        composeFilter = nil
        composeError = nil
        composeOutput = nil
        k8sStatus = nil
        if capabilities.runtime != new.rawValue {
            capabilities = .unknown
        }
        if new == .apple && resource.isKubernetes {
            resource = .containers
        }
    }

    func resetComposeOutput() {
        composeError = nil
        composeOutput = nil
    }

    func startQuickDatabase(
        _ preset: QuickDatabasePreset,
        name: String,
        hostPort: Int,
        password: String
    ) {
        guard !busy,
              (1...65_535).contains(hostPort),
              !name.isEmpty,
              name.utf8.count <= 63,
              name.first?.isASCII == true,
              name.first?.isLetter == true || name.first?.isNumber == true,
              name.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || "_.-".contains($0)) }),
              !preset.requiresPassword || !password.isEmpty
        else { return }

        let provider = runtime
        let slug = String(name.lowercased().prefix(48))
        let suffix = String(UUID().uuidString.replacingOccurrences(of: "-", with: "").prefix(8).lowercased())
        let volume = "kiln-\(slug)-data-\(suffix)"
        let environment = preset.environment(password: password)
        busy = true
        AccessibilityNotification.Announcement("Starting \(preset.title)").post()

        Task {
            let created = await Reply.request(
                provider,
                ["create-volume", volume],
                timeout: Reply.actionTimeout
            )
            if let error = created.error {
                busy = false
                title = "Could not create database storage"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Could not create \(preset.title) storage. \(error)"
                ).post()
                return
            }

            var args: [String]
            if provider == .apple {
                args = [
                    "launch", name, preset.image, "balanced",
                    "\(hostPort):\(preset.port)", "", "\(volume):\(preset.dataDirectory)", "",
                ]
                for value in environment {
                    args.append(contentsOf: ["--env", value])
                }
                args.append("--")
            } else {
                args = [
                    "run-published", name, preset.image, "\(hostPort):\(preset.port)",
                    "-v", "\(volume):\(preset.dataDirectory)",
                ]
                for value in environment {
                    args.append(contentsOf: ["-e", value])
                }
            }
            let launched = await Reply.request(provider, args, timeout: Reply.actionTimeout)
            busy = false
            inventory.invalidate(provider)
            if runtime == provider { refresh = UUID() }

            if let error = launched.error {
                let cleanup = await Reply.request(
                    provider,
                    ["delete", "volume", volume],
                    timeout: Reply.actionTimeout
                )
                let cleanupError = cleanup.error.map { "\nStorage cleanup also failed: \($0)" } ?? ""
                title = "Could not start \(preset.title)"
                message = error + cleanupError
                showResult = true
                AccessibilityNotification.Announcement(
                    "Could not start \(preset.title). \(error)"
                ).post()
                return
            }

            var details = [
                "\(preset.title) is running.",
                "Endpoint: 127.0.0.1:\(hostPort)",
                "Container: \(name)",
                "Persistent volume: \(volume)",
            ]
            if let username = preset.username {
                details.append("Username: \(username)")
            }
            if let database = preset.databaseName {
                details.append("Database: \(database)")
            }
            if preset.requiresPassword {
                details.append("Password: \(password)")
                details.append("Kiln does not save this password; copy it now.")
            } else {
                details.append("Authentication: disabled; access is limited to this Mac.")
            }
            title = "\(preset.title) ready"
            message = details.joined(separator: "\n")
            showResult = true
            AccessibilityNotification.Announcement("\(preset.title) is running").post()
        }
    }

    func newItem() {
        // ⌘N reaches here from the menu even while a sheet is presented or
        // the list has not loaded; the toolbar already hides/disables those
        // states, so enforce them here instead of stacking a second sheet
        // or discarding the open sheet's fields.
        guard !resource.isKubernetes, !busy, !showPalette,
              !commandContext.blockingSheetPresented,
              snapshot?.items != nil else { return }
        if resource == .machines {
            machineName = ""
            machineCPUs = 2
            machineMemory = 2048
            showMachineCreate = true
        } else if resource == .networks || resource == .volumes {
            name = ""
            ipv6Enabled = false
            ipv6Subnet = ""
            showCreate = true
        } else { prepareRun() }
    }

    func deleteSelected() {
        // ⌘⌫ is also the standard text-editing shortcut (delete to start of
        // line) and the menu fires it while a sheet or palette field is
        // focused. Never delete a row from behind a sheet, the palette, or
        // a focused text field; and never mid-action for the same row.
        guard !busy, !showPalette, !commandContext.blockingSheetPresented else { return }
        if let responder = NSApp.keyWindow?.firstResponder, responder is NSTextView { return }
        if let row = commandSelectedRow, inFlight.contains(row.item.key) { return }
        if resource == .machines {
            guard let row = rows.first(where: { $0.id == selection }) else { return }
            machineDelete = row.item
            return
        }
        if resource == .containers, selectedContainerRows.count > 1 {
            confirmBatchDelete = true
            return
        }
        guard let row = commandSelectedRow else { return }
        removal = RemovalRequest(item: row.item, resource: resource)
        confirmDelete = true
    }

    func beginBatchAction(_ verb: String) {
        let targets = selectedContainerRows
        guard resource == .containers, !targets.isEmpty, !busy else { return }
        guard targets.allSatisfy({ !inFlight.contains($0.item.key) }) else {
            title = "Batch Action"
            message = "Wait for the selected container actions to finish before starting another batch."
            showResult = true
            return
        }
        if let problem = ContainerBatchAction.problem(
            verb,
            selectedCount: targets.count,
            runningCount: targets.filter(\.running).count
        ) {
            title = "Batch \(verb.capitalized)"
            message = problem
            showResult = true
            return
        }
        if verb == "delete" {
            confirmBatchDelete = true
        } else {
            performBatchAction(verb)
        }
    }

    func performBatchAction(_ verb: String) {
        let targets = selectedContainerRows
        guard resource == .containers, !targets.isEmpty, !busy else { return }
        let provider = runtime
        let overlay = PendingAction.forAction(verb)
        busy = true
        for row in targets {
            inFlight.insert(row.item.key)
            if let overlay { pending[row.item.key] = overlay }
        }
        rebuildRows()
        AccessibilityNotification.Announcement(
            "\(verb.capitalized) \(targets.count) selected containers").post()
        Task {
            var failures: [String] = []
            for row in targets {
                let args = verb == "delete"
                    ? ["delete", "container", row.item.key]
                    : [verb, row.item.key]
                let reply = await Reply.request(
                    provider,
                    args,
                    timeout: Reply.actionTimeout
                )
                if let error = reply.error {
                    failures.append("\(row.name): \(error)")
                    pending[row.item.key] = nil
                    inFlight.remove(row.item.key)
                    settled.remove(row.item.key)
                } else if overlay != nil {
                    settled.insert(row.item.key)
                } else {
                    inFlight.remove(row.item.key)
                }
            }
            busy = false
            inventory.invalidate(provider)
            if runtime == provider { refresh = UUID() }
            if !failures.isEmpty {
                title = "Batch \(verb.capitalized) Incomplete"
                message = failures.joined(separator: "\n")
                showResult = true
                AccessibilityNotification.Announcement(
                    "Batch \(verb) completed with \(failures.count) failures").post()
            }
        }
    }

    /// On-demand only: no request is made until the user asks. A failure is
    /// shown as text in the alert and never interrupts the workspace.
    func checkForUpdates() {
        guard !checkingForUpdates else { return }
        checkingForUpdates = true
        Task {
            let status = await UpdateChecker.check()
            checkingForUpdates = false
            updateStatus = status
            showUpdate = true
            AccessibilityNotification.Announcement(status.message).post()
        }
    }

    func create() {
        guard !name.isEmpty else { return }
        showCreate = false
        if resource == .networks {
            let options = ipv6Enabled
                ? ["--ipv6"] + (ipv6Subnet.isEmpty ? [] : [ipv6Subnet])
                : []
            act("Create", ["create-network", name] + options)
        } else {
            act("Create", ["create-volume", name])
        }
    }

    func prepareRun(_ ref: String = "") {
        folder = ""; folderReadWrite = false; network = ""; volume = ""
        image = ref; name = ""; command = ""; port = ""; showRun = true
    }

    /// Save one image as a tar on the Mac. Apple names images by reference
    /// (`alpine:3.22`), Docker by id, matching the Run action above.
    func saveImage(_ row: Row) {
        let reference = runtime == .apple ? row.name : row.item.key
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        panel.nameFieldStringValue =
            reference.replacingOccurrences(of: "/", with: "-")
            .replacingOccurrences(of: ":", with: "-") + ".tar"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Save Image", ["image-save", reference, url.path])
    }

    func exportContainerFilesystem(_ row: Row) {
        let panel = NSSavePanel()
        panel.title = "Export Container Filesystem"
        panel.prompt = "Export"
        panel.canCreateDirectories = true
        panel.nameFieldStringValue =
            row.name.replacingOccurrences(of: "/", with: "-") + ".tar"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Export Container Filesystem", ["container-export", row.item.key, url.path])
    }

    func pickContainerArchive() {
        guard runtime == .docker else { return }
        let panel = NSOpenPanel()
        panel.title = "Import Container Filesystem"
        panel.prompt = "Choose Archive"
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        containerImportTarget = ContainerArchiveTarget(url: url)
    }

    func importContainerFilesystem(_ archive: URL, as reference: String) {
        guard runtime == .docker, !busy else { return }
        containerImportTarget = nil
        act("Import Container Filesystem", ["container-import", archive.path, reference])
    }

    /// Export a Docker VM volume as a tar on the Mac. The engine tars the
    /// guest's volume directory over one SSH session.
    func exportVolume(_ row: Row) {
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = row.name.replacingOccurrences(of: "/", with: "-") + ".tar"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Export Volume", ["volume-export", row.item.key, url.path])
    }

    /// Import a tar into an existing Docker VM volume.
    func importVolume(_ row: Row) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Import Volume", ["volume-import", row.item.key, url.path])
    }

    func loadImage() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Load Image", ["image-load", url.path])
    }

    func pickCompose() {
        composeError = nil
        composeOutput = nil
        // Read the saved project list only when the sheet is about to show,
        // instead of doing disk I/O on every window appearance.
        composeProjects = ComposeProjectStore.load()
        showCompose = true
    }

    /// Identity of the project currently in the sheet.
    var composeKey: String { project + "\u{0}" + composeFile }

    /// Rows the engine already labels with this project, so the table can filter
    /// without guessing from container names.
    var composeContainerCount: Int? {
        guard resource == .containers, !project.isEmpty else { return nil }
        let matching = (snapshot?.items ?? []).filter { $0.project == project }
        return matching.isEmpty ? nil : matching.count
    }

    /// Container rows touched by a Compose verb, used for the same optimistic
    /// overlay as single-container actions. Prefers the engine's project label
    /// and falls back to Compose's name prefixes.
    private func composeRowKeys(project name: String) -> [String] {
        guard resource == .containers else { return [] }
        let prefixes = [name + "-", name + "_"]
        return rows.filter { row in
            if let labelled = row.item.project { return labelled == name }
            return prefixes.contains {
                row.item.name.hasPrefix($0) || row.item.key.hasPrefix($0)
            }
        }.map(\.item.key)
    }

    private func rollbackComposeRows(_ keys: [String]) {
        guard !keys.isEmpty else { return }
        for key in keys {
            pending[key] = nil
            inFlight.remove(key)
            settled.remove(key)
        }
        rebuildRows()
    }

    private func rememberCompose(file: String, name: String) {
        let entry = ComposeProject(file: file, name: name)
        composeProjects = ComposeProjectStore.adding(entry, to: composeProjects)
        try? ComposeProjectStore.save(composeProjects)
    }

    func removeCompose(_ entry: ComposeProject) {
        composeProjects = ComposeProjectStore.removing(entry.id, from: composeProjects)
        try? ComposeProjectStore.save(composeProjects)
        composePS.removeValue(forKey: entry.name + "\u{0}" + entry.file)
        if composeFilter == entry.name {
            composeFilter = nil
            rebuildRows()
        }
        if composeFile == entry.file && project == entry.name {
            composeFile = ""
            project = ""
        }
    }

    func filterComposeContainers() {
        guard !project.isEmpty else { return }
        composeFilter = project
        resource = .containers
        showCompose = false
    }

    /// Runs one engine verb for the project in the sheet. Kept separate from
    /// `act` so progress and errors stay in the sheet instead of a modal result
    /// window, and so other rows remain interactive.
    func runCompose(_ action: String) {
        let file = composeFile
        let name = project
        guard !file.isEmpty, !name.isEmpty, composeBusy == nil else { return }
        guard !busy else {
            composeError = "Another workspace action is running. Try again when it finishes."
            return
        }
        rememberCompose(file: file, name: name)
        composeBusy = action
        composeError = nil
        composeOutput = nil
        let key = name + "\u{0}" + file
        if action == "ps" { composePS.removeValue(forKey: key) }

        let provider = runtime
        let readOnly = action == "ps" || action == "config"
        let overlay = PendingAction.forComposeAction(action)
        let keys = overlay == nil ? [] : composeRowKeys(project: name)
        if !keys.isEmpty {
            for key in keys {
                inFlight.insert(key)
                if let overlay { pending[key] = overlay }
            }
            rebuildRows()
        }
        AccessibilityNotification.Announcement(overlay?.label ?? "Running Compose \(action)").post()

        Task {
            let reply = await Reply.request(
                provider, ["compose", file, name, action],
                timeout: readOnly ? Reply.listingTimeout : Reply.actionTimeout
            )
            composeBusy = nil
            if let error = reply.error {
                composeError = error
                rollbackComposeRows(keys)
                AccessibilityNotification.Announcement(
                    "Compose \(action) failed. " + String(error.suffix(200))
                ).post()
            } else {
                let output = reply.output ?? ""
                if action == "ps" {
                    composePS[key] = output.isEmpty ? "No containers reported." : output
                } else {
                    composeOutput = output.isEmpty ? "\(action.capitalized) finished." : output
                }
                settled.formUnion(keys)
                AccessibilityNotification.Announcement("Compose \(action) finished").post()
            }
            if !readOnly {
                inventory.invalidate(provider)
                if runtime == provider {
                    refresh = UUID()
                } else {
                    // The overlays belong to another runtime's page.
                    rollbackComposeRows(keys)
                }
            }
        }
    }

    /// Opens the interactive terminal. One-shot engine `exec` still exists for
    /// callers that want a captured reply; the shell sheet is the user path.
    func console(_ item: Item) {
        shellTarget = item
    }

    func copyResult() {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(message, forType: .string)
    }

    func remove(_ request: RemovalRequest) {
        act("Remove " + request.item.name, ["delete", request.kind, request.item.key])
    }

    func renameContainer(_ item: Item, to newName: String) {
        renameTarget = nil
        act("Rename Container", ["rename", item.key, newName])
    }

    func updateContainerLimits(_ item: Item, cpus: Int, memoryMiB: Int) {
        limitsTarget = nil
        act("Resource Limits", ["update-limits", item.key, String(cpus), String(memoryMiB)])
    }

    func commitContainer(_ item: Item, reference: String) {
        commitTarget = nil
        act("Commit Container", ["commit", item.key, reference])
    }

    func attachNetwork(_ target: NetworkAttachTarget, container: String) {
        networkAttachTarget = nil
        let verb = target.connect ? "network-connect" : "network-disconnect"
        act(
            target.connect ? "Connect Container" : "Disconnect Container",
            [verb, target.item.key, container]
        )
    }

    func registryLogin(server: String, username: String, password: String) {
        registryLoginShown = false
        // The password travels to the engine over stdin, never argv.
        act("Registry Login", ["registry-login", server, username], input: Data(password.utf8))
    }

    func registryLogout(server: String) {
        registryLogoutShown = false
        act("Registry Logout", ["registry-logout", server])
    }

    func imageRowReference(_ item: Item) -> String {
        ContainerOperations.imageRowReference(
            name: item.name,
            source: item.source,
            key: item.key,
            runtime: runtime
        )
    }

    /// Verbs that target one existing row. Lifecycle verbs also get an
    /// optimistic overlay; the others only lock that row while the call runs.
    private static func targetsRow(_ verb: String) -> Bool {
        PendingAction.forAction(verb) != nil
            || ["rename", "update-limits", "commit", "kill", "network-connect", "network-disconnect"]
                .contains(verb)
    }

    /// The row a lifecycle verb targets, if any. Derived from the current rows
    /// so every call site (toolbar, menu, palette, context menu) gets the same
    /// optimistic treatment without repeating itself.
    private func lifecycleSubject(_ args: [String]) -> Item? {
        guard args.count >= 2, Self.targetsRow(args[0]) else { return nil }
        return rows.first(where: { $0.item.key == args[1] })?.item
    }

    func act(_ caption: String, _ args: [String], input: Data? = nil) {
        let subject = lifecycleSubject(args)
        let key = subject?.key
        let overlay = key == nil ? nil : PendingAction.forAction(args[0])
        if let key {
            // One action per row at a time; other rows stay interactive.
            guard !inFlight.contains(key) else { return }
            inFlight.insert(key)
            if let overlay {
                pending[key] = overlay
                rebuildRows()
            }
        } else {
            guard !busy else { return }
            busy = true
        }
        AccessibilityNotification.Announcement(overlay?.label ?? "Working").post()
        let provider = runtime
        let shell = args.first == "exec"
        if !shell { selected = nil }
        Task {
            // Kubernetes lifecycle actions can wait for node readiness, and
            // image transfers, builds and pruning can be slow; ordinary verbs
            // keep the short budget.
            let slowVerbs = [
                "boot", "pull", "push", "image-save", "image-load", "build", "commit",
                "container-export", "container-import", "volume-export", "volume-import",
                "trim", "prune", "prune-resource", "prune-build-cache", "clean-shares",
            ]
            let slow = args.first?.hasPrefix("k8s-") == true
                || slowVerbs.contains(args.first ?? "")
            let timeout: Duration = slow ? Reply.actionTimeout : Reply.listingTimeout
            let reply = await Reply.request(provider, args, timeout: timeout, input: input)
            if let key {
                if reply.error != nil || pending[key] == nil {
                    // Roll back to the last real snapshot and surface failure.
                    pending[key] = nil
                    inFlight.remove(key)
                    settled.remove(key)
                    rebuildRows()
                } else {
                    // Hold the overlay until the refreshed inventory lands.
                    settled.insert(key)
                }
            } else {
                busy = false
            }
            if shell {
                message = bounded(message + "$ " + command + "\n" + (reply.error ?? reply.output ?? "") + "\n")
                command = ""
                AccessibilityNotification.Announcement(
                    String((reply.error ?? reply.output ?? "Done").suffix(280))
                ).post()
            } else if reply.error != nil || ["logs", "inspect", "inspect-resource", "stats", "usage", "disk", "compose", "boot", "commit", "tag", "push", "prune-resource", "registry-login", "registry-logout"].contains(args[0]) {
                title = caption
                message = bounded(reply.error ?? reply.output ?? "")
                if message.isEmpty { message = args[0] == "boot" ? "Runtime started" : "No output" }
                showResult = true
                AccessibilityNotification.Announcement(
                    reply.error.map { "\(caption) failed. \($0)" } ?? "\(caption) finished"
                ).post()
            }
            let readOnly = ["logs", "stats", "usage", "disk", "inspect", "inspect-resource"].contains(args[0])
                || (args[0] == "compose" && ["ps", "config"].contains(args.last ?? ""))
            if !readOnly {
                inventory.invalidate(provider)
                if runtime == provider {
                    refresh = UUID()
                } else if let key {
                    // The overlay belongs to another runtime's page; drop it now.
                    pending[key] = nil
                    inFlight.remove(key)
                    settled.remove(key)
                    rebuildRows()
                }
            }
        }
    }
}
