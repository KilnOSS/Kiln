import SwiftUI
import AppKit
import UniformTypeIdentifiers
@MainActor
struct Workspace: View {
    @Environment(\.accessibilityReduceMotion) var reduceMotion
    @Environment(\.accessibilityReduceTransparency) var reduceTransparency
    @Environment(\.accessibilityDifferentiateWithoutColor) var differentiateWithoutColor
    @ObservedObject var domainsProxy = DomainsProxy.shared
    /// Shared with the menu bar; owned by the app scene.
    let inventory: Inventory
    @State private var profile = "small"
    @State var folder = ""
    @State var folderReadWrite = false
    @State var network = ""
    @State var volume = ""
    func reload() {
        // Every Refresh surface (toolbar, menu, palette, error retries) is
        // disabled while a global action runs; enforce it here too so the
        // menu shortcut cannot invalidate work already in flight.
        guard !busy else { return }
        // Machines are shared by both runtimes, so refresh every cached copy.
        if resource == .machines {
            inventory.invalidate(.machines)
        } else {
            inventory.invalidate(runtime)
        }
        refresh = UUID()
    }
    @SceneStorage("kiln.runtime") var runtime = Runtime.apple
    @SceneStorage("kiln.resource") var resource = Resource.containers
    @SceneStorage("kiln.sortColumn") private var sortColumn = "name"
    @SceneStorage("kiln.sortAscending") private var sortAscending = true
    @SceneStorage("kiln.sidebar") var sidebarVisible = true
    @State var query = ""
    @State var k8sStatusFilter = ""
    @State var k8sStatuses: [String] = []
    @State var refresh = UUID()
    @State var snapshot: Reply?
    /// Feature availability reported by the engine for the selected runtime.
    /// Apple Container never exposes commands its CLI lacks; the palette uses
    /// the reason to explain the gap instead of offering a failing action.
    @State var capabilities = RuntimeCapabilities.unknown
    /// Derived table rows. Rebuilt only when snapshot, query or sort changes, so
    /// unrelated state (busy, sheets, message) never re-filters or re-sorts.
    @State var rows: [Row] = []
    /// Global work only: runtime boot/shutdown, pulls and runs. Row lifecycle
    /// actions and Compose use their own scoped progress instead so the rest of
    /// the window stays responsive.
    @State var busy = false
    /// True while the Apple runtime is being started automatically at launch
    /// or after switching to the Apple provider.
    @State var startingRuntime = false
    /// Set after `boot` succeeds so the loading state stays visible until the
    /// post-boot listing arrives, avoiding a flash of the pre-boot error view.
    @State var awaitingBootReload = false
    /// Optimistic per-row overlays, keyed by `Item.key`.
    @State var pending: [String: PendingAction] = [:]
    /// Keys with an engine call in flight. Prevents a duplicate destructive
    /// call on the same row without locking every other row.
    @State var inFlight: Set<String> = []
    /// Successful keys whose overlay is held until the refreshed inventory
    /// arrives, so the row does not flicker back to its stale state.
    @State var settled: Set<String> = []
    @State var checkingForUpdates = false
    @State var updateStatus: UpdateStatus?
    @State var showUpdate = false
    @State var showStorage = false
    @State private var showOpenPorts = false
    @State var message = ""
    /// Keep the tail of long session output so memory stays bounded.
    private static let messageLimit = 256 * 1024
    func bounded(_ text: String) -> String {
        guard text.count > Self.messageLimit else { return text }
        return "…[earlier output truncated]…\n" + String(text.suffix(Self.messageLimit))
    }
    @State var title = ""
    @State var showResult = false
    @State var showRun = false
    @State var showQuickDatabase = false
    @State var port = ""
    @State private var dockerHostNetwork = false
    @State var showCreate = false
    @State var ipv6Enabled = false
    @State var ipv6Subnet = ""
    @State var showCompose = false
    @State var showDevContainer = false
    /// Machines have their own create form; the run sheet never opens for them.
    @State var showMachineCreate = false
    @State var machineName = ""
    @State var machineCPUs = 2
    @State var machineMemory = 2048
    @State var machineLogs: Item?
    @State var machineCloneTarget: Item?
    @State var machineSnapshotsTarget: Item?
    @State var machineResourcesTarget: Item?
    @State var machineImportTarget: MachinePackageURL?
    @State var machinePassthroughTarget: MachinePassthroughTarget?
    @State var containerImportTarget: ContainerArchiveTarget?
    @State var renameTarget: Item?
    @State var limitsTarget: Item?
    @State var commitTarget: Item?
    @State var networkAttachTarget: NetworkAttachTarget?
    @State var registryLoginShown = false
    @State var registryLogoutShown = false
    @State var tagTarget: Item?
    @State var pushTarget: Item?
    @State var stopTimeoutTarget: Item?
    @State var killTarget: Item?
    @State var machineDelete: Item?
    @State var checkpointTarget: Item?
    @State var confirmStop = false
    @State var confirmK8sDisable = false
    @State var confirmDelete = false
    @State var confirmBatchDelete = false
    @State var removal: RemovalRequest?
    @State var selected: Item?
    @State var selection: Item.ID?
    @State var selectedRows: Set<Item.ID> = []
    @State var statsTarget: Item?
    @State var logsTarget: Item?
    @State var shellTarget: Item?
    @State var debugShellTarget: Item?
    @State var guestShellShown = false
    @FocusState private var focused: WorkspaceField?
    @State var image = ""
    @State var name = ""
    @State var command = ""
    @State var composeFile = ""
    @State var project = ""
    /// Recent (file, project name) pairs, persisted under Application Support.
    @State var composeProjects: [ComposeProject] = []
    /// The Compose verb currently running, if any. Scoped to the Compose sheet
    /// instead of the global `busy` flag, so the rest of the workspace stays
    /// interactive.
    @State var composeBusy: String?
    @State var composeError: String?
    @State var composeOutput: String?
    /// Last `ps` text per (name, file), shown when the engine does not label
    /// container rows with a Compose project.
    @State var composePS: [String: String] = [:]
    @State var composeFilter: String?
    @State var showPalette = false
    @State var pendingCommand: CommandInvocation?
    /// Kubernetes namespace argument. Empty means "All namespaces", which is
    /// also the engine's widest scope for Pods and Services.
    @SceneStorage("kiln.k8sNamespace") var k8sNamespace = ""
    /// Last read-only `k8s-status` reply for the inline strip. Never polled.
    @State var k8sStatus: Reply?
    @State var kubeconfig: KubeconfigInfo?
    @State var kubeconfigBusy = false
    @State var forwardRequest: K8sForwardRequest?
    /// Forwards started from this session. There is no list action, so the UI
    /// never pretends to know about tunnels it did not start.
    @State var forwards: [K8sForward] = []
    @State var forwardBusy: UInt16?
    @State var logTarget: PodLogTarget?

