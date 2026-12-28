import Foundation
enum WorkspaceField: Hashable { case name, image, project, command }

/// A transient, optimistic overlay for one row while its engine call runs.
/// It is display-only: nothing here is written back to the inventory, and the
/// next refreshed snapshot replaces it.
struct PendingAction: Equatable {
    let label: String
    /// The state the row should show immediately, or nil to keep the last
    /// known running state (removal).
    let running: Bool?

    static let starting = PendingAction(label: "Starting…", running: true)
    static let stopping = PendingAction(label: "Stopping…", running: false)
    static let restarting = PendingAction(label: "Restarting…", running: true)
    static let pausing = PendingAction(label: "Pausing…", running: false)
    static let unpausing = PendingAction(label: "Unpausing…", running: true)
    static let removing = PendingAction(label: "Removing…", running: nil)

    static let pulling = PendingAction(label: "Pulling…", running: nil)

    /// The overlay for a lifecycle verb, or nil for read-only work.
    static func forAction(_ verb: String) -> PendingAction? {
        switch verb {
        case "start": .starting
        case "stop": .stopping
        case "restart": .restarting
        case "pause": .pausing
        case "unpause": .unpausing
        case "delete": .removing
        default: nil
        }
    }

    /// Compose verbs reuse the same overlay vocabulary. `ps` and `config` are
    /// read-only and never change a row.
    static func forComposeAction(_ verb: String) -> PendingAction? {
        switch verb {
        case "up": .starting
        case "stop": .stopping
        case "down": .removing
        case "pull": .pulling
        default: nil
        }
    }
}

/// One table row with everything the view needs already computed. The values are
/// derived once per (snapshot, query, sort) rebuild instead of on every body pass.
struct Row: Identifiable {
    let item: Item
    let id: String
    let searchFields: [String]
    let portLinks: [PortLink]
    let running: Bool
    /// Docker freezes a container in the `paused` state; it is neither running
    /// nor stopped, so pause/unpause availability is tracked separately.
    let paused: Bool
    /// Non-nil while an optimistic action is in flight; shown instead of the
    /// last known state until the refreshed inventory reconciles.
    let pendingLabel: String?

    var name: String { item.name }
    var source: String { item.source }
    var detail: String { item.detail }
    var state: String { pendingLabel ?? item.state }
    var limits: String? { item.limits }
    var isPending: Bool { pendingLabel != nil }

    init(_ item: Item, pending: PendingAction? = nil) {
        self.item = item
        self.id = item.id
        var fields = [item.name, item.source, item.key, item.detail, item.state, item.project ?? ""]
        // Machine rows carry their distro, backend and SSH endpoint in the
        // nested object; include them so search matches what the table shows.
        if let machine = item.machine {
            fields.append(contentsOf: [
                machine.distro ?? "", machine.version ?? "", machine.backend ?? "",
                machine.sshUser ?? "", machine.sshHost ?? "",
                machine.sshPort.map { String($0) } ?? "",
            ])
        }
        // Kubernetes rows carry namespace, node, image, selector and ports in
        // the nested object; include them so search matches the table detail.
        if let k8s = item.k8s {
            fields.append(contentsOf: [
                k8s.kind ?? "", k8s.namespace ?? "", k8s.phase ?? "", k8s.node ?? "",
                k8s.image ?? "", k8s.clusterIP ?? "", k8s.selector ?? "",
                k8s.target ?? "", (k8s.ports ?? []).joined(separator: " "),
            ])
        }
        self.searchFields = fields
        self.portLinks = (item.localPorts ?? []).compactMap { port in
            URL(string: "http://127.0.0.1:\(port)").map { PortLink(port: port, url: $0) }
        }
        self.paused = item.state.caseInsensitiveCompare("paused") == .orderedSame
        self.running = pending?.running
            ?? (item.state.caseInsensitiveCompare("running") == .orderedSame)
        self.pendingLabel = pending?.label
    }

    /// Same predicate as the old in-body filter: any of the five fields matches.
    func matches(_ query: String) -> Bool {
        RowMatcher(query).matches(self)
    }
}

