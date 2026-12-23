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
    static let removing = PendingAction(label: "Removing…", running: nil)

    static let pulling = PendingAction(label: "Pulling…", running: nil)

    /// The overlay for a lifecycle verb, or nil for read-only work.
    static func forAction(_ verb: String) -> PendingAction? {
        switch verb {
        case "start": .starting
        case "stop": .stopping
        case "restart": .restarting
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
        self.running = pending?.running
            ?? (item.state.caseInsensitiveCompare("running") == .orderedSame)
        self.pendingLabel = pending?.label
    }

    /// Same predicate as the old in-body filter: any of the five fields matches.
    func matches(_ query: String) -> Bool {
        searchFields.contains { $0.localizedCaseInsensitiveContains(query) }
    }
}

extension Row: Equatable {
    /// Compares only what the table renders or searches. `Item` is not
    /// Equatable and carries fields no view reads, so it is compared through
    /// the derived values instead.
    static func == (lhs: Row, rhs: Row) -> Bool {
        lhs.id == rhs.id
            && lhs.running == rhs.running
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

