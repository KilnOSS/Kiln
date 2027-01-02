import SwiftUI

// MARK: - Identity

/// Stable identity for every user-visible command. Associated values model
/// per-row commands such as opening a published port.
enum CommandID: Hashable {
    // Runtime
    case refresh, storage, startRuntime, stopRuntime, resourceUsage
    case checkForUpdates, openCompose, registryLogin, registryLogout
    case useAppleRuntime, useDockerRuntime
    // Navigation
    case page(Resource), toggleSidebar, openPalette
    // Selection
    case openPrimary, startItem, stopWithTimeout, stopItem, restartItem, killItem, openShell
    case pauseItem, unpauseItem, renameItem, editLimits, commitItem
    case connectNetwork, disconnectNetwork
    case liveStats, showLogs, inspectItem, tagImage, pushImage, copyID, removeItem
    case batchStart, batchStop, batchRestart, batchDelete
    case openPort(UInt16)
    // Creation
    case newItem, runImage, createNetwork, createVolume
}

// MARK: - Context

/// The row a surface is acting on. Built from the already-computed `Row`, so
/// the registry never re-derives running state or port links.
struct CommandSubject {
    let item: Item
    let resource: Resource
    let running: Bool
    let paused: Bool
    let ports: [PortLink]

    init(_ item: Item, resource: Resource, running: Bool, paused: Bool, ports: [PortLink]) {
        self.item = item
        self.resource = resource
        self.running = running
        self.paused = paused
        self.ports = ports
    }

    init(row: Row, resource: Resource) {
        self.init(
            row.item,
            resource: resource,
            running: row.running,
            paused: row.paused,
            ports: row.portLinks
        )
    }
}

/// A pure snapshot of the workspace state that availability depends on.
struct CommandContext {
    let runtime: Runtime
    let page: Resource
    let busy: Bool
    let checkingForUpdates: Bool
    let hasSnapshot: Bool
    let sidebarVisible: Bool
    let subject: CommandSubject?
    let selectedContainerCount: Int
    let blockingSheetPresented: Bool
    let paletteVisible: Bool
    let capabilities: RuntimeCapabilities
    /// Running/paused split of the multi-container selection, used to give
    /// batch commands an accurate reason before they are attempted. Optional
    /// (nil = unknown) so contexts built without selection detail — older
    /// call sites and tests — keep the count-only batch gate, with the
    /// uniform-state check still enforced when the action runs.
    var selectedRunningCount: Int? = nil
    var selectedPausedCount: Int? = nil

    func focusing(_ subject: CommandSubject?) -> CommandContext {
        CommandContext(
            runtime: runtime,
            page: page,
            busy: busy,
            checkingForUpdates: checkingForUpdates,
            hasSnapshot: hasSnapshot,
            sidebarVisible: sidebarVisible,
            subject: subject,
            selectedContainerCount: selectedContainerCount,
            blockingSheetPresented: blockingSheetPresented,
            paletteVisible: paletteVisible,
            capabilities: capabilities,
            selectedRunningCount: selectedRunningCount,
            selectedPausedCount: selectedPausedCount
        )
    }

    func withSelectionCounts(running: Int?, paused: Int?) -> CommandContext {
        var copy = self
        copy.selectedRunningCount = running
        copy.selectedPausedCount = paused
        return copy
    }
}

// MARK: - Availability

enum UnavailableReason: Hashable {
    case busy
    case noSnapshot
    case noSelection
    case notAContainer
    case notAnImage
    case notANetwork
    case notInspectable
    case containerNotRunning
    case containerAlreadyRunning
    case containerPaused
    case mixedSelection
    case containerNotPaused
    case containerAlreadyPaused
    case requiresDocker
    case unsupported(String)
    case checkingForUpdates
    case noWorkspace
    case alreadyActive
    case runtimeNotRunning
    case sheetPresented

    var explanation: String {
        switch self {
        case .busy: "Another action is running."
        case .noSnapshot: "The list has not loaded yet."
        case .noSelection: "Select a row first."
        case .notAContainer: "Only containers have this action."
        case .notAnImage: "Only images have this action."
        case .notANetwork: "Only networks have this action."
        case .notInspectable: "This resource cannot be inspected."
        case .containerNotRunning: "Start the container first."
        case .containerAlreadyRunning: "The container is already running."
        case .containerPaused: "Unpause the container first."
        case .mixedSelection: "Select only containers in the same state for this batch action."
        case .containerNotPaused: "Pause the container first."
        case .containerAlreadyPaused: "The container is already paused."
        case .requiresDocker: "Switch to the Kiln Docker VM."
        case .unsupported(let reason): reason
        case .checkingForUpdates: "An update check is already running."
        case .noWorkspace: "The workspace window is not focused."
        case .alreadyActive: "Already active."
        case .runtimeNotRunning: "Start the runtime first."
        case .sheetPresented: "Finish or close the current sheet first."
        }
    }
}

enum CommandAvailability: Hashable {
    case available
    case unavailable(UnavailableReason)

