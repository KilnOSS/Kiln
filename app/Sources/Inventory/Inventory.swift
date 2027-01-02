import Darwin
import Foundation
import os

@MainActor
final class Inventory {
    /// Immutable snapshot of what the inventory has done so far. Counting is
    /// intentionally cheap: one struct copy per read, no locks or allocations.
    struct Metrics: Sendable, Equatable {
        var requests = 0
        var cacheHits = 0
        var coalescedWaits = 0
        var timeouts = 0
        var failures = 0
        /// Live cached replies. In-flight requests and expired entries are not
        /// counted, so this matches what the cache actually retains.
        var cacheSize = 0
        /// Completed entries dropped to stay under the entry cap.
        var evictions = 0
    }

    private struct Key: Hashable {
        let runtime: Runtime
        let resource: Resource
        /// Extra identity for resources that are fetched with arguments, such
        /// as the Kubernetes namespace. Empty for ordinary listings.
        let scope: String
    }

    /// A settled reply. Deliberately holds no Task and no fetch closure, so a
    /// warm entry cannot retain the work (or its captured context) that made it.
    private struct Cached {
        let reply: Reply
        let expiry: ContinuousClock.Instant
        var stamp: UInt64
    }

    /// Shared in-flight work for one key. The continuation table lives behind a
    /// lock because the synchronous cancellation handler must be able to
    /// release a waiter without hopping to the main actor first.
    private final class Flight: Sendable {
        struct State: Sendable {
            var waiters: [UInt64: CheckedContinuation<Reply, Never>] = [:]
            var result: Reply?
            var task: Task<Reply, Never>?
            var abandoned = false
        }

        private let state = OSAllocatedUnfairLock(initialState: State())

        var isJoinable: Bool { state.withLock { $0.result == nil && !$0.abandoned } }
        var isAbandoned: Bool { state.withLock { $0.abandoned } }
        var result: Reply? { state.withLock { $0.result } }

        func start(_ operation: @escaping @MainActor () async -> Reply) {
            let task = Task { @MainActor [weak self] in
                let reply = await operation()
                self?.complete(reply)
                return reply
            }
            let alreadyFinished = state.withLock { state -> Bool in
                if state.result != nil { return true }
                state.task = task
                return false
            }
            if alreadyFinished { task.cancel() }
        }

        enum Join { case pending, immediate(Reply, Task<Reply, Never>?) }

        func join(_ id: UInt64, _ continuation: CheckedContinuation<Reply, Never>) -> Join {
            state.withLock { state in
                if let result = state.result { return .immediate(result, nil) }
                // Check under the same lock as leave so cancellation before
                // registration cannot strand a fetch without a waiter.
                if state.abandoned || Task.isCancelled {
                    if state.waiters.isEmpty {
                        state.abandoned = true
                        // If this joiner is the one arriving cancelled (its
                        // leave already ran before registration), no later
                        // leave will cancel the work, so hand the task back
                        // for the caller to cancel outside the lock.
                        let task = state.task
                        state.task = nil
                        return .immediate(Reply(error: Reply.cancelledMessage), task)
                    }
                    return .immediate(Reply(error: Reply.cancelledMessage), nil)
                }
                state.waiters[id] = continuation
                return .pending
            }
        }

        /// Runs inside `onCancel`: synchronous, lock-only, no actor hop and no
        /// new task. The last waiter leaving abandons the shared work.
        func leave(_ id: UInt64) {
            let (resume, cancel) = state.withLock {
                state -> (CheckedContinuation<Reply, Never>?, Task<Reply, Never>?) in
                if let continuation = state.waiters.removeValue(forKey: id) {
                    if state.waiters.isEmpty {
                        state.abandoned = true
                        let task = state.task
                        state.task = nil
                        return (continuation, task)
                    }
                    return (continuation, nil)
                }
                return (nil, nil)
            }
            // Resume and cancel outside the lock; the cancellation handler may
            // run while the runtime holds its own locks.
            resume?.resume(returning: Reply(error: Reply.cancelledMessage))
            cancel?.cancel()
        }

        /// Releases every waiter and cancels the work, e.g. on invalidation.
        func abandon() {
            let (waiters, cancel) = state.withLock {
                state -> ([CheckedContinuation<Reply, Never>], Task<Reply, Never>?) in
                let waiters = Array(state.waiters.values)
                state.waiters.removeAll()
                let task = state.task
                state.task = nil
                state.abandoned = true
                return (waiters, task)
            }
            for waiter in waiters {
                waiter.resume(returning: Reply(error: Reply.cancelledMessage))
            }
            cancel?.cancel()
        }

