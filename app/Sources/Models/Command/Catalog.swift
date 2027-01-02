import SwiftUI

// MARK: - Catalog

/// The single source of truth for what a command is and when it is available.
enum CommandCatalog {
    static let all: [CommandDescriptor] = runtime + pages + navigation + selection + batch + creation

    private static let byID: [CommandID: CommandDescriptor] =
        Dictionary(uniqueKeysWithValues: all.map { ($0.id, $0) })

    static func descriptor(_ id: CommandID) -> CommandDescriptor? { byID[id] }

    static func commands(on surface: CommandSurfaces, subject: CommandSubject? = nil) -> [CommandDescriptor] {
        var result = all.filter { $0.surfaces.contains(surface) }
        if surface == .palette || surface == .contextMenu {
            result += portCommands(for: subject)
        }
        return result
    }

    // MARK: Availability helpers

    private static func idle(_ context: CommandContext) -> CommandAvailability {
        context.busy ? .unavailable(.busy) : .available
    }

    private static func container(_ context: CommandContext, running: Bool) -> CommandAvailability {
        if context.busy { return .unavailable(.busy) }
        guard let subject = context.subject else { return .unavailable(.noSelection) }
        guard subject.resource == .containers else { return .unavailable(.notAContainer) }
        if running && !subject.running { return .unavailable(.containerNotRunning) }
        if !running && subject.paused { return .unavailable(.containerPaused) }
        if !running && subject.running { return .unavailable(.containerAlreadyRunning) }
        return .available
    }

    private static func subject(_ context: CommandContext) -> CommandAvailability {
        if context.busy { return .unavailable(.busy) }
        return context.subject == nil ? .unavailable(.noSelection) : .available
    }

    private static func imageSubject(_ context: CommandContext) -> CommandAvailability {
        if context.busy { return .unavailable(.busy) }
        guard let subject = context.subject else { return .unavailable(.noSelection) }
        guard subject.resource == .images else { return .unavailable(.notAnImage) }
        return .available
    }

    private static func anyContainerReason(_ context: CommandContext) -> UnavailableReason? {
        if context.busy { return .busy }
        guard let subject = context.subject else { return .noSelection }
        if subject.resource != .containers { return .notAContainer }
        return nil
    }

    private static func anyContainer(_ context: CommandContext) -> CommandAvailability {
        anyContainerReason(context).map(CommandAvailability.unavailable) ?? .available
    }

    /// Feature gate backed by the engine's capabilities reply. On Apple
    /// Container it returns the exact missing `container` subcommand (or the
    /// Kubernetes Docker VM requirement) instead of a generic Docker-only hint.
    private static func featureReason(
        _ context: CommandContext,
        _ feature: RuntimeFeature
    ) -> UnavailableReason? {
        if context.busy { return .busy }
        if !context.capabilities.supports(feature, on: context.runtime) {
            return .unsupported(
                context.capabilities.unavailableReason(for: feature, on: context.runtime)
                    ?? feature.fallbackReason
            )
        }
        return nil
    }

    private static func featureContainer(
        _ context: CommandContext,
        _ feature: RuntimeFeature
    ) -> CommandAvailability {
        if let reason = featureReason(context, feature) { return .unavailable(reason) }
        return anyContainerReason(context).map(CommandAvailability.unavailable) ?? .available
    }

    private static func featureNetwork(
        _ context: CommandContext,
        _ feature: RuntimeFeature
    ) -> CommandAvailability {
        if let reason = featureReason(context, feature) { return .unavailable(reason) }
        guard let subject = context.subject else { return .unavailable(.noSelection) }
        if subject.resource != .networks { return .unavailable(.notANetwork) }
        return .available
    }

    // MARK: Runtime