    var isAvailable: Bool { self == .available }

    var explanation: String? {
        guard case .unavailable(let reason) = self else { return nil }
        return reason.explanation
    }
}

// MARK: - Shortcut

/// A testable shortcut value. `KeyboardShortcut` is a SwiftUI view type, so it
/// is only produced at the view boundary.
struct CommandShortcut: Hashable {
    let key: Character
    let modifiers: EventModifiers

    // `EventModifiers` is an OptionSet but not declared `Hashable`, so compare
    // its raw value instead of asking for a synthesized conformance.
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.key == rhs.key && lhs.modifiers.rawValue == rhs.modifiers.rawValue
    }

    func hash(into hasher: inout Hasher) {
        hasher.combine(key)
        hasher.combine(modifiers.rawValue)
    }

    var keyEquivalent: KeyEquivalent { KeyEquivalent(key) }
    var keyboardShortcut: KeyboardShortcut { .init(keyEquivalent, modifiers: modifiers) }

    /// Display form, e.g. "⌘K". Views hide this from VoiceOver and provide
    /// `spoken` instead.
    var glyphs: String {
        var text = ""
        if modifiers.contains(.control) { text += "⌃" }
        if modifiers.contains(.option) { text += "⌥" }
        if modifiers.contains(.shift) { text += "⇧" }
        if modifiers.contains(.command) { text += "⌘" }
        text += key == "\u{8}" ? "⌫" : String(key).uppercased()
        return text
    }

    /// "Command K" for VoiceOver.
    var spoken: String {
        var parts: [String] = []
        if modifiers.contains(.control) { parts.append("Control") }
        if modifiers.contains(.option) { parts.append("Option") }
        if modifiers.contains(.shift) { parts.append("Shift") }
        if modifiers.contains(.command) { parts.append("Command") }
        parts.append(key == "\u{8}" ? "Delete" : String(key).uppercased())
        return parts.joined(separator: " ")
    }
}

// MARK: - Descriptor

enum CommandImpact: Hashable {
    case none
    /// Interrupts work but keeps data: stop, restart.
    case interrupts
    /// Removes resources or data. Always confirmation-gated.
    case destructive
}

enum CommandCategory: CaseIterable, Identifiable {
    case runtime, navigation, selection, creation, updates
    var id: Self { self }

    var title: String {
        switch self {
        case .runtime: "Runtime"
        case .navigation: "Navigation"
        case .selection: "Selection"
        case .creation: "Creation"
        case .updates: "Updates"
        }
    }

    var index: Int { Self.allCases.firstIndex(of: self) ?? 0 }
}

struct CommandSurfaces: OptionSet {
    let rawValue: Int
    static let menu = CommandSurfaces(rawValue: 1 << 0)
    static let toolbar = CommandSurfaces(rawValue: 1 << 1)
    static let palette = CommandSurfaces(rawValue: 1 << 2)
    static let contextMenu = CommandSurfaces(rawValue: 1 << 3)
    static let library = CommandSurfaces(rawValue: 1 << 4)
}

struct CommandDescriptor: Identifiable {
    let id: CommandID
    let title: String
    /// Shown under the title in the palette and used as the accessibility hint.
    let subtitle: String
    let keywords: [String]
    let category: CommandCategory
    let shortcut: CommandShortcut?
    let symbol: String
    let impact: CommandImpact
    let surfaces: CommandSurfaces
    let availability: (CommandContext) -> CommandAvailability
    let action: (CommandInvocation, CommandContext) -> CommandIntent
    /// Optional context-sensitive title, e.g. "Remove…" vs
    /// "Delete Volume and Data…". Never used to change identity.
    let alternateTitle: ((CommandContext) -> String)?

    // Precomputed once at catalog construction; the palette does not normalize
    // on every keystroke.
    let normalizedTitle: String
    let normalizedSubtitle: String
    let normalizedKeywords: [String]

    init(
        id: CommandID,
        title: String,
        subtitle: String,
        keywords: [String],
        category: CommandCategory,
        shortcut: CommandShortcut?,
        symbol: String,
        impact: CommandImpact,
        surfaces: CommandSurfaces,
        availability: @escaping (CommandContext) -> CommandAvailability,
        action: @escaping (CommandInvocation, CommandContext) -> CommandIntent,
        alternateTitle: ((CommandContext) -> String)? = nil
    ) {
        self.id = id
        self.title = title
        self.subtitle = subtitle
        self.keywords = keywords
        self.category = category
        self.shortcut = shortcut
        self.symbol = symbol
        self.impact = impact
        self.surfaces = surfaces
        self.availability = availability
        self.action = action
        self.alternateTitle = alternateTitle
        self.normalizedTitle = CommandSearch.normalize(title)
        self.normalizedSubtitle = CommandSearch.normalize(subtitle)
        self.normalizedKeywords = keywords.map(CommandSearch.normalize)
    }

    func resolvedTitle(in context: CommandContext) -> String {
        alternateTitle?(context) ?? title
    }