        private func complete(_ reply: Reply) {
            let waiters = state.withLock {
                state -> [CheckedContinuation<Reply, Never>] in
                guard !state.abandoned, state.result == nil else { return [] }
                state.result = reply
                let waiters = Array(state.waiters.values)
                state.waiters.removeAll()
                // Drop the completed task so it (and its closure) can go away
                // while the reply stays cached.
                state.task = nil
                return waiters
            }
            for waiter in waiters { waiter.resume(returning: reply) }
        }
    }

    private var cached: [Key: Cached] = [:]
    private var flights: [Key: Flight] = [:]
    private var counters = Metrics()
    /// Monotonic waiter identity. A counter avoids allocating a UUID on every
    /// coalesced or initial request; ids only need to be unique within the
    /// inventory's lifetime.
    private var waiterID: UInt64 = 0
    private let lifetime: Duration
    /// Upper bound on retained keys. Two runtimes across seven resources is
    /// fourteen entries, plus a Kubernetes scope, so a full page tour never
    /// evicts a warm entry; tests use a smaller value.
    private let capacity: Int
    private var tick: UInt64 = 0
    private static let signposter = OSSignposter(
        subsystem: "dev.kiln.Kiln",
        category: "Inventory"
    )
    /// Inventory changes slowly between explicit actions, so a short-lived
    /// cache only costs engine round trips when moving between pages. Every
    /// deliberate refresh, runtime switch or mutation calls `invalidate`
    /// first, so this lifetime never hides a change the user asked for.
    nonisolated static let defaultLifetime: Duration = .seconds(45)
    init(lifetime: Duration = Inventory.defaultLifetime, capacity: Int = 32) {
        self.lifetime = lifetime
        self.capacity = max(1, capacity)
    }

    /// A copy of the counters, safe to hand to the UI or another task.
    var metrics: Metrics {
        var snapshot = counters
        let now = ContinuousClock.now
        snapshot.cacheSize = cached.values.lazy.filter { $0.expiry > now }.count
        return snapshot
    }

    func invalidate(_ runtime: Runtime) {
        for key in cached.keys.filter({ $0.runtime == runtime }) {
            cached[key] = nil
        }
        for key in flights.keys.filter({ $0.runtime == runtime }) {
            let flight = flights.removeValue(forKey: key)
            flight?.abandon()
        }
    }

    /// Invalidates one resource for every provider. The machine inventory is
    /// shared by both runtimes, so a machine action must not leave the other
    /// runtime's cached copy behind.
    func invalidate(_ resource: Resource) {
        for key in cached.keys.filter({ $0.resource == resource }) {
            cached[key] = nil
        }
        for key in flights.keys.filter({ $0.resource == resource }) {
            let flight = flights.removeValue(forKey: key)
            flight?.abandon()
        }
    }

    func load(_ runtime: Runtime, _ resource: Resource, scope: String = "",
              fetch: @escaping @MainActor () async -> Reply) async -> Reply {
        if Task.isCancelled { return Reply(error: Reply.cancelledMessage) }
        let key = Key(runtime: runtime, resource: resource, scope: scope)
        let now = ContinuousClock.now
        sweep(expiredBefore: now)
        if let hit = cached[key], hit.expiry > now {
            // Cancellation can land after the entry check above; do not
            // count or refresh a hit the caller has already given up on.
            if Task.isCancelled { return Reply(error: Reply.cancelledMessage) }
            cached[key]?.stamp = nextStamp()
            counters.cacheHits += 1
            return hit.reply
        }
        // Expired: drop it now instead of keeping its rows alive until this key
        // happens to be requested again.
        cached[key] = nil

        // A flight that has finished but whose waiters have not settled it
        // yet is joinable too: joining lets settle publish and cache the
        // result exactly once, instead of starting a duplicate fetch and
        // dropping the finished reply (and its metrics) on the floor.
        if let flight = flights[key], flight.isJoinable || flight.result != nil {
            // Somebody else is already fetching this key; share its work.
            counters.coalescedWaits += 1
            let reply = await wait(flight)
            let settled = settle(key, flight, reply)
            return Task.isCancelled ? Reply(error: Reply.cancelledMessage) : settled
        }

        counters.requests += 1
        let flight = Flight()
        flights[key] = flight
        let interval = Self.signposter.beginInterval(
            "Inventory Fetch",
            id: .exclusive,
            "runtime: \(runtime.rawValue), resource: \(resource.rawValue)"
        )
        flight.start {
            defer { Self.signposter.endInterval("Inventory Fetch", interval) }
            guard !Task.isCancelled, !flight.isAbandoned else {
                return Reply(error: Reply.cancelledMessage)
            }
            return await fetch()
        }
        let reply = await wait(flight)
        let settled = settle(key, flight, reply)
        return Task.isCancelled ? Reply(error: Reply.cancelledMessage) : settled
    }

