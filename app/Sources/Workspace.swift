import SwiftUI
import AppKit
import UniformTypeIdentifiers
@MainActor
struct Workspace: View {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.accessibilityDifferentiateWithoutColor) private var differentiateWithoutColor
    @State private var inventory = Inventory()
    @State private var profile = "small"
    @State private var folder = ""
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
    @State private var refresh = UUID()
    @State private var snapshot: Reply?
    /// Derived table rows. Rebuilt only when snapshot, query or sort changes, so
    /// unrelated state (busy, sheets, message) never re-filters or re-sorts.
    @State private var rows: [Row] = []
    /// Global work only: runtime boot/shutdown, pulls and runs. Row lifecycle
    /// actions and Compose use their own scoped progress instead so the rest of
    /// the window stays responsive.
    @State private var busy = false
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
    @State private var port = ""
    @State private var showCreate = false
    @State private var showCompose = false
    /// Machines have their own create form; the run sheet never opens for them.
    @State private var showMachineCreate = false
    @State private var machineName = ""
    @State private var machineCPUs = 2
    @State private var machineMemory = 2048
    @State private var machineLogs: Item?
    @State private var machineDelete: Item?
    @State private var confirmStop = false
    @State private var confirmDelete = false
    @State private var removal: RemovalRequest?
    @State private var selected: Item?
    @State private var selection: Item.ID?
    @State private var statsTarget: Item?
    @State private var logsTarget: Item?
    @State private var shellTarget: Item?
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

    /// The single place that derives rows. Every mutation of its inputs must call
    /// this: snapshot assignment, query, sortColumn and sortAscending.
    private func rebuildRows() {
        let all = (snapshot?.items ?? []).map { Row($0, pending: pending[$0.key]) }
        var filtered = query.isEmpty ? all : all.filter { $0.matches(query) }
        // Filter by Compose project only when this engine actually labels
        // container rows with one; otherwise the sheet's last `ps` output is
        // the honest source and rows are left untouched.
        if resource == .containers, let composeFilter,
           all.contains(where: { $0.item.project != nil }) {
            filtered = filtered.filter { $0.item.project == composeFilter }
        }
        rows = filtered.sorted(using: sortOrder)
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
                onSocket: { act("Docker socket", ["socket"]) },
                onSocketStop: { act("Stop Docker socket", ["socket-stop"]) },
                onK8sStart: { act("Kubernetes", ["k8s-start"]) },
                onK8sStop: { act("Kubernetes", ["k8s-stop"]) },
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
                        onNew: { newItem() },
                        onPalette: { showPalette = true }
                    )
                }
        }
        .confirmationDialog(stopTitle, isPresented: $confirmStop, titleVisibility: .visible) {
            Button("Stop runtime", role: .destructive) { act("Stop", ["shutdown"]) }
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
                name: $name,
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
                network: $network,
                volume: $volume,
                folder: $folder,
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
                        let args = ["launch", name, image, profile, port, network, volume, folder]
                        act("Run", args + (command.isEmpty ? [] : ["sh", "-c", command]))
                    } else {
                        // `run-published` is the host-forwarding contract:
                        // name, image, port, then the optional command.
                        let args = port.isEmpty
                            ? ["run", name, image]
                            : ["run-published", name, image, port]
                        act("Run", args + (command.isEmpty ? [] : ["sh", "-c", command]))
                    }
                }
            )
        }
        .sheet(isPresented: $showCompose) {
            ComposeSheet(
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
        .sheet(item: $machineDelete) { item in
            MachineDeleteSheet(item: item) { stopFirst in
                deleteMachine(item, stopFirst: stopFirst)
            }
        }
        .sheet(item: $statsTarget) { item in
            LiveStats(runtime: runtime, item: item)
        }
        .sheet(item: $logsTarget) { item in
            LogSheet(runtime: runtime, item: item)
        }
        .sheet(item: $shellTarget) { item in
            TerminalSheet(runtime: runtime, item: item)
        }
        .sheet(isPresented: $showStorage) {
            StorageSheet(runtime: runtime, isPresented: $showStorage)
        }
        .sheet(isPresented: $showPalette, onDismiss: runPendingCommand) {
            CommandPalette(context: commandContext) { invocation in
                pendingCommand = invocation
                showPalette = false
            }
        }
        .focusedSceneValue(\.workspaceActions, workspaceActions)
        .onChange(of: query) { rebuildRows() }
        .onChange(of: sortColumn) { rebuildRows() }
        .onChange(of: sortAscending) { rebuildRows() }
        .onChange(of: resource) { resetForResource() }
        .onChange(of: runtime) { old, new in resetForRuntime(old, new) }
        .onChange(of: composeFile) { resetComposeOutput() }
        .onChange(of: project) { resetComposeOutput() }
        .task(id: runtime.rawValue + resource.rawValue + refresh.uuidString) {
            await loadSection()
        }
        .onAppear {
            composeProjects = ComposeProjectStore.load()
            // Kubernetes pages are Docker-only; a restored selection must not
            // point at them when the Apple runtime is selected.
            if runtime == .apple && resource.isKubernetes { resource = .containers }
        }
    }

    private func loadSection() async {
        let provider = runtime, section = resource
        let reply = await inventory.load(provider, section) {
            if section == .machines {
                // Machines dispatch under their own provider token; the
                // runtime picker only decides which cached copy is shown.
                return await Reply.request(provider: "machine", ["list"])
            }
            return await Reply.request(provider, [section.rawValue])
        }
        guard !Task.isCancelled else { return }
        snapshot = reply
        if section == .containers, let items = reply.items {
            DomainsProxy.shared.update(containers: items)
        }
        reconcilePending()
        rebuildRows()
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
                   let item = rows.first(where: { $0.id == selection })?.item { statsTarget = item }
            },
            compose: { pickCompose() },
            openPalette: { showPalette = true },
            selectedItem: rows.first(where: { $0.id == selection })?.item,
            selectedContainer: resource == .containers ? rows.first(where: { $0.id == selection })?.item : nil,
            sidebarVisible: sidebarVisible,
            runtime: runtime
        )
    }

    private var commandSubject: CommandSubject? {
        rows.first(where: { $0.id == selection })
            .map { CommandSubject(row: $0, resource: resource) }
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
            blockingSheetPresented: showResult || showRun || showCreate
                || showCompose || showUpdate || showStorage || showMachineCreate
                || machineLogs != nil || machineDelete != nil
                || statsTarget != nil || logsTarget != nil || shellTarget != nil,
            paletteVisible: showPalette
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
            showCreate = true
        case .openCompose:
            actions.compose()
        case .openConsole(let item):
            console(item)
        case .openLogs(let item):
            if resource == .machines { machineLogs = item } else { logsTarget = item }
        case .liveStats(let item):
            statsTarget = item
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
        case .engine(let caption, let arguments):
            if resource == .machines {
                machineEngine(caption, arguments)
            } else {
                act(caption, arguments)
            }
        }
    }

    @ViewBuilder private var content: some View {
        if let snapshot {
            if let error = snapshot.error {
                if resource == .machines {
                    MachineErrorView(error: error, onRetry: { reload() })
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
                        query: query,
                        busy: busy,
                        onNew: { newItem() },
                        onClear: { query = "" }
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
                                rebuildRows()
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
                        selection: $selection,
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
        let item = row.item
        let running = row.running
        Button(running ? "Stop" : "Start") { act(item.name, [running ? "stop" : "start", item.key]) }
        if running {
            ForEach(row.portLinks) { link in
                Link("Open localhost:\(link.port)", destination: link.url)
            }
            Button("Restart") { act(item.name, ["restart", item.key]) }
            Button("Run shell command…") { console(item) }
            Button("Live resource usage…") { statsTarget = item }
        }
        Divider()
        Button("Logs") { logsTarget = item }
        Button("Inspect") { act("Inspect", ["inspect", item.key]) }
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
            Button("Logs") { podLogs(row.item) }
        } else if !resource.isKubernetes {
            if resource == .images {
                Button("Run") { prepareRun(runtime == .apple ? row.name : row.item.key) }
                Divider()
            }
            Button("Remove…", role: .destructive) {
                removal = RemovalRequest(item: row.item, resource: resource)
                confirmDelete = true
            }
        }
    }

    /// Pod keys are `<context>/<namespace>/pod/<name>`.
    private func podLogs(_ item: Item) {
        let parts = item.key.split(separator: "/")
        guard parts.count == 4 else { return }
        act("Logs", ["pod-logs", String(parts[1]), String(parts[3])])
    }

    private var stopTitle: String {
        "Stop " + runtime.title + " and interrupt its workloads?"
    }

    private var removalTitle: String {
        "Remove \(removal?.item.name ?? "resource")?"
    }

    private func resetForResource() {
        query = ""
        snapshot = nil
        rows = []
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
        if new == .apple && resource.isKubernetes {
            resource = .containers
        }
    }

    private func resetComposeOutput() {
        composeError = nil
        composeOutput = nil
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
            showCreate = true
        } else { prepareRun() }
    }

    private func deleteSelected() {
        guard let row = rows.first(where: { $0.id == selection }) else { return }
        if resource == .machines {
            machineDelete = row.item
            return
        }
        removal = RemovalRequest(item: row.item, resource: resource)
        confirmDelete = true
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
        act("Create", [resource == .networks ? "create-network" : "create-volume", name])
    }

    private func prepareRun(_ ref: String = "") {
        folder = ""; network = ""; volume = ""
        image = ref; name = ""; command = ""; port = ""; showRun = true
    }

    private func pickCompose() {
        composeError = nil
        composeOutput = nil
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

    /// The row a lifecycle verb targets, if any. Derived from the current rows
    /// so every call site (toolbar, menu, palette, context menu) gets the same
    /// optimistic treatment without repeating itself.
    private func lifecycleSubject(_ args: [String]) -> Item? {
        guard args.count >= 2,
              PendingAction.forAction(args[0]) != nil else { return nil }
        return rows.first(where: { $0.item.key == args[1] })?.item
    }

    private func act(_ caption: String, _ args: [String]) {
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
            let reply = await Reply.request(provider, args)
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
            } else if reply.error != nil || ["logs", "inspect", "stats", "usage", "disk", "compose", "boot"].contains(args[0]) {
                title = caption
                message = bounded(reply.error ?? reply.output ?? "")
                if message.isEmpty { message = args[0] == "boot" ? "Runtime started" : "No output" }
                showResult = true
                AccessibilityNotification.Announcement(
                    reply.error.map { "\(caption) failed. \($0)" } ?? "\(caption) finished"
                ).post()
            }
            let readOnly = ["logs", "stats", "usage", "disk", "inspect"].contains(args[0])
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

