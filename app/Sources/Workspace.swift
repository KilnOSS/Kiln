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
        inventory.invalidate(runtime)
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
    /// Global work only: runtime boot/shutdown, pulls, runs and Compose. Row
    /// lifecycle actions use `pending` instead so the rest of the window stays
    /// responsive.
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
    @State private var confirmStop = false
    @State private var confirmDelete = false
    @State private var removal: RemovalRequest?
    @State private var selected: Item?
    @State private var selection: Item.ID?
    @State private var statsTarget: Item?
    @FocusState private var focused: WorkspaceField?
    @State private var image = ""
    @State private var name = ""
    @State private var command = ""
    @State private var composeFile = ""
    @State private var project = ""
    @State private var showPalette = false
    @State private var pendingCommand: CommandInvocation?

    /// The single place that derives rows. Every mutation of its inputs must call
    /// this: snapshot assignment, query, sortColumn and sortAscending.
    private func rebuildRows() {
        let all = (snapshot?.items ?? []).map { Row($0, pending: pending[$0.key]) }
        let filtered = query.isEmpty ? all : all.filter { $0.matches(query) }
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
                onStart: { act("Start", ["boot"]) },
                onStop: { confirmStop = true }
            )
        } detail: {
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .navigationTitle(resource.rawValue.capitalized)
                .navigationSubtitle(runtime.title)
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
        .confirmationDialog("Stop " + runtime.title + " and interrupt its workloads?", isPresented: $confirmStop, titleVisibility: .visible) {
            Button("Stop runtime", role: .destructive) { act("Stop", ["shutdown"]) }
        }
        .confirmationDialog(
            "Remove \(removal?.item.name ?? "resource")?",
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
                composeFile: composeFile,
                project: $project,
                isPresented: $showCompose,
                focused: $focused,
                onAction: { runCompose($0) }
            )
        }
        .sheet(item: $statsTarget) { item in
            LiveStats(runtime: runtime, item: item)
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
        .onChange(of: resource) {
            query = ""; snapshot = nil; rows = []
            pending = [:]; settled = []; inFlight = []
        }
        .onChange(of: runtime) { old, new in
            // A runtime switch must never be served from a warm cache, and it
            // cancels work aimed at the runtime being left behind.
            inventory.invalidate(old)
            inventory.invalidate(new)
            query = ""; snapshot = nil; rows = []
            pending = [:]; settled = []; inFlight = []
        }
        .task(id: runtime.rawValue + resource.rawValue + refresh.uuidString) {
            let provider = runtime, section = resource
            let reply = await inventory.load(provider, section) {
                await Reply.request(provider, [section.rawValue])
            }
            if !Task.isCancelled {
                snapshot = reply
                reconcilePending()
                rebuildRows()
            }
        }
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
                || showCompose || showUpdate || showStorage || statsTarget != nil,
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
            removal = request
            confirmDelete = true
        case .engine(let caption, let arguments):
            act(caption, arguments)
        }
    }

    @ViewBuilder private var content: some View {
        if let snapshot {
            if let error = snapshot.error {
                RuntimeErrorView(
                    runtime: runtime,
                    error: error,
                    busy: busy,
                    reduceTransparency: reduceTransparency,
                    onRetry: { reload() },
                    onStart: { act("Start", ["boot"]) }
                )
            } else if rows.isEmpty {
                EmptyStateView(
                    resource: resource,
                    query: query,
                    busy: busy,
                    onNew: { newItem() },
                    onClear: { query = "" }
                )
            } else {
                ResourceTable(
                    rows: rows,
                    resource: resource,
                    selection: $selection,
                    sortOrder: sortBinding,
                    differentiateWithoutColor: differentiateWithoutColor,
                    onDelete: { deleteSelected() },
                    onRunImage: { row in prepareRun(runtime == .apple ? row.name : row.item.key) },
                    onPrimary: { row in
                        guard resource == .containers else { return }
                        if row.running { console(row.item) }
                        else { act("Logs", ["logs", row.item.key]) }
                    },
                    rowMenu: { row in rowActions(row) },
                    contextMenu: { row in contextActions(row) }
                )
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
        Button("Logs") { act("Logs", ["logs", item.key]) }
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
        } else {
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

    private func newItem() {
        if resource == .networks || resource == .volumes {
            name = ""
            showCreate = true
        } else { prepareRun() }
    }

    private func deleteSelected() {
        guard let row = rows.first(where: { $0.id == selection }) else { return }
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
        let panel = NSOpenPanel()
        panel.allowedContentTypes = [.yaml]
        guard panel.runModal() == .OK, let url = panel.url else { return }
        composeFile = url.path; project = ""; showCompose = true
    }

    private func runCompose(_ action: String) {
        guard !project.isEmpty else { return }
        showCompose = false
        act("Compose", ["compose", composeFile, project, action])
    }

    private func console(_ item: Item) {
        selected = item; command = ""; message = ""; title = item.name; showResult = true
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
}

// MARK: - Sidebar

