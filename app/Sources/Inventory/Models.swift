import Foundation

struct DevContainerPort: Decodable, Equatable, Sendable {
    let hostPort: UInt16?
    let containerPort: UInt16?
    let url: String?

    enum CodingKeys: String, CodingKey { case hostPort, containerPort, url }

    init(hostPort: UInt16? = nil, containerPort: UInt16? = nil, url: String? = nil) {
        self.hostPort = hostPort
        self.containerPort = containerPort
        self.url = url
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        hostPort = try container.decodeIfPresent(UInt16.self, forKey: .hostPort)
        containerPort = try container.decodeIfPresent(UInt16.self, forKey: .containerPort)
        url = try container.decodeIfPresent(String.self, forKey: .url)
    }
}

/// One mount in a devcontainer plan. `kind` is `bind` or `volume` as reported
/// by the engine; the sheet renders it verbatim instead of guessing.
struct DevContainerMount: Decodable, Equatable, Sendable {
    let source: String
    let kind: String?
    let target: String
    let readOnly: Bool?

    enum CodingKeys: String, CodingKey { case source, kind, target, readOnly }

    init(source: String = "", kind: String? = nil, target: String = "", readOnly: Bool? = nil) {
        self.source = source
        self.kind = kind
        self.target = target
        self.readOnly = readOnly
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        source = try container.decodeIfPresent(String.self, forKey: .source) ?? ""
        kind = try container.decodeIfPresent(String.self, forKey: .kind)
        target = try container.decodeIfPresent(String.self, forKey: .target) ?? ""
        readOnly = try container.decodeIfPresent(Bool.self, forKey: .readOnly)
    }
}

/// One devcontainer feature in a plan. `local` is true for a workspace
/// folder feature and false for a remote OCI reference; it (like
/// `options`, whose values arrive stringified from the engine) stays
/// optional so an older engine that does not send features — or sends a
/// feature without one of these fields — keeps decoding.
struct DevContainerFeature: Decodable, Equatable, Sendable {
    let id: String
    let local: Bool?
    let options: [String: String]?

    enum CodingKeys: String, CodingKey { case id, local, options }

    init(id: String = "", local: Bool? = nil, options: [String: String]? = nil) {
        self.id = id
        self.local = local
        self.options = options
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        id = try container.decodeIfPresent(String.self, forKey: .id) ?? ""
        local = try container.decodeIfPresent(Bool.self, forKey: .local)
        options = try container.decodeIfPresent([String: String].self, forKey: .options)
    }
}

struct Item: Decodable, Identifiable, Sendable {
    let key, name, source, state, detail: String
    /// Set by engines that know which Compose project a container belongs to.
    /// Optional so older engines keep decoding.
    let project: String?
    let limits: String?
    let localPorts: [UInt16]?
    /// Storage rows from `disk json` reuse this model. They have no
    /// source/state/detail, so those decode to empty strings above, and these
    /// fields stay nil for ordinary container, image, volume and network rows.
    let total: UInt64?
    let active: UInt64?
    let size: UInt64?
    let reclaimable: UInt64?
    let sizeText: String?
    let reclaimableText: String?
    /// Nested detail for a machine row. Optional so catalog rows, ordinary
    /// container rows and older engines keep decoding.
    let machine: MachineInfo?
    /// Nested Kubernetes metadata for pod, service, forward and status rows.
    /// Optional so every non-Kubernetes row and older engine keeps decoding.
    let k8s: K8sMeta?
    /// Flat devcontainer plan fields. The engine's `devcontainer config|up|down`
    /// reply carries one item with `provider`/`container`/`image`/`config`/
    /// `workspace`/`workspaceFolder`/`ports`/`mounts`/`warnings` instead of
    /// inventory fields, so these stay nil for ordinary rows and the decoder
    /// falls back to `container` for `key`/`name` on those rows only.
    let devcontainerProvider: String?
    let devcontainerContainer: String?
    let devcontainerImage: String?
    let devcontainerBuilt: Bool?
    let devcontainerConfig: String?
    let devcontainerWorkspace: String?
    let devcontainerWorkspaceFolder: String?
    let devcontainerUser: String?
    let devcontainerPorts: [DevContainerPort]?
    let devcontainerMounts: [DevContainerMount]?
    let devcontainerPostCreateCommandCount: Int?
    let devcontainerFeatures: [DevContainerFeature]?
    let devcontainerWarnings: [String]?
    /// Stable identity computed once per decoded row. Joining the fields on
    /// every access allocated a fresh String each time SwiftUI asked for it.
    /// `id` is derived, not part of the JSON contract.
    let id: String

