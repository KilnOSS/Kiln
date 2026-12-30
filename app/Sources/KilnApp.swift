import SwiftUI
struct WorkspaceActions {
    var refresh: () -> Void
    var newItem: () -> Void
    var checkForUpdates: () -> Void
    var checkingForUpdates: Bool
    var stopRuntime: () -> Void
    var storage: () -> Void
    var startRuntime: () -> Void
    var select: (Resource) -> Void
    var toggleSidebar: () -> Void
    var deleteSelection: () -> Void
    var statsForSelection: () -> Void
    var compose: () -> Void
    var registryLogin: () -> Void
    var registryLogout: () -> Void
    var openPalette: () -> Void
    var selectedItem: Item?
    var selectedContainer: Item?
    var sidebarVisible: Bool
    var runtime: Runtime
    var runtimeRunning: Bool
    var startingRuntime: Bool
}

private struct WorkspaceActionsKey: FocusedValueKey {
    typealias Value = WorkspaceActions
}

extension FocusedValues {
    var workspaceActions: WorkspaceActions? {
        get { self[WorkspaceActionsKey.self] }
        set { self[WorkspaceActionsKey.self] = newValue }
    }
}

struct WorkspaceCommands: Commands {
    @FocusedValue(\.workspaceActions) private var actions
    @Environment(\.openWindow) private var openWindow

    /// Kept local to avoid a second definition of `Resource.shortcut` in
    /// Inventory.swift.
    private func shortcut(for page: Resource) -> KeyEquivalent {
        switch page {
        case .containers: "1"
        case .images: "2"
        case .volumes: "3"
        case .networks: "4"
        case .machines: "5"
        case .pods: "6"
        case .services: "7"
        }
    }

    var body: some Commands {
        // File > New… owns ⌘N. "replacing" avoids stacking on the system item.
        CommandGroup(replacing: .newItem) {
            Button("New…") { actions?.newItem() }
                .keyboardShortcut("n")
                .disabled(actions == nil)
        }
        CommandGroup(after: .newItem) {
            Button("New Window") { openWindow(id: "kiln") }
                .keyboardShortcut("n", modifiers: [.command, .shift])
        }

        // Edit > Delete Selected… makes the existing ⌘⌫ path discoverable.
        CommandGroup(after: .pasteboard) {
            Divider()
            Button("Delete Selected…") { actions?.deleteSelection() }
                .keyboardShortcut(.delete, modifiers: .command)
                .disabled(actions?.selectedItem == nil)
        }

        // View > resource pages and sidebar.
        CommandGroup(after: .sidebar) {
            Divider()
            ForEach(Resource.allCases) { page in
                Button(page.rawValue.capitalized) { actions?.select(page) }
                    .keyboardShortcut(shortcut(for: page), modifiers: .command)
                    .disabled(actions == nil)
            }
            Divider()
            Button(actions?.sidebarVisible == true ? "Hide Sidebar" : "Show Sidebar") {
                actions?.toggleSidebar()
            }
            .keyboardShortcut("s", modifiers: [.command, .control])
            .disabled(actions == nil)
            Divider()
            Button("Command Palette…") { actions?.openPalette() }
                .keyboardShortcut("k")
                .disabled(actions == nil)
        }

        // Runtime and workspace actions live in their own menu so File stays
        // conventional.
        CommandMenu("Kiln") {
            Button("Refresh") { actions?.refresh() }
                .keyboardShortcut("r")
                .disabled(actions == nil)
            Button("Storage Usage") { actions?.storage() }
                .keyboardShortcut("d", modifiers: [.command, .shift])
                .disabled(actions == nil)
            Divider()
            Button(actions?.checkingForUpdates == true ? "Checking for Updates…" : "Check for Updates…") {
                actions?.checkForUpdates()
            }
            .keyboardShortcut("u", modifiers: [.command, .shift])
            .disabled(actions == nil || actions?.checkingForUpdates == true)
            Divider()
            if actions?.runtimeRunning == true {
                Button("Stop Runtime…") { actions?.stopRuntime() }
                    .disabled(actions == nil)
            } else if actions?.startingRuntime == true {
                Button("Starting Runtime…") {}
                    .disabled(true)
            } else {
                Button("Start Runtime") { actions?.startRuntime() }
                    .disabled(actions == nil)
            }
            Divider()
            Button("Live Resource Usage…") { actions?.statsForSelection() }
                .disabled(actions?.selectedContainer == nil)
            Button("Docker Compose…") { actions?.compose() }
                .disabled(actions?.runtime != .docker)
            Divider()
            Button("Registry Login…") { actions?.registryLogin() }
                .disabled(actions == nil)
            Button("Registry Logout…") { actions?.registryLogout() }
                .disabled(actions == nil)
        }
    }
}

// MARK: - Glass modifiers

@main struct Kiln: App {
    /// One cache for the window and the menu bar: both list the same runtime,
    /// and separate instances could never coalesce or share a flight.
    @State private var inventory = Inventory()
    @AppStorage("kiln.domainsProxy.enabled") private var domainsProxyEnabled = false
    @AppStorage("kiln.domainsProxy.port") private var domainsProxyPort = Int(DomainsProxy.defaultPort)
    @AppStorage("kiln.dockerSocket.autoStart") private var dockerSocketAutoStart = false
    @AppStorage("kiln.updates.autoCheck") private var autoCheckUpdates = true
    @State private var availableUpdate: UpdateStatus?

    private var proxyPort: UInt16 {
        UInt16(min(max(domainsProxyPort, 1), Int(UInt16.max)))
    }

    var body: some Scene {
        WindowGroup("Kiln", id: "kiln") {
            Workspace(inventory: inventory)
                .frame(minWidth: 840, minHeight: 480)
                .task {
                    if domainsProxyEnabled, DomainsProxy.shared.status == .stopped {
                        DomainsProxy.shared.start(port: proxyPort)
                    }
                    if dockerSocketAutoStart {
                        Task.detached(priority: .utility) {
                            guard let exe = Bundle.main.executableURL?
                                .deletingLastPathComponent()
                                .appendingPathComponent("kiln-engine") else { return }
                            let process = Process()
                            process.executableURL = exe
                            process.arguments = ["docker", "socket"]
                            process.standardInput = FileHandle.nullDevice
                            process.standardOutput = FileHandle.nullDevice
                            process.standardError = FileHandle.nullDevice
                            try? process.run()
                        }
                    }
                    if autoCheckUpdates {
                        let status = await UpdateChecker.check()
                        if case .updateAvailable = status {
                            availableUpdate = status
                        }
                    }
                }
                .alert(
                    availableUpdate?.title ?? "Update available",
                    isPresented: Binding(
                        get: { availableUpdate != nil },
                        set: { if !$0 { availableUpdate = nil } }
                    ),
                    presenting: availableUpdate
                ) { status in
                    if let url = status.downloadURL {
                        Button("Download") {
                            NSWorkspace.shared.open(url)
                            availableUpdate = nil
                        }
                    }
                    Button("Later", role: .cancel) { availableUpdate = nil }
                } message: { status in
                    Text(status.message)
                }
        }.defaultSize(width: 1040, height: 650)
            .defaultPosition(.center)
            .windowResizability(.contentMinSize)
            .windowToolbarStyle(.unified)
            .commands { WorkspaceCommands() }
        MenuBarExtra("Kiln", systemImage: "shippingbox") {
            MenuBarView(inventory: inventory)
        }
        .menuBarExtraStyle(.window)
        Settings {
            SettingsView()
        }
    }
}