/// Prepared search term for table filtering. `localizedCaseInsensitiveContains`
/// is ICU-backed and dominates filtering a few thousand rows on every
/// keystroke. When the term and a field are plain ASCII (and the locale has no
/// special ASCII casing rules), a folded byte scan gives the same result. Any
/// non-ASCII input falls back to Foundation so locale-sensitive collation stays
/// exact. Build one matcher per query, not per row.
struct RowMatcher {
    let query: String
    private let ascii: [UInt8]?

    init(_ query: String) {
        self.query = query
        if query.utf8.allSatisfy({ $0 < 0x80 }) && RowMatcher.asciiFoldingIsPlain {
            self.ascii = query.utf8.map { byte in
                (byte >= 0x41 && byte <= 0x5A) ? byte &+ 32 : byte
            }
        } else {
            self.ascii = nil
        }
    }

    /// Turkish and Azeri treat ASCII I/i as different letters when casing, so
    /// only those locales take the byte fast path.
    private static let asciiFoldingIsPlain: Bool = {
        let code = Locale.current.language.languageCode?.identifier ?? ""
        return code != "tr" && code != "az"
    }()

    func matches(_ row: Row) -> Bool {
        for field in row.searchFields where matches(field) { return true }
        return false
    }

    func matches(_ field: String) -> Bool {
        guard let needle = ascii else {
            return field.localizedCaseInsensitiveContains(query)
        }
        if needle.isEmpty { return false }
        var needsFoundation = false
        let found: Bool? = field.utf8.withContiguousStorageIfAvailable { haystack -> Bool in
            let count = haystack.count
            // A non-ASCII scalar can case-fold or compare specially in
            // Foundation; hand that field back to the exact implementation.
            for byte in haystack where byte >= 0x80 {
                needsFoundation = true
                return false
            }
            if count < needle.count { return false }
            var start = 0
            let limit = count - needle.count
            while start <= limit {
                var offset = 0
                while offset < needle.count {
                    var byte = haystack[start + offset]
                    if byte >= 0x41 && byte <= 0x5A { byte = byte &+ 32 }
                    if byte != needle[offset] { break }
                    offset += 1
                }
                if offset == needle.count { return true }
                start += 1
            }
            return false
        }
        if needsFoundation { return field.localizedCaseInsensitiveContains(query) }
        if let found { return found }
        return field.localizedCaseInsensitiveContains(query)
    }
}

extension Row: Equatable {
    /// Compares only what the table renders or searches. `Item` is not
    /// Equatable and carries fields no view reads, so it is compared through
    /// the derived values instead.
    static func == (lhs: Row, rhs: Row) -> Bool {
        lhs.id == rhs.id
            && lhs.running == rhs.running
            && lhs.paused == rhs.paused
            && lhs.pendingLabel == rhs.pendingLabel
            && lhs.portLinks == rhs.portLinks
            && lhs.searchFields == rhs.searchFields
            && lhs.item.limits == rhs.item.limits
    }
}

struct PortLink: Identifiable, Equatable {
    let port: UInt16
    let url: URL
    var id: UInt16 { port }
}

struct RemovalRequest: Identifiable {
    let id = UUID()
    let item: Item
    let resource: Resource

    var kind: String {
        switch resource {
        case .containers: "container"
        case .images: "image"
        case .networks: "network"
        case .volumes: "volume"
        case .pods: "pod"
        case .services: "service"
        case .machines: "machine"
        }
    }

    var actionTitle: String {
        resource == .volumes ? "Delete Volume and Data" : "Remove"
    }

    var message: String {
        switch resource {
        case .containers:
            "This deletes the container \(item.name). Data in its volumes is kept."
        case .images:
            "This deletes the image \(item.name). Containers using it must be removed first."
        case .networks:
            "This deletes the network \(item.name). Attached containers may lose connectivity."
        case .volumes:
            "This permanently deletes the volume \(item.name) and all data stored in it. This cannot be undone."
        case .pods, .services:
            "Kubernetes resources are managed with kubectl; Kiln does not delete them."
        case .machines:
            "This permanently deletes the machine \(item.name) and its disk. This cannot be undone."
        }
    }
}