    enum CodingKeys: String, CodingKey {
        case key, name, source, state, detail, project, limits, localPorts
        case total, active, size, reclaimable, sizeText, reclaimableText, machine, k8s
        case devcontainerProvider = "provider"
        case devcontainerContainer = "container"
        case devcontainerImage = "image"
        case devcontainerBuilt = "built"
        case devcontainerConfig = "config"
        case devcontainerWorkspace = "workspace"
        case devcontainerWorkspaceFolder = "workspaceFolder"
        case devcontainerUser = "user"
        case devcontainerPorts = "ports"
        case devcontainerMounts = "mounts"
        case devcontainerPostCreateCommandCount = "postCreateCommands"
        case devcontainerFeatures = "features"
        case devcontainerWarnings = "warnings"
    }

    init(key: String, name: String, source: String = "", state: String = "",
         detail: String = "", project: String? = nil, limits: String? = nil,
         localPorts: [UInt16]? = nil,
         total: UInt64? = nil, active: UInt64? = nil, size: UInt64? = nil,
         reclaimable: UInt64? = nil, sizeText: String? = nil,
         reclaimableText: String? = nil, machine: MachineInfo? = nil,
         k8s: K8sMeta? = nil,
         devcontainerProvider: String? = nil, devcontainerContainer: String? = nil,
         devcontainerImage: String? = nil, devcontainerBuilt: Bool? = nil,
         devcontainerConfig: String? = nil, devcontainerWorkspace: String? = nil,
         devcontainerWorkspaceFolder: String? = nil, devcontainerUser: String? = nil,
         devcontainerPorts: [DevContainerPort]? = nil,
         devcontainerMounts: [DevContainerMount]? = nil,
         devcontainerPostCreateCommandCount: Int? = nil,
         devcontainerFeatures: [DevContainerFeature]? = nil,
         devcontainerWarnings: [String]? = nil) {
        self.key = key
        self.name = name
        self.source = source
        self.state = state
        self.detail = detail
        self.project = project
        self.limits = limits
        self.localPorts = localPorts
        self.total = total
        self.active = active
        self.size = size
        self.reclaimable = reclaimable
        self.sizeText = sizeText
        self.reclaimableText = reclaimableText
        self.machine = machine
        self.k8s = k8s
        self.devcontainerProvider = devcontainerProvider
        self.devcontainerContainer = devcontainerContainer
        self.devcontainerImage = devcontainerImage
        self.devcontainerBuilt = devcontainerBuilt
        self.devcontainerConfig = devcontainerConfig
        self.devcontainerWorkspace = devcontainerWorkspace
        self.devcontainerWorkspaceFolder = devcontainerWorkspaceFolder
        self.devcontainerUser = devcontainerUser
        self.devcontainerPorts = devcontainerPorts
        self.devcontainerMounts = devcontainerMounts
        self.devcontainerPostCreateCommandCount = devcontainerPostCreateCommandCount
        self.devcontainerFeatures = devcontainerFeatures
        self.devcontainerWarnings = devcontainerWarnings
        // Interpolation appends into one buffer; the array literal plus
        // `joined` allocated an array and a second string per row.
        self.id = "\(key):\(name):\(source)"
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let devcontainerContainer = try container.decodeIfPresent(
            String.self, forKey: .devcontainerContainer)
        // Devcontainer plan items have no inventory `key` and their display
        // `name` may be null; fall back to the container name the engine
        // always sends. Ordinary rows keep requiring nothing new.
        let key = try container.decodeIfPresent(String.self, forKey: .key)
            ?? devcontainerContainer ?? ""
        let name = try container.decodeIfPresent(String.self, forKey: .name)
            ?? devcontainerContainer ?? ""
        self.init(
            key: key,
            name: name,
            source: try container.decodeIfPresent(String.self, forKey: .source) ?? "",
            state: try container.decodeIfPresent(String.self, forKey: .state) ?? "",
            detail: try container.decodeIfPresent(String.self, forKey: .detail) ?? "",
            project: try container.decodeIfPresent(String.self, forKey: .project),
            limits: try container.decodeIfPresent(String.self, forKey: .limits),
            localPorts: try container.decodeIfPresent([UInt16].self, forKey: .localPorts),
            total: try container.decodeIfPresent(UInt64.self, forKey: .total),
            active: try container.decodeIfPresent(UInt64.self, forKey: .active),
            size: try container.decodeIfPresent(UInt64.self, forKey: .size),
            reclaimable: try container.decodeIfPresent(UInt64.self, forKey: .reclaimable),
            sizeText: try container.decodeIfPresent(String.self, forKey: .sizeText),
            reclaimableText: try container.decodeIfPresent(String.self, forKey: .reclaimableText),
            machine: try container.decodeIfPresent(MachineInfo.self, forKey: .machine),
            k8s: try container.decodeIfPresent(K8sMeta.self, forKey: .k8s),
            devcontainerProvider: try container.decodeIfPresent(
                String.self, forKey: .devcontainerProvider),
            devcontainerContainer: devcontainerContainer,
            devcontainerImage: try container.decodeIfPresent(
                String.self, forKey: .devcontainerImage),
            devcontainerBuilt: try container.decodeIfPresent(
                Bool.self, forKey: .devcontainerBuilt),
            devcontainerConfig: try container.decodeIfPresent(
                String.self, forKey: .devcontainerConfig),
            devcontainerWorkspace: try container.decodeIfPresent(
                String.self, forKey: .devcontainerWorkspace),
            devcontainerWorkspaceFolder: try container.decodeIfPresent(
                String.self, forKey: .devcontainerWorkspaceFolder),
            devcontainerUser: try container.decodeIfPresent(
                String.self, forKey: .devcontainerUser),
            devcontainerPorts: try container.decodeIfPresent(
                [DevContainerPort].self, forKey: .devcontainerPorts),
            devcontainerMounts: try container.decodeIfPresent(
                [DevContainerMount].self, forKey: .devcontainerMounts),
            devcontainerPostCreateCommandCount: try container.decodeIfPresent(
                Int.self, forKey: .devcontainerPostCreateCommandCount),
            devcontainerFeatures: try container.decodeIfPresent(
                [DevContainerFeature].self, forKey: .devcontainerFeatures),
            devcontainerWarnings: try container.decodeIfPresent(
                [String].self, forKey: .devcontainerWarnings)
        )
    }
}