    private func wait(_ flight: Flight) async -> Reply {
        waiterID &+= 1
        let id = waiterID
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                switch flight.join(id, continuation) {
                case .pending: break
                case .immediate(let reply, let task):
                    task?.cancel()
                    continuation.resume(returning: reply)
                }
            }
        } onCancel: {
            flight.leave(id)
        }
    }

    /// Publishes a finished flight exactly once. Capacity is enforced here,
    /// after settlement, so a cache filled by in-flight work cannot stay over
    /// its bound until the next insert.
    @discardableResult
    private func settle(_ key: Key, _ flight: Flight, _ reply: Reply) -> Reply {
        guard flights[key] === flight else { return reply }
        if let finished = flight.result {
            flights[key] = nil
            if finished.items != nil, lifetime > .zero {
                cached[key] = Cached(reply: finished, expiry: .now + lifetime,
                                     stamp: nextStamp())
                enforceCapacity()
            }
            record(finished)
            return finished
        }
        if flight.isAbandoned { flights[key] = nil }
        return reply
    }

    private func nextStamp() -> UInt64 {
        tick &+= 1
        return tick
    }

    /// Drops cached entries whose lifetime has elapsed.
    private func sweep(expiredBefore now: ContinuousClock.Instant) {
        var expired: [Key] = []
        for (key, entry) in cached {
            if entry.expiry <= now { expired.append(key) }
        }
        for key in expired { cached[key] = nil }
    }

    /// Drops expired entries first (they must not count against the cap), then
    /// the least recently used cached entry until the cache fits.
    private func enforceCapacity() {
        sweep(expiredBefore: .now)
        while cached.count > capacity {
            var victim: Key?
            var oldest = UInt64.max
            for (candidate, entry) in cached where entry.stamp < oldest {
                oldest = entry.stamp
                victim = candidate
            }
            guard let victim else { break }
            cached[victim] = nil
            counters.evictions += 1
        }
    }

    private func record(_ result: Reply) {
        if result.isTimeout {
            counters.timeouts += 1
            counters.failures += 1
        } else if let error = result.error, error != Reply.cancelledMessage {
            counters.failures += 1
        }
    }
}

enum Runtime: String, CaseIterable, Identifiable {
    case apple, docker
    var id: Self { self }
    var title: String { self == .apple ? "Apple Container" : "Kiln Docker VM" }
}

/// A compact reading of the last inventory reply. It is derived only from text
/// the engine already returned, so showing it never probes the runtime, polls,
/// or wakes the VM.
enum ProviderStatus: Equatable {
    case checking
    case connected
    /// The engine explicitly reported that the Docker VM is not running.
    case vmStopped
    /// SSH (the transport into the VM) could not connect or authenticate.
    case sshRefused
    case failed

    var title: String {
        switch self {
        case .checking: "Checking…"
        case .connected: "Connected"
        case .vmStopped: "VM stopped"
        case .sshRefused: "SSH refused"
        case .failed: "Unavailable"
        }
    }

    init(runtime: Runtime, reply: Reply?) {
        guard let reply else { self = .checking; return }
        if reply.items != nil { self = .connected; return }
        let error = (reply.error ?? "").lowercased()
        guard !error.isEmpty, runtime == .docker else { self = .failed; return }
        // "Start the Docker VM first" and QMP failures are the engine saying
        // the VM itself is down. Everything else that mentions SSH is a
        // transport failure (refused port, host key, or credentials); a
        // stopped VM and a stopped sshd both surface as "Connection refused",
        // so only the explicit VM wording can separate them.
        if error.contains("start the docker vm") || error.contains("qmp is unavailable")
            || error.contains("vm is not running") {
            self = .vmStopped
        } else if error.contains("ssh") || error.contains("connection refused")
            || error.contains("permission denied") || error.contains("host key")
            || error.contains("authentication") || error.contains("connection closed") {
            self = .sshRefused
        } else {
            self = .failed
        }
    }
}

enum Resource: String, CaseIterable, Identifiable {
    case containers, images, volumes, networks, pods, services, machines
    var id: Self { self }
    var isKubernetes: Bool { self == .pods || self == .services }
    var symbol: String {
        switch self {
        case .containers: "shippingbox"
        case .images: "square.3.layers.3d"
        case .volumes: "externaldrive"
        case .networks: "network"
        case .pods: "cube.box"
        case .services: "point.3.connected.trianglepath.dotted"
        case .machines: "desktopcomputer"
        }
    }
    var source: String {
        switch self {
        case .containers: "Image"
        case .images: "Platform / Tag"
        case .volumes: "Format / Driver"
        case .networks: "Driver"
        case .pods: "Image"
        case .services: "Type / Address"
        case .machines: "Distro / State"
        }
    }
}

