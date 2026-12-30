import SwiftUI
import AppKit
import UniformTypeIdentifiers
@MainActor
struct Workspace: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.accessibilityDifferentiateWithoutColor) private var differentiateWithoutColor
    @ObservedObject private var domainsProxy = DomainsProxy.shared
    /// Shared with the menu bar; owned by the app scene.
    let inventory: Inventory
    @State private var profile = "small"
    @State private var folder = ""
    @State private var folderReadWrite = false
    @State private var network = ""
    @State private var volume = ""
    private func reload() {
        // Machines are shared by both runtimes, so refresh every cached copy.
        if resource == .machines {
            inventory.invalidate(.machines)
        } else {
            inventory.invalidate(runtime)
        }
        refresh = UUID()
    }
    @SceneStorage("kiln.runtime") private var runtime = Runtime.apple
    @SceneStorage("kiln.resource") private var resource = Resource.containers
    @SceneStorage("kiln.sortColumn") private var sortColumn = "name"
    @SceneStorage("kiln.sortAscending") private var sortAscending = true
    @SceneStorage("kiln.sidebar") private var sidebarVisible = true
    @State private var query = ""
    @State private var k8sStatusFilter = ""
    @State private var k8sStatuses: [String] = []
    @State private var refresh = UUID()
    @State private var snapshot: Reply?
    /// Feature availability reported by the engine for the selected runtime.
    /// Apple Container never exposes commands its CLI lacks; the palette uses
    /// the reason to explain the gap instead of offering a failing action.
    @State private var capabilities = RuntimeCapabilities.unknown
    /// Derived table rows. Rebuilt only when snapshot, query or sort changes, so
    /// unrelated state (busy, sheets, message) never re-filters or re-sorts.
    @State private var rows: [Row] = []
    /// Global work only: runtime boot/shutdown, pulls and runs. Row lifecycle
    /// actions and Compose use their own scoped progress instead so the rest of
    /// the window stays responsive.
    @State private var busy = false
    /// True while the Apple runtime is being started automatically at launch
    /// or after switching to the Apple provider.
    @State private var startingRuntime = false
    /// Set after `boot` succeeds so the loading state stays visible until the
    /// post-boot listing arrives, avoiding a flash of the pre-boot error view.
    @State private var awaitingBootReload = false
    /// Optimistic per-row overlays, keyed by `Item.key`.
    @State private var pending: [String: PendingAction] = [:]
    /// Keys with an engine call in flight. Prevents a duplicate destructive
    /// call on the same row without locking every other row.
    @State private var inFlight: Set<String> = []
    /// Successful keys whose overlay is held until the refreshed inventory
    /// arrives, so the row does not flicker back to its stale state.
    @State private var settled: Set<String> = []
    @State private var checkingForUpdates = false
    @State private var updateStatus: UpdateStatus?
    @State private var showUpdate = false
    @State private var showStorage = false
    @State private var showOpenPorts = false
    @State private var message = ""
    /// Keep the tail of long session output so memory stays bounded.
    private static let messageLimit = 256 * 1024
    private func bounded(_ text: String) -> String {
        guard text.count > Self.messageLimit else { return text }
        return "…[earlier output truncated]…\n" + String(text.suffix(Self.messageLimit))
    }
    @State private var title = ""
    @State private var showResult = false
    @State private var showRun = false
    @State private var showQuickDatabase = false
    @State private var port = ""
    @State private var dockerHostNetwork = false
    @State private var showCreate = false
    @State private var ipv6Enabled = false
    @State private var ipv6Subnet = ""
    @State private var showCompose = false
    /// Machines have their own create form; the run sheet never opens for them.
    @State private var showMachineCreate = false
    @State private var machineName = ""
    @State private var machineCPUs = 2
    @State private var machineMemory = 2048
    @State private var machineLogs: Item?
    @State private var machineCloneTarget: Item?
    @State private var machineSnapshotsTarget: Item?
    @State private var machineResourcesTarget: Item?
    @State private var machineImportTarget: MachinePackageURL?
    @State private var machinePassthroughTarget: MachinePassthroughTarget?
    @State private var containerImportTarget: ContainerArchiveTarget?
    @State private var renameTarget: Item?
    @State private var limitsTarget: Item?
    @State private var commitTarget: Item?
    @State private var networkAttachTarget: NetworkAttachTarget?
    @State private var registryLoginShown = false
    @State private var registryLogoutShown = false
    @State private var tagTarget: Item?
    @State private var pushTarget: Item?
    @State private var stopTimeoutTarget: Item?
    @State private var killTarget: Item?
    @State private var machineDelete: Item?
    @State private var checkpointTarget: Item?
    @State private var confirmStop = false
    @State private var confirmK8sDisable = false
    @State private var confirmDelete = false
    @State private var confirmBatchDelete = false
    @State private var removal: RemovalRequest?
    @State private var selected: Item?
    @State private var selection: Item.ID?
    @State private var selectedRows: Set<Item.ID> = []
    @State private var statsTarget: Item?
    @State private var logsTarget: Item?
    @State private var shellTarget: Item?
    @State private var debugShellTarget: Item?
    @State private var guestShellShown = false
    @FocusState private var focused: WorkspaceField?
    @State private var image = ""
    @State private var name = ""
    @State private var command = ""
    @State private var composeFile = ""
    @State private var project = ""
    /// Recent (file, project name) pairs, persisted under Application Support.
    @State private var composeProjects: [ComposeProject] = []
    /// The Compose verb currently running, if any. Scoped to the Compose sheet
    /// instead of the global `busy` flag, so the rest of the workspace stays
    /// interactive.
    @State private var composeBusy: String?
    @State private var composeError: String?
    @State private var composeOutput: String?
    /// Last `ps` text per (name, file), shown when the engine does not label
    /// container rows with a Compose project.
    @State private var composePS: [String: String] = [:]
    @State private var composeFilter: String?
    @State private var showPalette = false
    @State private var pendingCommand: CommandInvocation?
    /// Kubernetes namespace argument. Empty means "All namespaces", which is
    /// also the engine's widest scope for Pods and Services.
    @SceneStorage("kiln.k8sNamespace") private var k8sNamespace = ""
    /// Last read-only `k8s-status` reply for the inline strip. Never polled.
    @State private var k8sStatus: Reply?
    @State private var kubeconfig: KubeconfigInfo?
    @State private var kubeconfigBusy = false
    @State private var forwardRequest: K8sForwardRequest?
    /// Forwards started from this session. There is no list action, so the UI
    /// never pretends to know about tunnels it did not start.
    @State private var forwards: [K8sForward] = []
    @State private var forwardBusy: UInt16?
    @State private var logTarget: PodLogTarget?

    /// Rows derived from the snapshot plus optimistic overlays, before the
    /// query and Compose filter. Rebuilt only when those inputs change.
    @State private var baseRows: [Row] = []

    /// Recompute the base rows, then filter. Every mutation of the snapshot or
    /// the pending overlays calls this.
    private func rebuildRows() {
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
    private func applyFilter() {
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
    private func reconcilePending() {
        for key in settled {
            pending[key] = nil
            inFlight.remove(key)
        }
        settled.removeAll()
    }

    private var sortOrder: [KeyPathComparator<Row>] {
        let keyPath: KeyPath<Row, String> = switch sortColumn {
        case "source": \.source
        case "detail": \.detail
        default: \.name
        }
        return [KeyPathComparator(keyPath, order: sortAscending ? .forward : .reverse)]
    }

    private var sortBinding: Binding<[KeyPathComparator<Row>]> {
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

    private func prepareRuntime() async {
        let provider = runtime
        startingRuntime = provider == .apple
        awaitingBootReload = false
        await loadCapabilities()
        guard provider == .apple, runtime == .apple else {
            startingRuntime = false
            return
        }
        await startAppleRuntimeIfNeeded()
    }

    /// Apple's apiserver can take tens of seconds to start, especially on the
    /// first launch after boot. Start it automatically instead of stopping at
    /// the "Start runtime" prompt; failures still fall through to the normal
    /// error view with Retry and Start runtime.
    private func startAppleRuntimeIfNeeded() async {
        startingRuntime = true
        let reply = await Reply.request(.apple, ["boot"], timeout: Reply.actionTimeout)
        guard !Task.isCancelled, runtime == .apple else {
            startingRuntime = false
            awaitingBootReload = false
            return
        }
        if reply.error == nil {
            awaitingBootReload = true
        } else {
            startingRuntime = false
        }
        inventory.invalidate(.apple)
        refresh = UUID()
    }

    private func loadCapabilities() async {
        let provider = runtime
        let reply = await Reply.request(provider, ["capabilities"])
        guard !Task.isCancelled, runtime == provider,
              reply.error == nil, let reported = reply.capabilities else { return }
        capabilities = reported
    }

    private func loadSection() async {
        let provider = runtime, section = resource
        let namespaceArgs = k8sNamespace.isEmpty
            ? ["--all-namespaces"] : ["--namespace", k8sNamespace]
        let scope = section.isKubernetes ? k8sNamespace : ""
        // Machines come from one shared backend, so they are keyed under one
        // runtime: switching the picker must not cache the listing twice.
        let cacheRuntime: Runtime = section == .machines ? .apple : provider
        let reply = await inventory.load(cacheRuntime, section, scope: scope) {
            if section == .machines {
                // Machines dispatch under their own provider token; the
                // runtime picker only decides which cached copy is shown.
                return await Reply.request(provider: "machine", ["list"])
            }
            if section.isKubernetes {
                return await Reply.request(provider, [section.rawValue] + namespaceArgs)
            }
            return await Reply.request(provider, [section.rawValue])
        }
        guard !Task.isCancelled else { return }
        snapshot = reply
        if awaitingBootReload {
            awaitingBootReload = false
            startingRuntime = false
        }
        if section == .containers, let items = reply.items {
            DomainsProxy.shared.update(containers: items)
        }
        reconcilePending()
        rebuildRows()
        // The status strip is read-only and shares the same 20 s cache. It is
        // fetched after the table so the page renders immediately.
        if section.isKubernetes, provider == .docker {
            await loadK8sStatus(provider)
        }
    }

    private func loadK8sStatus(_ provider: Runtime) async {
        let reply = await inventory.load(provider, .pods, scope: "k8s-status") {
            await Reply.request(provider, ["k8s-status"])
        }
        guard !Task.isCancelled else { return }
        k8sStatus = reply
    }

    private var k8sStatusItem: Item? {
        k8sStatus?.items?.first { $0.k8s?.kind == "status" }
    }

    /// The one closure bag still injected through `FocusedValues`, so the menu,
    /// toolbar and palette share the same actions instead of duplicating them.
    private var workspaceActions: WorkspaceActions {
        WorkspaceActions(
            refresh: { reload() },
            newItem: { newItem() },
            checkForUpdates: { checkForUpdates() },
            checkingForUpdates: checkingForUpdates,
            stopRuntime: { confirmStop = true },
            storage: { showStorage = true },
            startRuntime: { act("Start", ["boot"]) },
            select: { page in resource = page },
            toggleSidebar: { sidebarVisible.toggle() },
            deleteSelection: { deleteSelected() },
            statsForSelection: {
                if resource == .containers,
                   let item = commandSelectedRow?.item { statsTarget = item }
            },
            compose: { pickCompose() },
            registryLogin: {
                guard !busy, !commandContext.blockingSheetPresented else { return }
                registryLoginShown = true
            },
            registryLogout: {
                guard !busy, !commandContext.blockingSheetPresented else { return }
                registryLogoutShown = true
            },
            openPalette: { showPalette = true },
            selectedItem: commandSelectedRow?.item,
            selectedContainer: resource == .containers ? commandSelectedRow?.item : nil,
            sidebarVisible: sidebarVisible,
            runtime: runtime,
            runtimeRunning: ProviderStatus(runtime: runtime, reply: snapshot) == .connected,
            startingRuntime: startingRuntime
        )
    }

    private var commandSubject: CommandSubject? {
        commandSelectedRow.map { CommandSubject(row: $0, resource: resource) }
    }

    private var selectedContainerRows: [Row] {
        rows.filter { selectedRows.contains($0.id) }
    }

    private var commandSelectedRow: Row? {
        if resource == .machines {
            return rows.first(where: { $0.id == selection })
        }
        return rows.first(where: { selectedRows.contains($0.id) })
    }

    private var commandContext: CommandContext {
        CommandContext(
            runtime: runtime,
            page: resource,
            busy: busy,
            checkingForUpdates: checkingForUpdates,
            hasSnapshot: snapshot?.items != nil,
            sidebarVisible: sidebarVisible,
            subject: commandSubject,
            selectedContainerCount: resource == .containers ? selectedContainerRows.count : 0,
            blockingSheetPresented: showResult || showRun || showQuickDatabase || showCreate
                || showCompose || showUpdate || showStorage || showMachineCreate
                || machineLogs != nil || machineCloneTarget != nil || machineDelete != nil
                || machineImportTarget != nil || machinePassthroughTarget != nil
                || containerImportTarget != nil
                || renameTarget != nil || limitsTarget != nil || commitTarget != nil
                || stopTimeoutTarget != nil || killTarget != nil
                || tagTarget != nil || pushTarget != nil
                || networkAttachTarget != nil
                || registryLoginShown || registryLogoutShown
                || statsTarget != nil || logsTarget != nil || shellTarget != nil || debugShellTarget != nil
                || guestShellShown
                || logTarget != nil || kubeconfig != nil || forwardRequest != nil,
            paletteVisible: showPalette,
            capabilities: capabilities
        )
    }

    /// Every palette activation is applied after the sheet dismisses, so a
    /// command that opens another sheet or a confirmation dialog is not lost.
    private func runPendingCommand() {
        guard let invocation = pendingCommand else { return }
        pendingCommand = nil
        perform(invocation)
    }

    private func perform(_ invocation: CommandInvocation) {
        let context = commandContext.focusing(invocation.subject)
        guard let descriptor = CommandCatalog.commands(on: .palette, subject: invocation.subject)
            .first(where: { $0.id == invocation.id }),
              descriptor.availability(context).isAvailable else { return }
        apply(descriptor.action(invocation, context))
    }

    private func apply(_ intent: CommandIntent) {
        let actions = workspaceActions
        switch intent {
        case .none:
            return
        case .reload:
            actions.refresh()
        case .selectPage(let page):
            actions.select(page)
        case .setRuntime(let next):
            runtime = next
        case .toggleSidebar:
            actions.toggleSidebar()
        case .showPalette:
            showPalette = true
        case .newItem:
            actions.newItem()
        case .openRunSheet(let reference):
            prepareRun(reference)
        case .openCreateSheet(let page):
            resource = page
            name = ""
            ipv6Enabled = false
            ipv6Subnet = ""
            showCreate = true
        case .openCompose:
            actions.compose()
        case .openConsole(let item):
            console(item)
        case .openLogs(let item):
            if resource == .machines { machineLogs = item } else { logsTarget = item }
        case .liveStats(let item):
            statsTarget = item
        case .openRenameSheet(let item):
            renameTarget = item
        case .openLimitsSheet(let item):
            limitsTarget = item
        case .openCommitSheet(let item):
            commitTarget = item
        case .openStopTimeoutSheet(let item):
            stopTimeoutTarget = item
        case .openKillSheet(let item):
            killTarget = item
        case .openTagSheet(let item):
            tagTarget = item
        case .openPushSheet(let item):
            pushTarget = item
        case .openNetworkAttach(let item, let connect):
            networkAttachTarget = NetworkAttachTarget(item: item, connect: connect)
        case .openRegistryLogin:
            registryLoginShown = true
        case .openRegistryLogout:
            registryLogoutShown = true
        case .copy(let value):
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(value, forType: .string)
        case .open(let url):
            NSWorkspace.shared.open(url)
        case .checkForUpdates:
            actions.checkForUpdates()
        case .storage:
            actions.storage()
        case .startRuntime:
            actions.startRuntime()
        case .resourceUsage:
            actions.statsForSelection()
        case .confirmStopRuntime:
            actions.stopRuntime()
        case .confirmRemoval(let request):
            if request.resource == .machines {
                machineDelete = request.item
            } else {
                removal = request
                confirmDelete = true
            }
        case .batchAction(let verb):
            beginBatchAction(verb)
        case .engine(let caption, let arguments):
            if resource == .machines {
                machineEngine(caption, arguments)
            } else {
                act(caption, arguments)
            }
        }
    }

    @ViewBuilder private var content: some View {
        VStack(spacing: 0) {
            if resource.isKubernetes {
                K8sStatusBar(
                    item: k8sStatusItem,
                    error: k8sStatus?.error,
                    busy: busy,
                    onStart: { act("Kubernetes", ["k8s-start"]) },
                    onEnable: { act("Kubernetes", ["k8s-enable"]) },
                    onDisable: { confirmK8sDisable = true },
                    onKubeconfig: { fetchKubeconfig() }
                )
                K8sNamespaceBar(namespace: $k8sNamespace, statuses: k8sStatuses, status: $k8sStatusFilter)
                if resource == .services {
                    K8sForwardBar(
                        forwards: forwards,
                        busyPort: forwardBusy,
                        onStop: { stopForward($0) }
                    )
                }
                Divider()
            }
            pageContent
        }
    }

    @ViewBuilder private var pageContent: some View {
        if let snapshot {
            if let error = snapshot.error {
                if resource == .machines {
                    MachineErrorView(error: error, onRetry: { reload() })
                } else if runtime == .apple && startingRuntime {
                    LoadingView(resource: resource, reduceMotion: reduceMotion)
                } else {
                    RuntimeErrorView(
                        runtime: runtime,
                        error: error,
                        busy: busy,
                        reduceTransparency: reduceTransparency,
                        onRetry: { reload() },
                        onStart: { act("Start", ["boot"]) },
                        onStartKubernetes: resource.isKubernetes
                            ? { act("Kubernetes", ["k8s-start"]) }
                            : nil
                    )
                }
            } else if rows.isEmpty {
                if resource == .machines {
                    MachineEmptyState(
                        query: query,
                        onNew: { newItem() },
                        onClear: { query = "" }
                    )
                } else {
                    EmptyStateView(
                        resource: resource,
                        query: query.isEmpty ? k8sStatusFilter : query,
                        busy: busy,
                        onNew: { newItem() },
                        onClear: { query = ""; k8sStatusFilter = "" }
                    )
                }
            } else if resource == .machines {
                MachineTable(
                    rows: rows,
                    selection: $selection,
                    sortOrder: sortBinding,
                    busy: inFlight,
                    onStart: { machineAct("start", $0) },
                    onStop: { machineAct("stop", $0) },
                    onClone: { machineCloneTarget = $0 },
                    onExport: { exportMachine($0) },
                    onSnapshots: { machineSnapshotsTarget = $0 },
                    onResources: { machineResourcesTarget = $0 },
                    onPassthrough: { machinePassthroughTarget = MachinePassthroughTarget(item: $0) },
                    onDelete: { machineDelete = $0 },
                    onSSHConfig: { copySSHConfig($0) },
                    onLogs: { machineLogs = $0 },
                    onPrimary: { machineLogs = $0.item }
                )
            } else {
                VStack(spacing: 0) {
                    if resource == .containers, let composeFilter {
                        HStack(spacing: 8) {
                            Label("Compose project: \(composeFilter)", systemImage: "square.stack.3d.up")
                                .font(.callout)
                                .accessibilityLabel("Filtering containers for Compose project \(composeFilter)")
                            Spacer()
                            Button("Show All Containers") {
                                self.composeFilter = nil
                                applyFilter()
                            }
                            .accessibilityHint("Clears the Compose project filter")
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .background(.quaternary)
                        Divider()
                    }
                    ResourceTable(
                        rows: rows,
                        resource: resource,
                        selection: $selectedRows,
                        sortOrder: sortBinding,
                        differentiateWithoutColor: differentiateWithoutColor,
                        onDelete: { deleteSelected() },
                        onRunImage: { row in prepareRun(runtime == .apple ? row.name : row.item.key) },
                        onPrimary: { row in
                            if resource == .pods { podLogs(row.item); return }
                            guard resource == .containers else { return }
                            if row.running { console(row.item) }
                            else { logsTarget = row.item }
                        },
                        rowMenu: { row in rowActions(row) },
                        contextMenu: { row in contextActions(row) }
                    )
                }
            }
        } else {
            LoadingView(resource: resource, reduceMotion: reduceMotion)
        }
    }

    @ViewBuilder private func rowActions(_ row: Row) -> some View {
        if resource == .services {
            serviceActions(row)
        } else if resource == .networks {
            networkActions(row)
        } else if resource == .images {
            imageActions(row)
        } else if resource == .volumes {
            volumeActions(row)
        } else {
            containerActions(row)
        }
    }

    @ViewBuilder private func containerActions(_ row: Row) -> some View {
        let item = row.item
        let running = row.running
        if row.paused {
            Button("Unpause") { act(item.name, ["unpause", item.key]) }
        } else {
            Button(running ? "Stop" : "Start") { act(item.name, [running ? "stop" : "start", item.key]) }
        }
        if running {
            ForEach(row.portLinks) { link in
                Link("Open localhost:\(link.port)", destination: link.url)
            }
            Button("Restart") { act(item.name, ["restart", item.key]) }
            Button("Stop with Timeout…") { stopTimeoutTarget = item }
            Button("Kill…") { killTarget = item }
            Button("Run shell command…") { console(item) }
            if runtime == .docker {
                Button("Debug shell…") { debugShellTarget = item }
            }
            Button("Live resource usage…") { statsTarget = item }
            if runtime == .docker {
                Button("Pause") { act(item.name, ["pause", item.key]) }
            }
        }
        Button("Export Filesystem…") { exportContainerFilesystem(row) }
        if resource == .containers,
           domainsProxy.domainNames.contains(item.name.lowercased()) {
            if case .running(let port) = domainsProxy.status,
               let url = URL(string: "http://\(item.name.lowercased()).kiln.local:\(port)") {
                Link("Open HTTP Domain", destination: url)
            }
            if case .running = domainsProxy.httpsStatus,
               let url = URL(string: "https://\(item.name.lowercased()).kiln.local:\(DomainsProxy.httpsPort)") {
                Link("Open HTTPS Domain", destination: url)
            }
        }
        Divider()
        Button("Logs") { logsTarget = item }
        Button("Inspect") { act("Inspect", ["inspect-resource", "container", item.key]) }
        if runtime == .docker {
            Button("Rename…") { renameTarget = item }
            Button("Resource Limits…") { limitsTarget = item }
            Button("Manage Checkpoints…") { checkpointTarget = item }
        }
        Button("Commit to Image…") { commitTarget = item }
        Button("Copy ID") {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(item.key, forType: .string)
        }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: resource)
            confirmDelete = true
        }
    }

    @ViewBuilder private func contextActions(_ row: Row) -> some View {
        if resource == .containers {
            rowActions(row)
        } else if resource == .pods {
            Button("Logs…") { podLogs(row.item) }
            Button("Copy Pod Name") { copy(row.item.name) }
            if let namespace = row.item.k8s?.namespace {
                Button("Copy Namespace") { copy(namespace) }
            }
        } else if resource == .services {
            serviceActions(row)
        } else if !resource.isKubernetes {
            if resource == .images {
                imageActions(row)
            } else if resource == .networks {
                networkActions(row)
            } else if resource == .volumes {
                volumeActions(row)
            } else {
                Button("Remove…", role: .destructive) {
                    removal = RemovalRequest(item: row.item, resource: resource)
                    confirmDelete = true
                }
            }
        }
    }

    @ViewBuilder private func imageActions(_ row: Row) -> some View {
        let item = row.item
        Button("Run") { prepareRun(runtime == .apple ? row.name : row.item.key) }
        Button("Tag Image…") { tagTarget = item }
        Button("Push Image…") { pushTarget = item }
        Button("Save Image…") { saveImage(row) }
        Divider()
        Button("Inspect") { act("Inspect", ["inspect-resource", "image", item.key]) }
        Button("Copy ID") { copy(item.key) }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: .images)
            confirmDelete = true
        }
    }

    @ViewBuilder private func volumeActions(_ row: Row) -> some View {
        let item = row.item
        // Volume archives are a Docker-VM feature: Apple volumes are ext4
        // images on the Mac, not directories the engine can tar.
        if runtime == .docker {
            Button("Export Volume…") { exportVolume(row) }
            Button("Import into Volume…") { importVolume(row) }
            Divider()
        }
        Button("Inspect") { act("Inspect", ["inspect-resource", "volume", item.key]) }
        Button("Copy ID") { copy(item.key) }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: .volumes)
            confirmDelete = true
        }
    }

    @ViewBuilder private func networkActions(_ row: Row) -> some View {
        let item = row.item
        if runtime == .docker {
            Button("Connect Container…") {
                networkAttachTarget = NetworkAttachTarget(item: item, connect: true)
            }
            Button("Disconnect Container…") {
                networkAttachTarget = NetworkAttachTarget(item: item, connect: false)
            }
            Divider()
        }
        Button("Copy ID") { copy(item.key) }
        Button("Inspect") { act("Inspect", ["inspect-resource", "network", item.key]) }
        Divider()
        Button("Remove…", role: .destructive) {
            removal = RemovalRequest(item: item, resource: .networks)
            confirmDelete = true
        }
    }

    /// The namespace a row belongs to, from the engine metadata when present
    /// and otherwise from `<context>/<namespace>/<kind>/<name>`.
    private func namespace(of item: Item) -> String {
        if let namespace = item.k8s?.namespace, !namespace.isEmpty { return namespace }
        let parts = item.key.split(separator: "/")
        return parts.count >= 3 ? String(parts[1]) : "default"
    }

    private func podLogs(_ item: Item) {
        logTarget = PodLogTarget(namespace: namespace(of: item), pod: item.name)
    }

    @ViewBuilder private func serviceActions(_ row: Row) -> some View {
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
    private func stopForward(_ forward: K8sForward) {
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

    private func fetchKubeconfig() {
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

    private func copy(_ value: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
        AccessibilityNotification.Announcement("Copied \(value)").post()
    }

    private var stopTitle: String {
        "Stop " + runtime.title + " and interrupt its workloads?"
    }

    private var removalTitle: String {
        "Remove \(removal?.item.name ?? "resource")?"
    }

    private func resetForResource() {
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

    private func resetForRuntime(_ old: Runtime, _ new: Runtime) {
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

    private func resetComposeOutput() {
        composeError = nil
        composeOutput = nil
    }

    private func startQuickDatabase(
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

    private func newItem() {
        guard !resource.isKubernetes else { return }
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

    private func deleteSelected() {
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

    private func beginBatchAction(_ verb: String) {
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

    private func performBatchAction(_ verb: String) {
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
    private func checkForUpdates() {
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

    private func create() {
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

    private func prepareRun(_ ref: String = "") {
        folder = ""; folderReadWrite = false; network = ""; volume = ""
        image = ref; name = ""; command = ""; port = ""; showRun = true
    }

    /// Save one image as a tar on the Mac. Apple names images by reference
    /// (`alpine:3.22`), Docker by id, matching the Run action above.
    private func saveImage(_ row: Row) {
        let reference = runtime == .apple ? row.name : row.item.key
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        panel.nameFieldStringValue =
            reference.replacingOccurrences(of: "/", with: "-")
            .replacingOccurrences(of: ":", with: "-") + ".tar"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Save Image", ["image-save", reference, url.path])
    }

    private func exportContainerFilesystem(_ row: Row) {
        let panel = NSSavePanel()
        panel.title = "Export Container Filesystem"
        panel.prompt = "Export"
        panel.canCreateDirectories = true
        panel.nameFieldStringValue =
            row.name.replacingOccurrences(of: "/", with: "-") + ".tar"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Export Container Filesystem", ["container-export", row.item.key, url.path])
    }

    private func pickContainerArchive() {
        guard runtime == .docker else { return }
        let panel = NSOpenPanel()
        panel.title = "Import Container Filesystem"
        panel.prompt = "Choose Archive"
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        containerImportTarget = ContainerArchiveTarget(url: url)
    }

    private func importContainerFilesystem(_ archive: URL, as reference: String) {
        guard runtime == .docker, !busy else { return }
        containerImportTarget = nil
        act("Import Container Filesystem", ["container-import", archive.path, reference])
    }

    /// Export a Docker VM volume as a tar on the Mac. The engine tars the
    /// guest's volume directory over one SSH session.
    private func exportVolume(_ row: Row) {
        let panel = NSSavePanel()
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = row.name.replacingOccurrences(of: "/", with: "-") + ".tar"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Export Volume", ["volume-export", row.item.key, url.path])
    }

    /// Import a tar into an existing Docker VM volume.
    private func importVolume(_ row: Row) {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Import Volume", ["volume-import", row.item.key, url.path])
    }

    private func loadImage() {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        act("Load Image", ["image-load", url.path])
    }

    private func pickCompose() {
        composeError = nil
        composeOutput = nil
        // Read the saved project list only when the sheet is about to show,
        // instead of doing disk I/O on every window appearance.
        composeProjects = ComposeProjectStore.load()
        showCompose = true
    }

    /// Identity of the project currently in the sheet.
    private var composeKey: String { project + "\u{0}" + composeFile }

    /// Rows the engine already labels with this project, so the table can filter
    /// without guessing from container names.
    private var composeContainerCount: Int? {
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

    private func removeCompose(_ entry: ComposeProject) {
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

    private func filterComposeContainers() {
        guard !project.isEmpty else { return }
        composeFilter = project
        resource = .containers
        showCompose = false
    }

    /// Runs one engine verb for the project in the sheet. Kept separate from
    /// `act` so progress and errors stay in the sheet instead of a modal result
    /// window, and so other rows remain interactive.
    private func runCompose(_ action: String) {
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
    private func console(_ item: Item) {
        shellTarget = item
    }

    private func copyResult() {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(message, forType: .string)
    }

    private func remove(_ request: RemovalRequest) {
        act("Remove " + request.item.name, ["delete", request.kind, request.item.key])
    }

    private func renameContainer(_ item: Item, to newName: String) {
        renameTarget = nil
        act("Rename Container", ["rename", item.key, newName])
    }

    private func updateContainerLimits(_ item: Item, cpus: Int, memoryMiB: Int) {
        limitsTarget = nil
        act("Resource Limits", ["update-limits", item.key, String(cpus), String(memoryMiB)])
    }

    private func commitContainer(_ item: Item, reference: String) {
        commitTarget = nil
        act("Commit Container", ["commit", item.key, reference])
    }

    private func attachNetwork(_ target: NetworkAttachTarget, container: String) {
        networkAttachTarget = nil
        let verb = target.connect ? "network-connect" : "network-disconnect"
        act(
            target.connect ? "Connect Container" : "Disconnect Container",
            [verb, target.item.key, container]
        )
    }

    private func registryLogin(server: String, username: String, password: String) {
        registryLoginShown = false
        // The password travels to the engine over stdin, never argv.
        act("Registry Login", ["registry-login", server, username], input: Data(password.utf8))
    }

    private func registryLogout(server: String) {
        registryLogoutShown = false
        act("Registry Logout", ["registry-logout", server])
    }

    private func imageRowReference(_ item: Item) -> String {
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

    private func act(_ caption: String, _ args: [String], input: Data? = nil) {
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

    // MARK: Machines

    /// Machine mutations always talk to the `machine` provider, never to the
    /// container runtime selected in the sidebar.
    private func machineAct(_ verb: String, _ item: Item) {
        guard !inFlight.contains(item.key) else { return }
        inFlight.insert(item.key)
        let overlay = PendingAction.forAction(verb)
        if let overlay {
            pending[item.key] = overlay
            rebuildRows()
        }
        AccessibilityNotification.Announcement(overlay?.label ?? "Working").post()
        Task {
            let reply = await Reply.request(
                provider: "machine", [verb, item.key], timeout: Reply.actionTimeout)
            if let error = reply.error {
                pending[item.key] = nil
                inFlight.remove(item.key)
                settled.remove(item.key)
                rebuildRows()
                title = "Machine \(verb.capitalized)"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Machine \(verb) failed. \(error)").post()
            } else {
                // Hold the overlay until the refreshed list lands.
                settled.insert(item.key)
                AccessibilityNotification.Announcement(
                    reply.output ?? "Machine \(verb) finished").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func setMachineResources(_ item: Item, cpus: Int, memoryMiB: Int) {
        guard !inFlight.contains(item.key) else { return }
        machineResourcesTarget = nil
        inFlight.insert(item.key)
        AccessibilityNotification.Announcement(
            "Updating resources for \(item.name)").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["set-resources", item.name, String(cpus), String(memoryMiB)]
            )
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "Machine Resources"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Updating resources failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Machine resources updated").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func createMachine() {
        let name = machineName
        let existing = (snapshot?.items ?? []).map(\.name)
        guard MachinePresentation.nameProblem(name, existing: existing) == nil else { return }
        showMachineCreate = false
        guard !busy else { return }
        busy = true
        AccessibilityNotification.Announcement("Creating \(name)").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["create", name, String(machineCPUs), String(machineMemory)],
                timeout: Reply.actionTimeout)
            busy = false
            if let error = reply.error {
                title = "Create Machine"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Creating \(name) failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Created \(name)").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func cloneMachine(_ item: Item, name: String) {
        let existing = (snapshot?.items ?? []).map(\.name)
        guard MachinePresentation.nameProblem(name, existing: existing) == nil,
              !busy, !inFlight.contains(item.key) else { return }
        machineCloneTarget = nil
        inFlight.insert(item.key)
        busy = true
        AccessibilityNotification.Announcement("Cloning \(item.name) as \(name)").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["clone", item.name, name],
                timeout: Reply.actionTimeout
            )
            busy = false
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "Clone Machine"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Cloning \(item.name) failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Cloned \(item.name) as \(name)").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func pickMachinePackage() {
        let panel = NSOpenPanel()
        panel.title = "Import Linux Machine"
        panel.prompt = "Choose Package"
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        machineImportTarget = MachinePackageURL(url: url)
    }

    private func exportMachine(_ item: Item) {
        guard !busy, !inFlight.contains(item.key) else { return }
        let panel = NSSavePanel()
        panel.title = "Export Linux Machine"
        panel.prompt = "Export"
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = "\(item.name).kiln-machine"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        performMachinePackageAction(
            "Export Machine",
            args: ["export", item.name, url.path],
            rowKey: item.key
        )
    }

    private func importMachine(_ package: URL, name: String) {
        let existing = (snapshot?.items ?? []).map(\.name)
        guard MachinePresentation.nameProblem(name, existing: existing) == nil,
              !busy else { return }
        machineImportTarget = nil
        performMachinePackageAction(
            "Import Machine",
            args: ["import", package.path, name],
            rowKey: nil
        )
    }

    private func setMachinePassthrough(_ item: Item, usb: String, serial: String) {
        guard !busy, !inFlight.contains(item.key) else { return }
        machinePassthroughTarget = nil
        inFlight.insert(item.key)
        busy = true
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["set-passthrough", item.name, usb.lowercased(), serial],
                timeout: Reply.actionTimeout
            )
            busy = false
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "Device Passthrough"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Updating device passthrough failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Device passthrough updated").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func performMachinePackageAction(
        _ title: String,
        args: [String],
        rowKey: String?
    ) {
        guard !busy else { return }
        if let rowKey { inFlight.insert(rowKey) }
        busy = true
        AccessibilityNotification.Announcement("\(title) in progress").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                args,
                timeout: Reply.actionTimeout
            )
            busy = false
            if let rowKey { inFlight.remove(rowKey) }
            if let error = reply.error {
                self.title = title
                message = error
                showResult = true
                AccessibilityNotification.Announcement("\(title) failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(reply.output ?? "\(title) complete").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func copySSHConfig(_ item: Item) {
        guard !inFlight.contains(item.key) else { return }
        inFlight.insert(item.key)
        Task {
            let reply = await Reply.request(
                provider: "machine", ["ssh-config", item.key])
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "SSH Config"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "SSH config failed. \(error)").post()
            } else {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(reply.output ?? "", forType: .string)
                AccessibilityNotification.Announcement(
                    "SSH config for \(item.name) copied").post()
            }
            rebuildRows()
        }
    }

    /// Deletion is confirmed with the exact name in the sheet. A running
    /// machine is stopped gracefully first; if that fails nothing is deleted.
    private func deleteMachine(_ item: Item, stopFirst: Bool) {
        machineDelete = nil
        guard !inFlight.contains(item.key) else { return }
        inFlight.insert(item.key)
        pending[item.key] = .removing
        rebuildRows()
        Task {
            if stopFirst {
                let stop = await Reply.request(
                    provider: "machine", ["stop", item.key], timeout: Reply.actionTimeout)
                if let error = stop.error {
                    finishMachineDelete(item, error: error)
                    return
                }
            }
            let reply = await Reply.request(
                provider: "machine", ["delete", item.key], timeout: Reply.actionTimeout)
            finishMachineDelete(item, error: reply.error, output: reply.output)
        }
    }

    private func finishMachineDelete(_ item: Item, error: String?, output: String? = nil) {
        if let error {
            pending[item.key] = nil
            inFlight.remove(item.key)
            settled.remove(item.key)
            rebuildRows()
            title = "Delete Machine"
            message = error
            showResult = true
            AccessibilityNotification.Announcement(
                "Deleting \(item.name) failed. \(error)").post()
        } else {
            settled.insert(item.key)
            AccessibilityNotification.Announcement(
                output ?? "Deleted \(item.name)").post()
        }
        inventory.invalidate(.machines)
        refresh = UUID()
    }

    /// Read-only summary built from the decoded row, so Inspect never spawns a
    /// process that `machine.rs` does not implement.
    private func machineDescription(_ item: Item) -> String {
        let machine = item.machine
        var lines = [
            "Name: \(item.name)",
            "State: \(MachineState(item.state).title)",
            "Distro: \(item.source.isEmpty ? "Unknown" : item.source)",
        ]
        if let backend = machine?.backend { lines.append("Backend: \(backend)") }
        if let arch = machine?.arch { lines.append("Architecture: \(arch)") }
        if let cpus = machine?.cpus { lines.append("CPUs: \(cpus)") }
        if let memory = MachinePresentation.memory(machine?.memoryMiB) {
            lines.append("Memory: \(memory)")
        }
        if let disk = MachinePresentation.disk(
            virtual: machine?.diskVirtualGiB, used: machine?.diskUsedGiB) {
            lines.append("Disk: \(disk)")
        }
        if let user = machine?.sshUser, let host = machine?.sshHost,
           let port = machine?.sshPort {
            lines.append("SSH: \(user)@\(host):\(port)")
        }
        if let isolated = machine?.isolated {
            lines.append("Isolated: \(isolated ? "yes" : "no")")
        }
        if let created = machine?.createdAt { lines.append("Created: \(created)") }
        if let path = machine?.configPath { lines.append("Config: \(path)") }
        return lines.joined(separator: "\n")
    }

    /// Routes the shared command palette's machine for machine.
    private func machineEngine(_ caption: String, _ arguments: [String]) {
        guard let item = rows.first(where: { $0.item.key == arguments.last })?.item
        else { return }
        switch arguments.first {
        case "start": machineAct("start", item)
        case "stop": machineAct("stop", item)
        case "delete": machineDelete = item
        case "logs": machineLogs = item
        case "ssh-config": copySSHConfig(item)
        case "inspect":
            title = "Inspect \(item.name)"
            message = machineDescription(item)
            showResult = true
        default:
            title = caption
            message = "\(caption) is not available for machines."
            showResult = true
        }
    }
}

// MARK: - Sidebar

