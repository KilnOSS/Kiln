import Foundation
enum WorkspaceField: Hashable { case name, image, project, command }

/// One table row with everything the view needs already computed. The values are
/// derived once per (snapshot, query, sort) rebuild instead of on every body pass.
struct Row: Identifiable {
    let item: Item
    let id: String
    let searchFields: [String]
    let portLinks: [PortLink]
    let running: Bool

    var name: String { item.name }
    var source: String { item.source }
    var detail: String { item.detail }
    var state: String { item.state }
    var limits: String? { item.limits }

    init(_ item: Item) {
        self.item = item
        self.id = item.id
        self.searchFields = [item.name, item.source, item.key, item.detail, item.state]
        self.portLinks = (item.localPorts ?? []).compactMap { port in
            URL(string: "http://127.0.0.1:\(port)").map { PortLink(port: port, url: $0) }
        }
        self.running = item.state.caseInsensitiveCompare("running") == .orderedSame
    }

    /// Same predicate as the old in-body filter: any of the five fields matches.
    func matches(_ query: String) -> Bool {
        searchFields.contains { $0.localizedCaseInsensitiveContains(query) }
    }
}

struct PortLink: Identifiable {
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
        }
    }
}