    private static let runtime: [CommandDescriptor] = [
        CommandDescriptor(
            id: .refresh,
            title: "Refresh",
            subtitle: "Reload the current list from the runtime",
            keywords: ["reload", "update", "list", "invalidate"],
            category: .runtime,
            shortcut: CommandShortcut(key: "r", modifiers: .command),
            symbol: "arrow.clockwise",
            impact: .none,
            surfaces: [.menu, .toolbar, .palette, .library],
            availability: idle,
            action: { _, _ in .reload }
        ),
        CommandDescriptor(
            id: .storage,
            title: "Storage Usage",
            subtitle: "Show how much space containers, images and volumes use",
            keywords: ["disk", "space", "size"],
            category: .runtime,
            shortcut: CommandShortcut(key: "d", modifiers: [.command, .shift]),
            symbol: "internaldrive",
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: idle,
            action: { _, _ in .storage }
        ),
        CommandDescriptor(
            id: .startRuntime,
            title: "Start Runtime",
            subtitle: "Boot the selected container runtime",
            keywords: ["boot", "start", "runtime"],
            category: .runtime,
            shortcut: nil,
            symbol: "power",
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.hasSnapshot { return .unavailable(.alreadyActive) }
                return .available
            },
            action: { _, _ in .startRuntime }
        ),
        CommandDescriptor(
            id: .stopRuntime,
            title: "Stop Runtime…",
            subtitle: "Stop the runtime and interrupt its workloads",
            keywords: ["shutdown", "stop", "runtime"],
            category: .runtime,
            shortcut: nil,
            symbol: "poweroff",
            impact: .destructive,
            surfaces: [.menu, .palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if !context.hasSnapshot { return .unavailable(.runtimeNotRunning) }
                return .available
            },
            action: { _, _ in .confirmStopRuntime }
        ),
        CommandDescriptor(
            id: .resourceUsage,
            title: "Running Container Usage",
            subtitle: "Show live resource usage for running containers",
            keywords: ["stats", "cpu", "memory", "usage"],
            category: .runtime,
            shortcut: nil,
            symbol: "gauge.with.dots.needle.67percent",
            impact: .none,
            surfaces: [.menu, .toolbar, .palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.page != .containers { return .unavailable(.notAContainer) }
                if !context.hasSnapshot { return .unavailable(.noSnapshot) }
                return .available
            },
            action: { _, _ in .resourceUsage }
        ),
        CommandDescriptor(
            id: .checkForUpdates,
            title: "Check for Updates…",
            subtitle: "Look for a newer Kiln release",
            keywords: ["update", "version", "release"],
            category: .updates,
            shortcut: CommandShortcut(key: "u", modifiers: [.command, .shift]),
            symbol: "arrow.triangle.2.circlepath",
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: { context in
                if context.checkingForUpdates { return .unavailable(.checkingForUpdates) }
                if context.busy { return .unavailable(.busy) }
                return .available
            },
            action: { _, _ in .checkForUpdates }
        ),
        CommandDescriptor(
            id: .openCompose,
            title: "Docker Compose…",
            // The engine runs Compose on both runtimes (apple_compose for
            // Apple Container, the Docker VM otherwise), matching the
            // toolbar; only Kubernetes and Machines pages have no Compose.
            subtitle: "Run a Compose project in the selected runtime",
            keywords: ["compose", "docker", "yaml", "project"],
            category: .runtime,
            shortcut: nil,
            symbol: "square.stack.3d.up",
            impact: .none,
            surfaces: [.menu, .toolbar, .palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.page.isKubernetes || context.page == .machines {
                    return .unavailable(.unsupported(
                        "Compose projects run containers, not Kubernetes resources or machines."))
                }
                if !context.hasSnapshot { return .unavailable(.noSnapshot) }
                return .available
            },
            action: { _, _ in .openCompose }
        ),
        CommandDescriptor(
            id: .registryLogin,
            title: "Registry Login…",
            subtitle: "Store registry credentials in the selected runtime",
            keywords: ["registry", "login", "docker", "auth", "pull", "push"],
            category: .runtime,
            shortcut: nil,
            symbol: "key",
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: idle,
            action: { _, _ in .openRegistryLogin }
        ),
        CommandDescriptor(
            id: .registryLogout,
            title: "Registry Logout…",
            subtitle: "Remove stored credentials for a registry",
            keywords: ["registry", "logout", "sign out", "auth"],
            category: .runtime,
            shortcut: nil,
            symbol: "key.slash",
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: idle,
            action: { _, _ in .openRegistryLogout }
        ),
        CommandDescriptor(
            id: .useAppleRuntime,
            title: "Use Apple Container",
            subtitle: "Switch to the native Apple container runtime",
            keywords: ["apple", "runtime", "native", "switch"],
            category: .runtime,
            shortcut: nil,
            symbol: "apple.logo",
            impact: .none,
            surfaces: [.palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.runtime == .apple { return .unavailable(.alreadyActive) }
                return .available
            },
            action: { _, _ in .setRuntime(.apple) }
        ),
        CommandDescriptor(
            id: .useDockerRuntime,
            title: "Use Kiln Docker VM",
            subtitle: "Switch to the Kiln-managed Docker Linux VM",
            keywords: ["docker", "runtime", "vm", "linux", "switch"],
            category: .runtime,
            shortcut: nil,
            symbol: "shippingbox",
            impact: .none,
            surfaces: [.palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.runtime == .docker { return .unavailable(.alreadyActive) }
                return .available
            },
            action: { _, _ in .setRuntime(.docker) }
        ),
    ]

    // MARK: Navigation

    private static let pages: [CommandDescriptor] = Resource.allCases.map { page in
        CommandDescriptor(
            id: .page(page),
            title: pageTitle(page),
            subtitle: "Show \(page.rawValue)",
            keywords: [page.rawValue, "page", "go", "show"],
            category: .navigation,
            shortcut: CommandShortcut(key: pageShortcut(page), modifiers: .command),
            symbol: page.symbol,
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if page.isKubernetes,
                   let reason = featureReason(context, .kubernetes) {
                    return .unavailable(reason)
                }
                if context.page == page { return .unavailable(.alreadyActive) }
                return .available
            },
            action: { _, _ in .selectPage(page) }
        )
    }

    private static let navigation: [CommandDescriptor] = [
        CommandDescriptor(
            id: .toggleSidebar,
            title: "Show/Hide Sidebar",
            subtitle: "Toggle the workspace sidebar",
            keywords: ["sidebar", "navigation", "toggle"],
            category: .navigation,
            shortcut: CommandShortcut(key: "s", modifiers: [.command, .control]),
            symbol: "sidebar.left",
            impact: .none,
            surfaces: [.menu, .palette, .library],
            availability: { _ in .available },
            action: { _, _ in .toggleSidebar },
            alternateTitle: { $0.sidebarVisible ? "Hide Sidebar" : "Show Sidebar" }
        ),
        CommandDescriptor(
            id: .openPalette,
            title: "Command Palette…",
            subtitle: "Search every command",
            keywords: ["palette", "search", "command", "k"],
            category: .navigation,
            shortcut: CommandShortcut(key: "k", modifiers: .command),
            symbol: "command",
            impact: .none,
            surfaces: [.menu, .library],
            availability: { context in
                if context.paletteVisible { return .unavailable(.alreadyActive) }
                if context.blockingSheetPresented { return .unavailable(.sheetPresented) }
                return .available
            },
            action: { _, _ in .showPalette }
        ),
    ]

    // MARK: Selection

    private static let selection: [CommandDescriptor] = [
        CommandDescriptor(
            id: .openPrimary,
            title: "Open Console / Show Logs",
            subtitle: "Open a console for a running container or show its logs",
            keywords: ["open", "primary", "console", "logs"],
            category: .selection,
            shortcut: nil,
            symbol: "terminal",
            impact: .none,
            surfaces: [.contextMenu],
            availability: { context in
                context.subject == nil ? .unavailable(.noSelection) : .available
            },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return subject.running
                    ? .openConsole(subject.item)
                    : .openLogs(subject.item)
            }
        ),
        CommandDescriptor(
            id: .startItem,
            title: "Start",
            subtitle: "Start the selected container",
            keywords: ["start", "run", "launch"],
            category: .selection,
            shortcut: nil,
            symbol: "play",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: false) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .engine(caption: subject.item.name, arguments: ["start", subject.item.key])
            }
        ),
        CommandDescriptor(
            id: .stopItem,
            title: "Stop",
            subtitle: "Stop the selected container",
            keywords: ["stop", "halt"],
            category: .selection,
            shortcut: nil,
            symbol: "stop",
            impact: .interrupts,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: true) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .engine(caption: subject.item.name, arguments: ["stop", subject.item.key])
            }
        ),
        CommandDescriptor(
            id: .stopWithTimeout,
            title: "Stop with Timeout…",
            subtitle: "Stop the container after a chosen grace period",
            keywords: ["stop", "timeout", "grace", "shutdown"],
            category: .selection,
            shortcut: nil,
            symbol: "timer",
            impact: .interrupts,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: true) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openStopTimeoutSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .killItem,
            title: "Kill…",
            subtitle: "Send a signal to the container's main process",
            keywords: ["kill", "signal", "terminate", "force"],
            category: .selection,
            shortcut: nil,
            symbol: "xmark.octagon",
            impact: .destructive,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: true) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openKillSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .restartItem,
            title: "Restart",
            subtitle: "Restart the selected container",
            keywords: ["restart", "reload"],
            category: .selection,
            shortcut: nil,
            symbol: "arrow.clockwise.circle",
            impact: .interrupts,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: true) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .engine(caption: subject.item.name, arguments: ["restart", subject.item.key])
            }
        ),
        CommandDescriptor(
            id: .pauseItem,
            title: "Pause",
            subtitle: "Freeze all processes in the selected container",
            keywords: ["pause", "freeze", "suspend"],
            category: .selection,
            shortcut: nil,
            symbol: "pause.circle",
            impact: .interrupts,
            surfaces: [.palette, .contextMenu],
            availability: { context in
                if let reason = featureReason(context, .pause) { return .unavailable(reason) }
                guard let subject = context.subject else { return .unavailable(.noSelection) }
                if subject.resource != .containers { return .unavailable(.notAContainer) }
                if subject.paused { return .unavailable(.containerAlreadyPaused) }
                if !subject.running { return .unavailable(.containerNotRunning) }
                return .available
            },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .engine(caption: subject.item.name, arguments: ["pause", subject.item.key])
            }
        ),
        CommandDescriptor(
            id: .unpauseItem,
            title: "Unpause",
            subtitle: "Resume a paused container",
            keywords: ["unpause", "resume", "thaw"],
            category: .selection,
            shortcut: nil,
            symbol: "play.circle",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { context in
                if let reason = featureReason(context, .unpause) { return .unavailable(reason) }
                guard let subject = context.subject else { return .unavailable(.noSelection) }
                if subject.resource != .containers { return .unavailable(.notAContainer) }
                if !subject.paused { return .unavailable(.containerNotPaused) }
                return .available
            },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .engine(caption: subject.item.name, arguments: ["unpause", subject.item.key])
            }
        ),
        CommandDescriptor(
            id: .renameItem,
            title: "Rename…",
            subtitle: "Give the selected container a new name",
            keywords: ["rename", "name", "container"],
            category: .selection,
            shortcut: nil,
            symbol: "pencil",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { featureContainer($0, .rename) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openRenameSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .editLimits,
            title: "Resource Limits…",
            subtitle: "Change CPU and memory limits without recreating the container",
            keywords: ["limits", "resources", "cpu", "memory", "update"],
            category: .selection,
            shortcut: nil,
            symbol: "slider.horizontal.3",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { featureContainer($0, .updateLimits) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openLimitsSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .commitItem,
            title: "Commit to Image…",
            subtitle: "Create a new image from the container's current filesystem",
            keywords: ["commit", "image", "snapshot", "save"],
            category: .selection,
            shortcut: nil,
            symbol: "camera",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: anyContainer,
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openCommitSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .connectNetwork,
            title: "Connect Container…",
            subtitle: "Attach a container to the selected network",
            keywords: ["network", "connect", "attach"],
            category: .selection,
            shortcut: nil,
            symbol: "link.badge.plus",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { featureNetwork($0, .networkConnect) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openNetworkAttach(subject.item, true)
            }
        ),
        CommandDescriptor(
            id: .disconnectNetwork,
            title: "Disconnect Container…",
            subtitle: "Detach a container from the selected network",
            keywords: ["network", "disconnect", "detach", "remove"],
            category: .selection,
            shortcut: nil,
            symbol: "link.badge.minus",
            impact: .interrupts,
            surfaces: [.palette, .contextMenu],
            availability: { featureNetwork($0, .networkDisconnect) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openNetworkAttach(subject.item, false)
            }
        ),
        CommandDescriptor(
            id: .openShell,
            title: "Run Shell Command…",
            subtitle: "Open a console for the selected container",
            keywords: ["shell", "exec", "terminal", "command"],
            category: .selection,
            shortcut: nil,
            symbol: "terminal",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: true) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openConsole(subject.item)
            }
        ),
        CommandDescriptor(
            id: .liveStats,
            title: "Live Resource Usage…",
            subtitle: "Sample CPU and memory while the window is open",
            keywords: ["stats", "cpu", "memory", "usage", "live"],
            category: .selection,
            shortcut: nil,
            symbol: "gauge.with.dots.needle.67percent",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { container($0, running: true) },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .liveStats(subject.item)
            }
        ),
        CommandDescriptor(
            id: .showLogs,
            title: "Logs",
            subtitle: "Show recent output from the selected resource",
            keywords: ["logs", "output"],
            category: .selection,
            shortcut: nil,
            symbol: "text.alignleft",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: subject,
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openLogs(subject.item)
            }
        ),
        CommandDescriptor(
            id: .inspectItem,
            title: "Inspect",
            subtitle: "Show the raw configuration of the selected resource",
            keywords: ["inspect", "details", "json"],
            category: .selection,
            shortcut: nil,
            symbol: "doc.text.magnifyingglass",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { context in
                let base = subject(context)
                guard base == .available else { return base }
                guard context.subject?.resource.engineResourceKind != nil else {
                    return .unavailable(.notInspectable)
                }
                return .available
            },
            action: { invocation, _ in
                guard let subject = invocation.subject,
                      let kind = subject.resource.engineResourceKind else { return .none }
                return .engine(
                    caption: "Inspect",
                    arguments: ["inspect-resource", kind, subject.item.key]
                )
            }
        ),
        CommandDescriptor(
            id: .tagImage,
            title: "Tag Image…",
            subtitle: "Create another reference for the selected image",
            keywords: ["tag", "image", "reference", "alias", "registry"],
            category: .selection,
            shortcut: nil,
            symbol: "tag",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: imageSubject,
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openTagSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .pushImage,
            title: "Push Image…",
            subtitle: "Push the selected image to its registry",
            keywords: ["push", "image", "registry", "upload"],
            category: .selection,
            shortcut: nil,
            symbol: "arrow.up.circle",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: imageSubject,
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .openPushSheet(subject.item)
            }
        ),
        CommandDescriptor(
            id: .copyID,
            title: "Copy ID",
            subtitle: "Copy the runtime identifier to the clipboard",
            keywords: ["copy", "id", "identifier", "clipboard"],
            category: .selection,
            shortcut: nil,
            symbol: "doc.on.doc",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: subject,
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .copy(subject.item.key)
            }
        ),
        CommandDescriptor(
            id: .removeItem,
            title: "Remove…",
            subtitle: "Remove the selected resource after confirmation",
            keywords: ["delete", "destroy", "trash", "remove", "volume", "data"],
            category: .selection,
            shortcut: CommandShortcut(key: "\u{8}", modifiers: .command),
            symbol: "trash",
            impact: .destructive,
            surfaces: [.menu, .palette, .contextMenu, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.blockingSheetPresented { return .unavailable(.sheetPresented) }
                guard let subject = context.subject else { return .unavailable(.noSelection) }
                // Pods/services are kubectl-managed; offering Remove there
                // only ever produced an engine error behind a confirmation.
                if subject.resource.isKubernetes {
                    return .unavailable(.unsupported(
                        "Kubernetes resources are managed with kubectl; Kiln does not delete them."))
                }
                return .available
            },
            action: { invocation, _ in
                guard let subject = invocation.subject else { return .none }
                return .confirmRemoval(RemovalRequest(item: subject.item, resource: subject.resource))
            },
            alternateTitle: { context in
                guard let subject = context.subject else { return "Remove Selected…" }
                return subject.resource == .volumes
                    ? "Delete Volume and Data…"
                    : "Remove \(subject.item.name)…"
            }
        ),
    ]

    private static let batch: [CommandDescriptor] = [
        batchDescriptor(
            id: .batchStart, verb: "start", title: "Start Selected Containers",
            keywords: ["start", "run", "batch"], symbol: "play"
        ),
        batchDescriptor(
            id: .batchStop, verb: "stop", title: "Stop Selected Containers",
            keywords: ["stop", "halt", "batch"], symbol: "stop"
        ),
        batchDescriptor(
            id: .batchRestart, verb: "restart", title: "Restart Selected Containers",
            keywords: ["restart", "reload", "batch"], symbol: "arrow.clockwise"
        ),
        batchDescriptor(
            id: .batchDelete, verb: "delete", title: "Remove Selected Containers…",
            keywords: ["remove", "delete", "batch"], symbol: "trash",
            impact: .destructive
        ),
    ]

    private static func batchDescriptor(
        id: CommandID,
        verb: String,
        title: String,
        keywords: [String],
        symbol: String,
        impact: CommandImpact = .none
    ) -> CommandDescriptor {
        CommandDescriptor(
            id: id,
            title: title,
            subtitle: "Apply \(verb) to the selected containers",
            keywords: keywords,
            category: .selection,
            shortcut: nil,
            symbol: symbol,
            impact: impact,
            surfaces: [.palette],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                guard context.page == .containers,
                      context.selectedContainerCount > 1
                else { return .unavailable(.noSelection) }
                // When the running/paused split is known, gate on the same
                // uniform state the batch runner enforces instead of
                // offering the action and failing after the fact. Unknown
                // counts (nil) keep the count-only gate.
                if let running = context.selectedRunningCount,
                   let paused = context.selectedPausedCount {
                    let count = context.selectedContainerCount
                    switch verb {
                    case "start":
                        if paused > 0 { return .unavailable(.containerPaused) }
                        if running == count { return .unavailable(.containerAlreadyRunning) }
                        if running > 0 { return .unavailable(.mixedSelection) }
                    case "stop", "restart":
                        if running == 0 { return .unavailable(.containerNotRunning) }
                        if running < count { return .unavailable(.mixedSelection) }
                    default:
                        break
                    }
                }
                return .available
            },
            action: { _, _ in .batchAction(verb) }
        )
    }

    // MARK: Creation

    private static let creation: [CommandDescriptor] = [
        CommandDescriptor(
            id: .newItem,
            title: "New…",
            subtitle: "Create a container, network or volume",
            keywords: ["new", "create", "add", "run"],
            category: .creation,
            shortcut: CommandShortcut(key: "n", modifiers: .command),
            symbol: "plus",
            impact: .none,
            surfaces: [.menu, .toolbar, .palette, .library],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                if context.blockingSheetPresented { return .unavailable(.sheetPresented) }
                if context.page.isKubernetes {
                    return .unavailable(.unsupported(
                        "Kubernetes resources are created with kubectl."))
                }
                if !context.hasSnapshot { return .unavailable(.noSnapshot) }
                return .available
            },
            action: { _, _ in .newItem }
        ),
        CommandDescriptor(
            id: .runImage,
            title: "Run Image…",
            subtitle: "Start a container from the selected image",
            keywords: ["run", "image", "container", "create"],
            category: .creation,
            shortcut: nil,
            symbol: "shippingbox",
            impact: .none,
            surfaces: [.palette, .contextMenu],
            availability: { context in
                if context.busy { return .unavailable(.busy) }
                guard context.subject != nil else { return .unavailable(.noSelection) }
                if context.page != .images { return .unavailable(.notAnImage) }
                return .available
            },
            action: { invocation, context in
                guard let item = invocation.subject?.item else { return .none }
                return .openRunSheet(reference: context.runtime == .apple ? item.name : item.key)
            }
        ),
        CommandDescriptor(
            id: .createNetwork,
            title: "New Network…",
            subtitle: "Create a named network",
            keywords: ["network", "create", "new"],
            category: .creation,
            shortcut: nil,
            symbol: "network",
            impact: .none,
            surfaces: [.palette, .library],
            availability: idle,
            action: { _, _ in .openCreateSheet(.networks) }
        ),
        CommandDescriptor(
            id: .createVolume,
            title: "New Volume…",
            subtitle: "Create a named volume",
            keywords: ["volume", "create", "new", "storage"],
            category: .creation,
            shortcut: nil,
            symbol: "externaldrive",
            impact: .none,
            surfaces: [.palette, .library],
            availability: idle,
            action: { _, _ in .openCreateSheet(.volumes) }
        ),
    ]

    /// Ports are per-row, so they cannot be static entries.
    private static func portCommands(for subject: CommandSubject?) -> [CommandDescriptor] {
        (subject?.ports ?? []).map { link in
            CommandDescriptor(
                id: .openPort(link.port),
                title: "Open localhost:\(link.port)",
                subtitle: "Open the published port in the default browser",
                keywords: ["port", "browser", "localhost", "\(link.port)"],
                category: .selection,
                shortcut: nil,
                symbol: "safari",
                impact: .none,
                surfaces: [.palette, .contextMenu],
                availability: { context in
                    context.subject?.running == true
                        ? .available
                        : .unavailable(.containerNotRunning)
                },
                action: { invocation, _ in
                    guard let url = invocation.subject?.ports
                        .first(where: { $0.port == link.port })?.url else { return .none }
                    return .open(url)
                }
            )
        }
    }

    private static func pageTitle(_ page: Resource) -> String {
        switch page {
        case .containers: "Containers"
        case .images: "Images"
        case .volumes: "Volumes"
        case .networks: "Networks"
        case .pods: "Pods"
        case .services: "Services"
        case .machines: "Machines"
        }
    }

    private static func pageShortcut(_ page: Resource) -> Character {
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
}