    /// Rows derived from the snapshot plus optimistic overlays, before the
    /// query and Compose filter. Rebuilt only when those inputs change.
    @State var baseRows: [Row] = []

    /// Recompute the base rows, then filter. Every mutation of the snapshot or
    /// the pending overlays calls this.
    func rebuildRows() {
        let rows = (snapshot?.items ?? []).map { Row($0, pending: pending[$0.key]) }
        // `KeyPathComparator` forwards to the same localized standard
        // comparison, but through key-path and protocol overhead that costs
        // several times more per comparison on a full container listing.
        let keyPath: KeyPath<Row, String>
        switch sortColumn {
        case "source": keyPath = \.source
        case "detail": keyPath = \.detail
        default: keyPath = \.name
        }
        let ascending = sortAscending
        baseRows = rows.sorted { lhs, rhs in
            let order = lhs[keyPath: keyPath].localizedStandardCompare(rhs[keyPath: keyPath])
            return ascending ? order == .orderedAscending : order == .orderedDescending
        }
        if resource.isKubernetes { k8sStatuses = K8sResourceFilter.statuses(in: baseRows) }
        applyFilter()
    }

    /// Filtering preserves the cached sort order across keystrokes.
    func applyFilter() {
        if resource.isKubernetes {
            rows = K8sResourceFilter.rows(baseRows, query: query, status: k8sStatusFilter)
            return
        }
        let matcher = query.isEmpty ? nil : RowMatcher(query)
        var filtered = matcher.map { matcher in baseRows.filter { matcher.matches($0) } } ?? baseRows
        // Filter by Compose project only when this engine actually labels
        // container rows with one; otherwise the sheet's last `ps` output is
        // the honest source and rows are left untouched.
        if resource == .containers, let composeFilter,
           baseRows.contains(where: { $0.item.project != nil }) {
            filtered = filtered.filter { $0.item.project == composeFilter }
        }
        rows = filtered
    }