/// The nested `k8s` object the Kubernetes engine actions attach to an item.
/// Every field is optional: status, pod, service and forward rows each fill a
/// different subset, and a missing value stays nil instead of being guessed.
struct K8sMeta: Decodable, Equatable, Sendable {
    let kind: String?
    let context: String?
    let namespace: String?
    /// Normalized lowercase token (`running`, `stopped`, `pending`, …). The UI
    /// maps this to severity and never parses the display `state` text.
    let phase: String?
    let ready: String?
    let restarts: UInt32?
    let node: String?
    let age: String?
    let ageSeconds: UInt64?
    let image: String?
    let ports: [String]?
    let clusterIP: String?
    let selector: String?
    let related: [String]?
    let localPort: UInt16?
    let remotePort: UInt16?
    let target: String?
    let healthy: Bool?
    let warn: String?
    /// Status rows: the API tunnel and kubeconfig exist, the k3s version, and
    /// whether the unit is enabled at guest boot (it must stay disabled).
    let tunnel: Bool?
    let kubeconfig: Bool?
    let version: String?
    let boot: Bool?
}

/// The nested `machine` object of an inventory or catalog item. Every field is
/// optional because the same shape carries inventory fields (SSH, disk, state
/// resources) and catalog fields (tier, download size, backend list). A missing
/// value stays nil instead of being guessed.
struct MachineInfo: Decodable, Equatable, Sendable {
    let backend: String?
    let distro: String?
    let version: String?
    let arch: String?
    let cpus: Int?
    let memoryMiB: Int?
    let diskVirtualGiB: Double?
    let diskUsedGiB: Double?
    let sshUser: String?
    let sshHost: String?
    let sshPort: Int?
    let sshAvailable: Bool?
    let shellAvailable: Bool?
    let isolated: Bool?
    let homeMount: String?
    let createdAt: String?
    let configPath: String?
    let usbPassthrough: String?
    let serialPassthrough: String?
    // Catalog-only fields; nil on an inventory row.
    let tier: Int?
    let backends: [String]?
    let downloadMiB: Int?
    let isDefault: Bool?

    enum CodingKeys: String, CodingKey {
        case backend, distro, version, arch, cpus, memoryMiB
        case diskVirtualGiB, diskUsedGiB, sshUser, sshHost, sshPort
        case sshAvailable, shellAvailable, isolated, homeMount, createdAt
        case configPath, tier, backends, downloadMiB
        case isDefault = "default"
        case usbPassthrough, serialPassthrough
    }
}

/// Lets a cancelled Swift task terminate the engine process, even if the
/// cancellation lands before the process has finished starting.