    var menuRole: ButtonRole? { impact == .destructive ? .destructive : nil }

    func helpText(_ availability: CommandAvailability) -> String {
        if let reason = availability.explanation {
            return "\(title) unavailable. \(reason)"
        }
        guard let shortcut else { return title }
        return "\(title) (\(shortcut.glyphs))"
    }
}

// MARK: - Invocation and intent

struct CommandInvocation {
    let id: CommandID
    let subject: CommandSubject?
}

/// The pure, testable meaning of a command. `Workspace.apply` is the only
/// place that turns one into side effects.
enum CommandIntent {
    case none
    case reload
    case selectPage(Resource)
    case setRuntime(Runtime)
    case toggleSidebar
    case showPalette
    case newItem
    case openRunSheet(reference: String)
    case openCreateSheet(Resource)
    case openCompose
    case openConsole(Item)
    case openLogs(Item)
    case liveStats(Item)
    case openRenameSheet(Item)
    case openLimitsSheet(Item)
    case openCommitSheet(Item)
    case openStopTimeoutSheet(Item)
    case openKillSheet(Item)
    case openTagSheet(Item)
    case openPushSheet(Item)
    case openNetworkAttach(Item, Bool)
    case openRegistryLogin
    case openRegistryLogout
    case copy(String)
    case open(URL)
    case checkForUpdates
    case storage
    case startRuntime
    case resourceUsage
    case confirmStopRuntime
    case confirmRemoval(RemovalRequest)
    case batchAction(String)
    /// Non-destructive engine work. `arguments` are already validated.
    case engine(caption: String, arguments: [String])
}


// MARK: - Search

struct ResolvedCommand: Identifiable {
    let descriptor: CommandDescriptor
    let availability: CommandAvailability

    var id: CommandID { descriptor.id }
    var isAvailable: Bool { availability.isAvailable }
}

/// Dependency-free fuzzy matching: normalize once, score cheaply, rank
/// deterministically.
enum CommandSearch {
    static func results(
        query: String,
        descriptors: [CommandDescriptor],
        context: CommandContext
    ) -> [ResolvedCommand] {
        let tokens = normalize(query).split(separator: " ")
        let resolved = descriptors.map {
            ResolvedCommand(descriptor: $0, availability: $0.availability(context))
        }
        guard !tokens.isEmpty else {
            return resolved.sorted(by: displayOrder)
        }
        return resolved.compactMap { command -> (ResolvedCommand, Int)? in
            var total = 0
            for token in tokens {
                guard let score = bestScore(String(token), for: command.descriptor) else {
                    return nil
                }
                total += score
            }
            return (command, total)
        }
        .sorted { lhs, rhs in
            if lhs.1 != rhs.1 { return lhs.1 > rhs.1 }
            return displayOrder(lhs.0, rhs.0)
        }
        .map(\.0)
    }

    private static func bestScore(_ token: String, for descriptor: CommandDescriptor) -> Int? {
        var best: Int?
        func consider(_ candidate: String, weight: Int) {
            guard let score = subsequenceScore(token, in: candidate) else { return }
            best = max(best ?? .min, score * weight)
        }
        consider(descriptor.normalizedTitle, weight: 3)
        descriptor.normalizedKeywords.forEach { consider($0, weight: 2) }
        consider(descriptor.normalizedSubtitle, weight: 1)
        return best
    }

    /// Available results first at equal score, then category order, then title.
    private static func displayOrder(_ lhs: ResolvedCommand, _ rhs: ResolvedCommand) -> Bool {
        if lhs.isAvailable != rhs.isAvailable { return lhs.isAvailable }
        if lhs.descriptor.category != rhs.descriptor.category {
            return lhs.descriptor.category.index < rhs.descriptor.category.index
        }
        return lhs.descriptor.title.localizedCaseInsensitiveCompare(rhs.descriptor.title)
            == .orderedAscending
    }

    private static func subsequenceScore(_ needle: String, in haystack: String) -> Int? {
        guard !needle.isEmpty else { return 0 }
        var needleIndex = needle.startIndex
        var lastMatch: String.Index?
        var score = 0
        for index in haystack.indices where needleIndex < needle.endIndex {
            guard haystack[index] == needle[needleIndex] else { continue }
            var points = 10
            if index == haystack.startIndex { points += 40 }
            if let last = lastMatch {
                let gap = haystack.distance(from: last, to: index) - 1
                points += gap == 0 ? 20 : max(0, 10 - gap)
            }
            if index > haystack.startIndex {
                let previous = haystack[haystack.index(before: index)]
                if " .-:/_".contains(previous) { points += 25 }
            }
            score += points
            lastMatch = index
            needleIndex = needle.index(after: needleIndex)
        }
        return needleIndex == needle.endIndex ? score : nil
    }

    static func normalize(_ text: String) -> String {
        text.folding(options: [.caseInsensitive, .diacriticInsensitive], locale: .current)
    }
}