/// A Compose project remembered between launches. The file path identifies the
/// YAML and the name is Compose's own project identity (`-p`), so the same file
/// can be remembered under more than one name and one name can point at another
/// file. Only paths and names are stored; never environment values or logs.
struct ComposeProject: Codable, Identifiable, Hashable, Sendable {
    let file: String
    let name: String
    var addedAt: Date

    init(file: String, name: String, addedAt: Date = .now) {
        self.file = file
        self.name = name
        self.addedAt = addedAt
    }

    /// One entry per (name, file) pair, stable across launches.
    var id: String { name + "\u{0}" + file }
    var fileName: String { URL(fileURLWithPath: file).lastPathComponent }

    private enum CodingKeys: String, CodingKey { case file, name, addedAt }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        file = try container.decode(String.self, forKey: .file)
        name = try container.decode(String.self, forKey: .name)
        // Older files may omit the timestamp; order is still the array order.
        addedAt = try container.decodeIfPresent(Date.self, forKey: .addedAt) ?? .distantPast
    }

    /// Only inspect the selected directory. Never search parents or launch a workload.
    static func resolve(_ url: URL) -> URL? {
        guard url.isFileURL else { return nil }
        let manager = FileManager.default
        func isYAML(_ file: URL) -> Bool {
            ["yaml", "yml"].contains(file.pathExtension.lowercased())
                && (try? file.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) == true
                && manager.isReadableFile(atPath: file.path)
        }
        if (try? url.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) == true {
            return ["compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"]
                .map { url.appendingPathComponent($0) }.first(where: isYAML)
        }
        return isYAML(url) ? url : nil
    }

    /// A Compose-legal project name proposed from the directory that holds the
    /// file. It is only a suggestion; the user can edit it before running.
    static func suggestedName(forFile file: String) -> String {
        let directory = URL(fileURLWithPath: file).deletingLastPathComponent().lastPathComponent
        var name = directory.lowercased()
        name = name.replacingOccurrences(of: "[^a-z0-9_-]+", with: "-", options: .regularExpression)
        name = name.trimmingCharacters(in: CharacterSet(charactersIn: "-_"))
        if name.isEmpty { name = "compose" }
        if let first = name.first, !(first.isLowercase || first.isNumber) {
            name = "p-" + name
        }
        return String(name.prefix(63))
    }
}

/// Durable list of recent Compose projects under Application Support. Written
/// atomically with owner-only permissions, and bounded so a long history never
/// grows without limit.
enum ComposeProjectStore {
    static let limit = 50

    static var defaultURL: URL {
        let support = FileManager.default.urls(
            for: .applicationSupportDirectory, in: .userDomainMask
        ).first ?? FileManager.default.homeDirectoryForCurrentUser
            .appending(path: "Library/Application Support")
        return support.appending(path: "Kiln", directoryHint: .isDirectory)
            .appending(path: "compose-projects.json")
    }

    static func load(from url: URL = defaultURL) -> [ComposeProject] {
        // `save` writes at most `limit` short entries, so a vastly larger
        // file is not one this store produced; refuse to read it whole.
        let size = (try? url.resourceValues(forKeys: [.fileSizeKey]))?.fileSize ?? 0
        guard size <= 16 * 1024 * 1024,
              let data = try? Data(contentsOf: url),
              let projects = try? JSONDecoder().decode([ComposeProject].self, from: data)
        else { return [] }
        return Array(projects.prefix(limit))
    }

    static func save(_ projects: [ComposeProject], to url: URL = defaultURL) throws {
        let directory = url.deletingLastPathComponent()
        try FileManager.default.createDirectory(
            at: directory, withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        try? FileManager.default.setAttributes(
            [.posixPermissions: 0o700], ofItemAtPath: directory.path
        )
        let data = try JSONEncoder().encode(Array(projects.prefix(limit)))
        try data.write(to: url, options: .atomic)
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o600], ofItemAtPath: url.path
        )
    }

    /// Most recent first, one entry per (name, file), bounded.
    static func adding(_ project: ComposeProject, to projects: [ComposeProject]) -> [ComposeProject] {
        var result = projects.filter { $0.id != project.id }
        result.insert(project, at: 0)
        return Array(result.prefix(limit))
    }

    static func removing(_ id: ComposeProject.ID, from projects: [ComposeProject]) -> [ComposeProject] {
        projects.filter { $0.id != id }
    }
}

/// Parsed `Host` value for the loopback Kiln domain proxy.
///
/// Kept in this file because the inventory test binary compiles only
/// Inventory.swift and InventoryTests.swift. Parsing is deliberately strict:
/// lowercase ASCII, exactly one optional numeric port, and a name that ends in
/// `.kiln.local`. Anything else returns nil, so a forged Host can never select
/// an upstream.
