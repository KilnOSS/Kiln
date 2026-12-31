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

        enum Join { case pending, immediate(Reply) }

        func join(_ id: UInt64, _ continuation: CheckedContinuation<Reply, Never>) -> Join {
            state.withLock { state in
                if let result = state.result { return .immediate(result) }
                // Check under the same lock as leave so cancellation before
                // registration cannot strand a fetch without a waiter.
                if state.abandoned || Task.isCancelled {
                    if state.waiters.isEmpty { state.abandoned = true }
                    return .immediate(Reply(error: Reply.cancelledMessage))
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
            cached[key]?.stamp = nextStamp()
            counters.cacheHits += 1
            return hit.reply
        }
        // Expired: drop it now instead of keeping its rows alive until this key
        // happens to be requested again.
        cached[key] = nil

        if let flight = flights[key], flight.isJoinable {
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
                case .immediate(let reply): continuation.resume(returning: reply)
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
        guard let data = try? Data(contentsOf: url),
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
struct DomainHost: Equatable, Sendable {
    static let base = "kiln.local"

    let label: String
    let port: UInt16?

    static func parse(_ raw: String) -> DomainHost? {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.utf8.count <= 253,
              trimmed.utf8.allSatisfy({ $0 < 0x80 })
        else { return nil }
        let lowered = trimmed.lowercased()
        guard !lowered.contains(where: { " \t\r\n@/\\[]%".contains($0) }) else { return nil }

        var name = lowered
        var port: UInt16?
        if let colon = name.lastIndex(of: ":") {
            let text = name[name.index(after: colon)...]
            guard !text.isEmpty, text.allSatisfy(\.isNumber),
                  let value = UInt16(text), value > 0
            else { return nil }
            port = value
            name = String(name[..<colon])
            // A second colon means an IPv6 literal or a malformed authority.
            guard !name.contains(":") else { return nil }
        }
        if name.hasSuffix(".") { name.removeLast() }

        let suffix = "." + base
        guard name.hasSuffix(suffix) else { return nil }
        let label = String(name.dropLast(suffix.count))
        guard !label.isEmpty, label.utf8.count <= 63,
              label.first != ".", label.last != ".",
              label.allSatisfy({
                  $0.isLowercase || $0.isNumber || $0 == "-" || $0 == "_" || $0 == "."
              })
        else { return nil }
        return DomainHost(label: label, port: port)
    }
}

/// Pure DNS wire codec for Kiln's loopback responder.
///
/// Kept in this file because the inventory test binary compiles only
/// Inventory.swift and InventoryTests.swift. It performs no I/O: the caller
/// hands it a bounded packet and decides whether to send the reply. Every read
/// is bounds-checked, compression pointers must point backwards, and the
/// answer is capped, so malformed input is a clean drop instead of a crash.
struct DNSMessage: Equatable, Sendable {
    static let maxPacket = 4096
    static let base = "kiln.local"

    struct Question: Equatable, Sendable {
        /// Lowercase presentation form without the trailing dot.
        let name: String
        /// Labels exactly as received (case preserved), without the root label.
        let labels: [[UInt8]]
        let type: UInt16
        let qclass: UInt16
        /// False for non-ASCII bytes, empty labels or other non-hostname text.
        let validName: Bool

        var isApex: Bool { name == DNSMessage.base }

        var isUnderBase: Bool {
            name == DNSMessage.base || name.hasSuffix("." + DNSMessage.base)
        }
    }

    enum Answer: Equatable, Sendable {
        case address      // A 127.0.0.1
        case noData       // NOERROR, no answer
        case notFound     // NXDOMAIN
        case refused      // REFUSED
        case notImplemented
    }

    let id: UInt16
    let flags: UInt16
    let question: Question
    let hasOPT: Bool
    let ednsVersion: UInt8

    init?(bytes: [UInt8]) {
        guard bytes.count >= 12, bytes.count <= Self.maxPacket else { return nil }
        func u16(_ offset: Int) -> UInt16? {
            guard offset >= 0, offset + 1 < bytes.count else { return nil }
            return UInt16(bytes[offset]) << 8 | UInt16(bytes[offset + 1])
        }
        guard let id = u16(0), let flags = u16(2),
              let qdcount = u16(4), let ancount = u16(6),
              let nscount = u16(8), let arcount = u16(10)
        else { return nil }
        // Queries only: not a response, not truncated, opcode QUERY, exactly
        // one question and the obsolete Z bit clear.
        guard flags & 0x8000 == 0, flags & 0x0200 == 0,
              flags & 0x0040 == 0, (flags >> 11) & 0xF == 0,
              qdcount == 1
        else { return nil }

        var offset = 12
        guard let (labels, afterName) = Self.readName(bytes, at: offset) else { return nil }
        offset = afterName
        guard let type = u16(offset), let qclass = u16(offset + 2) else { return nil }
        offset += 4

        var hasOPT = false
        var ednsVersion: UInt8 = 0
        let records = Int(ancount) + Int(nscount) + Int(arcount)
        // A query needs no records; anything beyond a small bound is malformed.
        guard records <= 16 else { return nil }
        for _ in 0..<records {
            guard let (_, next) = Self.readName(bytes, at: offset) else { return nil }
            offset = next
            guard offset + 10 <= bytes.count else { return nil }
            let rtype = UInt16(bytes[offset]) << 8 | UInt16(bytes[offset + 1])
            let ttl = UInt32(bytes[offset + 4]) << 24
                | UInt32(bytes[offset + 5]) << 16
                | UInt32(bytes[offset + 6]) << 8
                | UInt32(bytes[offset + 7])
            let rdlength = Int(bytes[offset + 8]) << 8 | Int(bytes[offset + 9])
            offset += 10
            guard offset + rdlength <= bytes.count else { return nil }
            if rtype == 41 {
                guard !hasOPT else { return nil }
                hasOPT = true
                ednsVersion = UInt8((ttl >> 16) & 0xFF)
            }
            offset += rdlength
        }

        let name = labels.map { String(decoding: $0, as: UTF8.self).lowercased() }
            .joined(separator: ".")
        let validName = !labels.isEmpty && labels.allSatisfy { label in
            !label.isEmpty && label.allSatisfy { byte in
                (byte >= 0x30 && byte <= 0x39)      // 0-9
                    || (byte >= 0x41 && byte <= 0x5A) // A-Z
                    || (byte >= 0x61 && byte <= 0x7A) // a-z
                    || byte == 0x2D                    // -
                    || byte == 0x5F                    // _
            }
        }
        self.id = id
        self.flags = flags
        self.question = Question(
            name: name, labels: labels, type: type, qclass: qclass, validName: validName
        )
        self.hasOPT = hasOPT
        self.ednsVersion = ednsVersion
    }

    /// Reads one possibly-compressed name. Pointers must point strictly
    /// backwards, stay inside the packet, and take at most 16 jumps.
    private static func readName(_ bytes: [UInt8], at start: Int)
        -> ([[UInt8]], Int)? {
        var labels: [[UInt8]] = []
        var offset = start
        var next: Int?
        var jumps = 0
        var total = 0
        while true {
            guard offset >= 0, offset < bytes.count else { return nil }
            let length = Int(bytes[offset])
            if length == 0 {
                return (labels, next ?? offset + 1)
            }
            if length & 0xC0 == 0xC0 {
                guard offset + 1 < bytes.count else { return nil }
                let pointer = (length & 0x3F) << 8 | Int(bytes[offset + 1])
                guard pointer < offset, pointer < bytes.count, jumps < 16 else { return nil }
                if next == nil { next = offset + 2 }
                offset = pointer
                jumps += 1
                continue
            }
            guard length & 0xC0 == 0, length <= 63,
                  offset + 1 + length <= bytes.count
            else { return nil }
            total += length + 1
            guard total <= 255, labels.count < 128 else { return nil }
            labels.append(Array(bytes[(offset + 1)..<(offset + 1 + length)]))
            offset += 1 + length
        }
    }

    /// The allowlist decision. Matching is exact and case-insensitive; the
    /// suffix test is on a label boundary, so `evilkiln.local` is refused.
    static func answer(for question: Question, known: Set<String>,
                       serveIndex: Bool = true) -> Answer {
        guard question.qclass == 1 else { return .refused }
        if question.type == 251 || question.type == 252 { return .refused } // IXFR/AXFR
        guard question.validName else {
            return question.name.hasSuffix("." + base) ? .notFound : .refused
        }
        guard question.isUnderBase else { return .refused }
        let knownName = question.isApex || known.contains(question.name)
        switch question.type {
        case 1: // A
            if question.isApex { return serveIndex ? .address : .notFound }
            return known.contains(question.name) ? .address : .notFound
        case 28: // AAAA: always NODATA so clients fall back to A, never ::1
            return .noData
        default:
            return knownName ? .noData : .notFound
        }
    }

    /// Encodes a reply that echoes the id, RD/CD and the question exactly.
    /// Returns an empty array when the reply would exceed the packet cap.
    func response(_ answer: Answer) -> [UInt8] {
        let badVersion = hasOPT && ednsVersion > 0
        let effective: Answer = badVersion ? .noData : answer
        let authoritative = !badVersion && (effective == .noData || effective == .notFound)
        let rcode: UInt16
        if badVersion {
            rcode = 0
        } else {
            switch effective {
            case .address, .noData: rcode = 0
            case .notFound: rcode = 3
            case .refused: rcode = 5
            case .notImplemented: rcode = 4
            }
        }

        var out: [UInt8] = []
        out.reserveCapacity(256)
        func u16(_ value: UInt16) {
            out.append(UInt8(value >> 8))
            out.append(UInt8(value & 0xFF))
        }
        func u32(_ value: UInt32) {
            out.append(UInt8((value >> 24) & 0xFF))
            out.append(UInt8((value >> 16) & 0xFF))
            out.append(UInt8((value >> 8) & 0xFF))
            out.append(UInt8(value & 0xFF))
        }
        func name(_ labels: [[UInt8]]) {
            for label in labels {
                out.append(UInt8(label.count))
                out.append(contentsOf: label)
            }
            out.append(0)
        }

        var responseFlags: UInt16 = 0x8000 | (flags & 0x0100) | (flags & 0x0010)
        if authoritative { responseFlags |= 0x0400 }
        responseFlags |= rcode

        u16(id)
        u16(responseFlags)
        u16(1) // QDCOUNT
        u16(effective == .address && !badVersion ? 1 : 0)
        u16(authoritative ? 1 : 0)
        u16(hasOPT ? 1 : 0)
        name(question.labels)
        u16(question.type)
        u16(question.qclass)

        if effective == .address && !badVersion {
            u16(0xC00C) // the question name at offset 12
            u16(1)      // A
            u16(1)      // IN
            u32(1)      // TTL
            u16(4)
            out.append(contentsOf: [127, 0, 0, 1])
        }
        if authoritative {
            let baseLabels = Self.base.split(separator: ".").map { Array($0.utf8) }
            name(baseLabels) // SOA owner
            u16(6)           // SOA
            u16(1)
            u32(1)
            let rdataStart = out.count
            u16(0) // placeholder for RDLENGTH
            name(baseLabels) // MNAME
            name([Array("hostmaster".utf8)] + baseLabels) // RNAME
            u32(1)    // serial
            u32(3600) // refresh
            u32(600)  // retry
            u32(86400) // expire
            u32(1)    // minimum, the negative-cache TTL
            let rdataLength = UInt16(out.count - rdataStart - 2)
            out[rdataStart] = UInt8(rdataLength >> 8)
            out[rdataStart + 1] = UInt8(rdataLength & 0xFF)
        }
        if hasOPT {
            out.append(0) // root name
            u16(41)
            u16(1232)
            u32(badVersion ? (1 << 24) : 0)
            u16(0)
        }
        return out.count <= Self.maxPacket ? out : []
    }
}

/// One forwarded port in a devcontainer plan. Field names match the engine's
/// `ports` objects; all are optional at decode time so one malformed entry
/// cannot sink the whole reply.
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
    /// Flat devcontainer plan fields. The engine's `devcontainer config|up`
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
private final class ProcessGate: @unchecked Sendable {
    private let lock = NSLock()
    private var cancelled = false
    private var process: Process?
    private var stopReading: (@Sendable () -> Void)?
    private var escalation: Task<Void, Never>?

    func register(_ process: Process) {
        lock.lock()
        self.process = process
        let cancelled = self.cancelled
        lock.unlock()
        if cancelled { terminate(process) }
    }

    /// Registers the pipe reader's stop hook so cancellation can unblock the
    /// read even when a descendant still holds the write end.
    func register(stopReading: @escaping @Sendable () -> Void) {
        lock.lock()
        self.stopReading = stopReading
        let cancelled = self.cancelled
        lock.unlock()
        if cancelled { stopReading() }
    }

    func cancel() {
        lock.lock()
        cancelled = true
        let process = self.process
        let stop = stopReading
        stopReading = nil
        lock.unlock()
        // Unblock the read first, then terminate the child.
        stop?()
        if let process { terminate(process) }
    }

    private func terminate(_ process: Process) {
        // Ask politely, then escalate: a child that ignores SIGTERM must not
        // keep the request alive. There is a PID-reuse window between the
        // `isRunning` check and `kill`; it is bounded by the short grace period.
        process.terminate()
        let pid = process.processIdentifier
        let escalation = Task.detached(priority: .userInitiated) {
            try? await Task.sleep(for: .seconds(2))
            if process.isRunning { kill(pid, SIGKILL) }
        }
        lock.lock()
        self.escalation?.cancel()
        self.escalation = escalation
        lock.unlock()
    }
}

/// Bridges a pipe's readability callback to an AsyncStream. Cancellation can
/// finish the stream instead of leaving `readDataToEndOfFile` blocked forever
/// on a descendant that inherited the write end.
private final class PipeReader: @unchecked Sendable {
    private let lock = NSLock()
    private let handle: FileHandle
    private let stream: AsyncStream<Data>
    private var continuation: AsyncStream<Data>.Continuation?
    private var finished = false

    init(_ handle: FileHandle) {
        self.handle = handle
        let (stream, continuation) = AsyncStream<Data>.makeStream(
            bufferingPolicy: .unbounded)
        self.stream = stream
        self.continuation = continuation
        handle.readabilityHandler = { [weak self] handle in
            self?.receive(handle.availableData, from: handle)
        }
    }

    func chunks() -> AsyncStream<Data> { stream }

    private func receive(_ data: Data, from handle: FileHandle) {
        lock.lock()
        if finished {
            lock.unlock()
            return
        }
        let continuation = self.continuation
        if data.isEmpty {
            finished = true
            self.continuation = nil
        }
        lock.unlock()
        if data.isEmpty {
            handle.readabilityHandler = nil
            continuation?.finish()
        } else {
            continuation?.yield(data)
        }
    }

    /// Idempotent: finishes the stream and clears the handler.
    func stop() {
        lock.lock()
        if finished {
            lock.unlock()
            return
        }
        finished = true
        let continuation = self.continuation
        self.continuation = nil
        lock.unlock()
        handle.readabilityHandler = nil
        continuation?.finish()
    }
}

/// A feature that one provider exposes and another may not. Raw values match
/// the engine's `capabilities` reply so the UI never has to parse prose.
enum RuntimeFeature: String, CaseIterable, Hashable, Sendable {
    case kubernetes
    case pause
    case unpause
    case rename
    case updateLimits
    case networkConnect
    case networkDisconnect
    case checkpoints

    /// Wording used when an older engine does not send a capabilities reply
    /// or omits this feature. It still names the missing `container` command.
    var fallbackReason: String {
        switch self {
        case .kubernetes:
            "Kubernetes (k3s) runs only in the Kiln Docker VM; Apple Container has no Kubernetes cluster runtime."
        case .pause:
            "Apple Container has no `container pause` command. Use the Kiln Docker VM."
        case .unpause:
            "Apple Container has no `container unpause` command. Use the Kiln Docker VM."
        case .rename:
            "Apple Container has no `container rename` command. Use the Kiln Docker VM."
        case .updateLimits:
            "Apple Container has no `container update` command for live CPU and memory limit changes. Use the Kiln Docker VM."
        case .networkConnect:
            "Apple Container has no `container network connect` command; networks can only be chosen when a container is created. Use the Kiln Docker VM."
        case .networkDisconnect:
            "Apple Container has no `container network disconnect` command; networks can only be chosen when a container is created. Use the Kiln Docker VM."
        case .checkpoints:
            "Apple Container has no `container checkpoint` commands and does not support CRIU checkpoint/restore. Use the Kiln Docker VM."
        }
    }
}

struct FeatureCapability: Codable, Equatable, Sendable {
    let available: Bool
    let reason: String?
}

/// Engine-provided feature availability for the selected runtime. Docker
/// supports every listed feature; Apple reports false with the missing CLI
/// subcommand and installed CLI version so actions can be explained up front.
struct RuntimeCapabilities: Codable, Equatable, Sendable {
    let runtime: String
    let cliVersion: String?
    let features: [String: FeatureCapability]

    static let unknown = RuntimeCapabilities(runtime: "", cliVersion: nil, features: [:])

    func supports(_ feature: RuntimeFeature, on runtime: Runtime) -> Bool {
        if runtime == .docker { return true }
        return features[feature.rawValue]?.available ?? false
    }

    func unavailableReason(for feature: RuntimeFeature, on runtime: Runtime) -> String? {
        if runtime == .docker { return nil }
        if let capability = features[feature.rawValue] {
            if capability.available { return nil }
            if let reason = capability.reason, !reason.isEmpty { return reason }
        }
        return feature.fallbackReason
    }
}

struct Reply: Decodable, Sendable {
    var items: [Item]?
    var output: String?
    var error: String?
    var capabilities: RuntimeCapabilities?

    static let cancelledMessage = "Cancelled."
    static let timeoutPrefix = "The request timed out"

    /// Short budget for listings and other read-only calls.
    static let listingTimeout: Duration = .seconds(30)
    /// Longer budget for boot, pull, compose and other slow mutations. The
    /// engine has its own 600 s ceiling, so this matches it instead of cutting
    /// legitimate work short.
    static let actionTimeout: Duration = .seconds(600)
    /// Upper bound on retained engine text. The engine already caps a normal
    /// response; this keeps a malformed or future response from pinning an
    /// unbounded string in the cache and the UI.
    static let outputLimit = 512 * 1024

    enum CodingKeys: String, CodingKey { case items, output, error, capabilities }

    init(items: [Item]? = nil, output: String? = nil, error: String? = nil,
         capabilities: RuntimeCapabilities? = nil) {
        self.items = items
        self.output = output
        self.error = error
        self.capabilities = capabilities
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        items = try container.decodeIfPresent([Item].self, forKey: .items)
        let text = try container.decodeIfPresent(String.self, forKey: .output)
        // Keep the tail: the end of logs and exec output is the useful part.
        output = text.map { Self.tail($0, limit: Self.outputLimit) }
        error = try container.decodeIfPresent(String.self, forKey: .error)
        capabilities = try container.decodeIfPresent(RuntimeCapabilities.self, forKey: .capabilities)
    }

    /// Keeps at most `limit` UTF-8 bytes from the end of `text`. Counting
    /// `Character`s and then taking a `suffix` walked the string twice and
    /// counted grapheme clusters; this scans the bytes once and never starts
    /// inside a multi-byte scalar, so the result is valid without lossy
    /// replacement.
    private static func tail(_ text: String, limit: Int) -> String {
        let utf8 = text.utf8
        guard utf8.count > limit else { return text }
        var start = utf8.index(utf8.endIndex, offsetBy: -limit)
        // Skip UTF-8 continuation bytes (0b10xxxxxx) so the slice begins at a
        // scalar boundary.
        while start < utf8.endIndex, utf8[start] & 0xC0 == 0x80 {
            start = utf8.index(after: start)
        }
        return String(decoding: utf8[start...], as: UTF8.self)
    }

    /// Timeouts are reported as ordinary errors, so the inventory can only
    /// tell them apart by the message the timeout race produces.
    var isTimeout: Bool { error?.hasPrefix(Self.timeoutPrefix) ?? false }

    static func request(_ runtime: Runtime, _ arguments: [String],
                        timeout: Duration = listingTimeout,
                        input: Data? = nil) async -> Reply {
        await request(provider: runtime.rawValue, arguments, timeout: timeout, input: input)
    }

    /// The same request with an explicit provider token. Machines are their own
    /// backend (`machine`), independent of the container runtime picker.
    /// `input` is written to the engine's stdin and closed; registry passwords
    /// use it so secrets never appear in argv.
    static func request(provider: String, _ arguments: [String],
                        timeout: Duration = listingTimeout,
                        input: Data? = nil) async -> Reply {
        let gate = ProcessGate()
        return await withTimeout(timeout) {
            await run(provider, arguments, input: input, gate: gate)
        }
    }

    private static func run(_ provider: String, _ arguments: [String],
                            input: Data?, gate: ProcessGate) async -> Reply {
        let process = Process()
        process.executableURL = Bundle.main.executableURL!.deletingLastPathComponent().appendingPathComponent("kiln-engine")
        process.arguments = [provider] + arguments
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
        process.environment = env
        let inputPipe: Pipe? = input.map { _ in Pipe() }
        if let inputPipe {
            process.standardInput = inputPipe
        } else {
            process.standardInput = FileHandle.nullDevice
        }
        return await withTaskCancellationHandler {
            await Task.detached(priority: .userInitiated) {
                let pipe = Pipe()
                process.standardOutput = pipe
                let reader = PipeReader(pipe.fileHandleForReading)
                gate.register(stopReading: { reader.stop() })
                do {
                    try process.run()
                    gate.register(process)
                    if let input, let inputPipe {
                        try? inputPipe.fileHandleForWriting.write(contentsOf: input)
                        try? inputPipe.fileHandleForWriting.close()
                    }
                    // Read through the observer instead of a blocking
                    // `readDataToEndOfFile`, so a cancelled request can stop
                    // waiting even if a grandchild keeps stdout open.
                    var data = Data()
                    for await chunk in reader.chunks() {
                        data.append(chunk)
                    }
                    process.waitUntilExit()
                    return try JSONDecoder().decode(Reply.self, from: data)
                } catch {
                    reader.stop()
                    return Reply(error: error.localizedDescription)
                }
            }.value
        } onCancel: {
            gate.cancel()
        }
    }

    /// Races `operation` against a sleep and cancels the loser.
    ///
    /// This is a cooperative deadline, not a hard one: `withTaskGroup` always
    /// awaits all of its children before returning (structured concurrency),
    /// so the race can only return promptly when `operation` reacts to
    /// cancellation. Engine requests do: `ProcessGate` terminates the child
    /// (with SIGKILL escalation) and the observable pipe read stops. A caller
    /// that cannot observe cancellation would need an unstructured task plus a
    /// one-shot continuation instead, which trades structure for a hard bound.
    static func withTimeout(_ timeout: Duration,
                            operation: @escaping @Sendable () async -> Reply) async -> Reply {
        await withTaskGroup(of: Reply.self) { group in
            group.addTask { await operation() }
            group.addTask {
                do {
                    try await Task.sleep(for: timeout)
                    return Reply(error: "\(Self.timeoutPrefix) after \(timeout).")
                } catch {
                    return Reply(error: Self.cancelledMessage)
                }
            }
            let first = await group.next() ?? Reply(error: Self.cancelledMessage)
            group.cancelAll()
            return first
        }
    }
}