    /// Drops overlays whose engine call succeeded once the refreshed snapshot
    /// has been applied. Failures clear their overlay immediately instead.
    func reconcilePending() {
        for key in settled {
            pending[key] = nil
            inFlight.remove(key)
        }
        settled.removeAll()
    }

    var sortOrder: [KeyPathComparator<Row>] {
        let keyPath: KeyPath<Row, String> = switch sortColumn {
        case "source": \.source
        case "detail": \.detail
        default: \.name
        }
        return [KeyPathComparator(keyPath, order: sortAscending ? .forward : .reverse)]
    }

    var sortBinding: Binding<[KeyPathComparator<Row>]> {
        Binding {
            sortOrder
        } set: { comparators in
            guard let first = comparators.first else { return }
            let path = first.keyPath
            let name: PartialKeyPath<Row> = \Row.name
            let source: PartialKeyPath<Row> = \Row.source
            let detail: PartialKeyPath<Row> = \Row.detail
            if path == name { sortColumn = "name" }
            else if path == source { sortColumn = "source" }
            else if path == detail { sortColumn = "detail" }
            sortAscending = first.order == .forward
        }
    }

    /// `NavigationSplitViewVisibility` is not `RawRepresentable`, so it cannot
    /// be stored by `@SceneStorage` directly; persist the boolean instead.
    private var columnVisibility: Binding<NavigationSplitViewVisibility> {
        Binding {
            sidebarVisible ? .all : .detailOnly
        } set: { visibility in
            sidebarVisible = visibility != .detailOnly
        }
    }

    var body: some View {
        NavigationSplitView(columnVisibility: columnVisibility) {
            Sidebar(
                resource: $resource,
                runtime: $runtime,
                snapshot: snapshot,
                busy: busy,
                onStorage: { showStorage = true },
                onOpenPorts: { showOpenPorts = true },
                onSocket: { act("Docker socket", ["socket"]) },
                onSocketStop: { act("Stop Docker socket", ["socket-stop"]) },
                onCreateDockerContext: { act("Docker context", ["context"]) },
                onGuestShell: { guestShellShown = true },
                onTrim: { act("Trim disk", ["trim"]) },
                onCleanShares: { act("Clean share cache", ["clean-shares"]) },
                onK8sStart: { act("Kubernetes", ["k8s-start"]) },
                onK8sStop: { act("Kubernetes", ["k8s-stop"]) },
                starting: startingRuntime,
                onStart: { act("Start", ["boot"]) },
                onStop: { confirmStop = true }
            )
        } detail: {
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .navigationTitle(resource.rawValue.capitalized)
                .navigationSubtitle(resource == .machines ? "Linux machines" : runtime.title)
                .searchable(text: $query, prompt: "Filter " + resource.rawValue)
                .toolbar {
                    WorkspaceToolbar(
                        busy: busy,
                        resource: resource,
                        runtime: runtime,
                        hasSnapshot: snapshot?.items != nil,
                        reduceMotion: reduceMotion,
                        onUsage: { act("Running containers", ["usage"]) },
                        onRefresh: { reload() },
                        onCompose: { pickCompose() },
                        onDevContainer: { showDevContainer = true },
                        onQuickDatabase: { showQuickDatabase = true },
                        onNew: { newItem() },
                        onMachineImport: { pickMachinePackage() },
                        onContainerFilesystemImport: { pickContainerArchive() },
                        selectedContainerCount: resource == .containers
                            ? selectedContainerRows.count : 0,
                        onBatchAction: { beginBatchAction($0) },
                        onPalette: { showPalette = true },
                        onLoadImage: { loadImage() }
                    )
                }
        }
        .confirmationDialog(stopTitle, isPresented: $confirmStop, titleVisibility: .visible) {
            Button("Stop runtime", role: .destructive) { act("Stop", ["shutdown"]) }
        }
        .confirmationDialog(
            "Uninstall Kubernetes?",
            isPresented: $confirmK8sDisable,
            titleVisibility: .visible
        ) {
            Button("Uninstall Kubernetes", role: .destructive) {
                act("Kubernetes", ["k8s-disable"])
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Removes the k3s service, tunnels and Kiln's Kubernetes host state. The cluster datastore is kept.")
        }
        .confirmationDialog(
            removalTitle,
            isPresented: $confirmDelete,
            titleVisibility: .visible,
            presenting: removal
        ) { request in
            Button(request.actionTitle, role: .destructive) { remove(request) }
        } message: { request in
            Text(request.message)
        }
        .confirmationDialog(
            "Remove \(selectedContainerRows.count) selected containers?",
            isPresented: $confirmBatchDelete,
            titleVisibility: .visible
        ) {
            Button("Remove Selected Containers", role: .destructive) {
                performBatchAction("delete")
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This permanently removes the selected containers. Their images and volumes are kept.")
        }
        .alert(updateStatus?.title ?? "Software Update", isPresented: $showUpdate) {
            if let url = updateStatus?.downloadURL {
                Button("Download") { NSWorkspace.shared.open(url) }
            }
            Button("OK", role: .cancel) {}
        } message: {
            Text(updateStatus?.message ?? "")
        }
        .sheet(isPresented: $showResult) {
            ResultSheet(
                title: title,
                message: message,
                command: $command,
                selected: selected,
                busy: busy,
                isPresented: $showResult,
                focused: $focused,
                onExec: {
                    if !busy && !command.isEmpty, let selected {
                        act(title, ["exec", selected.key, command])
                    }
                },
                onCopy: { copyResult() }
            )
        }
        .sheet(isPresented: $showCreate) {
            CreateSheet(
                resource: resource,
                runtime: runtime,
                name: $name,
                ipv6Enabled: $ipv6Enabled,
                ipv6Subnet: $ipv6Subnet,
                isPresented: $showCreate,
                focused: $focused,
                onCreate: { create() }
            )
        }
        .sheet(isPresented: $showRun) {
            RunSheet(
                runtime: runtime,
                image: $image,
                name: $name,
                command: $command,
                port: $port,
                dockerHostNetwork: $dockerHostNetwork,
                network: $network,
                volume: $volume,
                folder: $folder,
                folderReadWrite: $folderReadWrite,
                profile: $profile,
                isPresented: $showRun,
                focused: $focused,
                onPull: {
                    showRun = false
                    act("Pull", ["pull", image])
                },
                onRun: {
                    showRun = false
                    if runtime == .apple {
                        var args = ["launch", name, image, profile, port, network, volume]
                        if !folder.isEmpty && folderReadWrite {
                            args += ["--share", "\(folder):/workspace:rw", "--"]
                        } else {
                            args.append(folder)
                        }
                        act("Run", args + (command.isEmpty ? [] : ["sh", "-c", command]))
                    } else {
                        // `run-published` is the host-forwarding contract:
                        // name, image, port, then the optional command.
                        let args = port.isEmpty
                            ? ["run", name, image]
                            : ["run-published", name, image, port]
                        let networkArgs = dockerHostNetwork ? ["--network", "host"] : []
                        act("Run", args + networkArgs
                            + (command.isEmpty ? [] : ["sh", "-c", command]))
                    }
                }
            )
        }
        .sheet(isPresented: $showQuickDatabase) {
            QuickDatabaseSheet(runtime: runtime, isPresented: $showQuickDatabase) {
                preset, name, hostPort, password in
                startQuickDatabase(preset, name: name, hostPort: hostPort, password: password)
            }
        }
        .sheet(isPresented: $showDevContainer) {
            DevContainersSheet { provider in
                // A devcontainer may start on the provider chosen in the
                // sheet, which need not be the sidebar runtime.
                inventory.invalidate(provider)
                if runtime == provider {
                    refresh = UUID()
                }
            }
        }
        .sheet(isPresented: $showCompose) {
            ComposeSheet(
                runtime: runtime,
                composeFile: $composeFile,
                project: $project,
                isPresented: $showCompose,
                projects: composeProjects,
                busyVerb: composeBusy,
                psOutput: composePS[composeKey],
                actionOutput: composeOutput,
                error: composeError,
                containerCount: composeContainerCount,
                focused: $focused,
                onAction: { runCompose($0) },
                onRemove: { removeCompose($0) },
                onFilterContainers: { filterComposeContainers() },
                onDismissError: { composeError = nil }
            )
        }
        .sheet(isPresented: $showMachineCreate) {
            MachineCreateSheet(
                name: $machineName,
                cpus: $machineCPUs,
                memoryMiB: $machineMemory,
                isPresented: $showMachineCreate,
                existing: (snapshot?.items ?? []).map(\.name),
                onCreate: { createMachine() }
            )
        }
        .sheet(item: $machineLogs) { item in
            MachineLogsSheet(item: item)
        }
        .sheet(item: $machineCloneTarget) { item in
            MachineCloneSheet(
                item: item,
                existing: (snapshot?.items ?? []).map(\.name),
                onClone: { name in cloneMachine(item, name: name) }
            )
        }
        .sheet(item: $machineSnapshotsTarget) { item in
            MachineSnapshotsSheet(item: item) {
                inventory.invalidate(.machines)
                refresh = UUID()
            }
        }
        .sheet(item: $machineResourcesTarget) { item in
            MachineResourcesSheet(item: item) { cpus, memoryMiB in
                setMachineResources(item, cpus: cpus, memoryMiB: memoryMiB)
            }
        }
        .sheet(item: $machineImportTarget) { target in
            MachineImportSheet(
                package: target.url,
                existing: (snapshot?.items ?? []).map(\.name),
                onImport: { name in importMachine(target.url, name: name) }
            )
        }
        .sheet(item: $machinePassthroughTarget) { target in
            MachinePassthroughSheet(item: target.item) { usb, serial in
                setMachinePassthrough(target.item, usb: usb, serial: serial)
            }
        }
        .sheet(item: $containerImportTarget) { target in
            ContainerImportSheet(archive: target.url) { reference in
                importContainerFilesystem(target.url, as: reference)
            }
        }
        .sheet(item: $renameTarget) { item in
            RenameContainerSheet(item: item) { newName in
                renameContainer(item, to: newName)
            }
        }
        .sheet(item: $limitsTarget) { item in
            ResourceLimitsSheet(item: item) { cpus, memoryMiB in
                updateContainerLimits(item, cpus: cpus, memoryMiB: memoryMiB)
            }
        }
        .sheet(item: $commitTarget) { item in
            CommitContainerSheet(item: item) { reference in
                commitContainer(item, reference: reference)
            }
        }
        .sheet(item: $stopTimeoutTarget) { item in
            StopTimeoutSheet(item: item, runtime: runtime) { seconds in
                stopTimeoutTarget = nil
                act("Stop with Timeout", ["stop", item.key, String(seconds)])
            }
        }
        .sheet(item: $killTarget) { item in
            KillContainerSheet(item: item, runtime: runtime) { signal in
                killTarget = nil
                act("Kill", ["kill", item.key, signal])
            }
        }
        .sheet(item: $tagTarget) { item in
            TagImageSheet(source: imageRowReference(item), runtime: runtime) { target in
                tagTarget = nil
                act("Tag Image", ["tag", imageRowReference(item), target])
            }
        }
        .sheet(item: $pushTarget) { item in
            PushImageSheet(reference: imageRowReference(item), runtime: runtime) { reference in
                pushTarget = nil
                act("Push Image", ["push", reference])
            }
        }
        .sheet(item: $networkAttachTarget) { target in
            NetworkAttachSheet(target: target) { container in
                attachNetwork(target, container: container)
            }
        }
        .sheet(isPresented: $registryLoginShown) {
            RegistryLoginSheet(runtime: runtime) { server, username, password in
                registryLogin(server: server, username: username, password: password)
            }
        }
        .sheet(isPresented: $registryLogoutShown) {
            RegistryLogoutSheet(runtime: runtime) { server in
                registryLogout(server: server)
            }
        }
        .sheet(item: $machineDelete) { item in
            MachineDeleteSheet(item: item) { stopFirst in
                deleteMachine(item, stopFirst: stopFirst)
            }
        }
        .sheet(item: $checkpointTarget) { item in
            CheckpointSheet(
                container: item,
                isRunning: item.state.caseInsensitiveCompare("running") == .orderedSame,
                onChange: {
                    inventory.invalidate(.docker)
                    if runtime == .docker { refresh = UUID() }
                }
            )
        }
        .sheet(item: $statsTarget) { item in
            ContainerDashboard(runtime: runtime, item: item)
        }
        .sheet(item: $logsTarget) { item in
            LogSheet(runtime: runtime, item: item)
        }
        .sheet(item: $shellTarget) { item in
            TerminalSheet(runtime: runtime, item: item)
        }
        .sheet(item: $debugShellTarget) { item in
            TerminalSheet(runtime: runtime, item: item, action: "debug-shell")
        }
        .sheet(isPresented: $guestShellShown) {
            TerminalSheet(
                runtime: .docker,
                item: Item(key: "", name: "Docker guest"),
                action: "guest-shell"
            )
        }
        .sheet(item: $logTarget) { target in
            PodLogSheet(target: target, provider: runtime)
        }
        .sheet(item: $kubeconfig) { info in
            KubeconfigSheet(info: info)
        }
        .sheet(item: $forwardRequest) { request in
            ForwardSheet(request: request, provider: runtime, forwards: $forwards)
        }
        .sheet(isPresented: $showStorage) {
            StorageSheet(runtime: runtime, isPresented: $showStorage)
        }
        .sheet(isPresented: $showOpenPorts) {
            OpenPortsSheet()
        }
        .sheet(isPresented: $showPalette, onDismiss: runPendingCommand) {
            CommandPalette(context: commandContext) { invocation in
                pendingCommand = invocation
                showPalette = false
            }
        }
        .focusedSceneValue(\.workspaceActions, workspaceActions)
        .onChange(of: query) { applyFilter() }
        .onChange(of: k8sStatusFilter) { applyFilter() }
        .onChange(of: sortOrder) { rebuildRows() }
        .onChange(of: resource) { resetForResource() }
        .onChange(of: runtime) { old, new in resetForRuntime(old, new) }
        .onChange(of: k8sNamespace) {
            // The cache key includes the namespace, so switching scope never
            // serves another namespace's rows. Clear the table while it loads.
            guard resource.isKubernetes else { return }
            selection = nil
            selectedRows = []
            snapshot = nil
            rows = []
            refresh = UUID()
        }
        .onChange(of: composeFile) { resetComposeOutput() }
        .onChange(of: project) { resetComposeOutput() }
        .task(id: runtime.rawValue + resource.rawValue + refresh.uuidString) {
            await loadSection()
        }
        .task(id: runtime.rawValue) {
            await prepareRuntime()
        }
        .onAppear {
            // Kubernetes pages are Docker-only; a restored selection must not
            // point at them when the Apple runtime is selected.
            if runtime == .apple && resource.isKubernetes { resource = .containers }
        }
    }

}
