import Foundation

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
        /// Entries currently retained: in-flight plus cached replies.
        var cacheSize = 0
        /// Completed entries dropped to stay under the entry cap.
        var evictions = 0
    }

    private struct Key: Hashable {
        let runtime: Runtime
        let resource: Resource
    }
    private struct Entry {
        let id = UUID()
        let task: Task<Reply, Never>
        var expiry: ContinuousClock.Instant?
        /// Kept so a warm cache hit can return without awaiting the task again.
        var result: Reply?
        /// Callers currently awaiting this entry. Shared work is cancelled only
        /// when the last of them goes away, so one cancelled page cannot kill a
        /// request another view still needs.
        var waiters = 0
        /// Monotonic access stamp for least-recently-used eviction.
        var stamp: UInt64 = 0
    }
    private var entries: [Key: Entry] = [:]
    private var counters = Metrics()
    private let lifetime: Duration
    /// Upper bound on retained keys. There are only 2 runtimes x 4 resources,
    /// so 8 is the natural maximum; tests use a smaller value.
    private let capacity: Int
    private var tick: UInt64 = 0
    init(lifetime: Duration = .seconds(8), capacity: Int = 8) {
        self.lifetime = lifetime
        self.capacity = max(1, capacity)
    }

    /// A copy of the counters, safe to hand to the UI or another task.
    var metrics: Metrics {
        var snapshot = counters
        snapshot.cacheSize = entries.count
        return snapshot
    }

    func invalidate(_ runtime: Runtime) {
        // Cancel and drop in one pass instead of cancelling, then copying the
        // whole dictionary through `filter`.
        var removed: [Key] = []
        for (key, entry) in entries where key.runtime == runtime {
            entry.task.cancel()
            removed.append(key)
        }
        for key in removed { entries[key] = nil }
    }

    func load(_ runtime: Runtime, _ resource: Resource,
              fetch: @escaping @MainActor () async -> Reply) async -> Reply {
        let key = Key(runtime: runtime, resource: resource)
        let now = ContinuousClock.now
        sweep(expiredBefore: now)
        if let entry = entries[key] {
            if let expiry = entry.expiry {
                if expiry > now, let result = entry.result {
                    touch(key)
                    counters.cacheHits += 1
                    return result
                }
                // Expired: drop it now instead of keeping its rows alive
                // until this key happens to be requested again.
                entries[key] = nil
            } else {
                // Somebody else is already fetching this key; share its work.
                counters.coalescedWaits += 1
                touch(key)
                entries[key]?.waiters += 1
                let result = await wait(for: key, entry: entry)
                return finish(key, entry, result)
            }
        }
        // A cancelled caller must not start new engine work or leave an
        // in-flight entry behind that later callers would wait on forever.
        if Task.isCancelled { return Reply(error: Reply.cancelledMessage) }
        counters.requests += 1
        let entry = Entry(task: Task { await fetch() }, waiters: 1, stamp: nextStamp())
        entries[key] = entry
        enforceCapacity(keeping: key)
        let result = await wait(for: key, entry: entry)
        return finish(key, entry, result)
    }

    /// Settles a completed entry exactly once, no matter which waiter resumes
    /// first. Successful replies become cache (or are dropped with a zero
    /// lifetime); failed and timed-out replies are never retained. A caller
    /// that was cancelled does not drop an entry other waiters still need.
    @discardableResult
    private func finish(_ key: Key, _ entry: Entry, _ result: Reply) -> Reply {
        guard var current = entries[key], current.id == entry.id,
              current.expiry == nil else { return result }
        if result.items != nil, lifetime > .zero {
            current.expiry = .now + lifetime
            current.result = result
            current.stamp = nextStamp()
            entries[key] = current
        } else {
            entries[key] = nil
        }
        record(result)
        return result
    }

    private func touch(_ key: Key) {
        entries[key]?.stamp = nextStamp()
    }

    private func nextStamp() -> UInt64 {
        tick &+= 1
        return tick
    }

    /// Drops completed entries whose lifetime has elapsed. Only cached
    /// entries have an expiry, so no running task is discarded here.
    private func sweep(expiredBefore now: ContinuousClock.Instant) {
        // Removing in place avoids reallocating the dictionary on the common
        // path, where nothing has expired.
        var expired: [Key] = []
        for (key, entry) in entries {
            if let expiry = entry.expiry, expiry <= now { expired.append(key) }
        }
        for key in expired { entries[key] = nil }
    }

    /// Keeps the cache under its entry cap by dropping the least recently
    /// used completed entry. In-flight entries are never evicted, because
    /// their waiters still need the shared task and its waiter count.
    private func enforceCapacity(keeping key: Key) {
        while entries.count > capacity {
            // Single scan for the oldest completed entry; the previous
            // filter-then-min allocated two dictionaries per eviction.
            var victim: Key?
            var oldest = UInt64.max
            for (candidate, entry) in entries where candidate != key {
                guard entry.expiry != nil, entry.stamp < oldest else { continue }
                oldest = entry.stamp
                victim = candidate
            }
            guard let victim else { break }
            entries[victim] = nil
            counters.evictions += 1
        }
    }

    /// Awaits an entry and releases this caller's interest if it is cancelled.
    /// The release is hopped back to the main actor because the cancellation
    /// handler runs outside it; the entry id guards against a replacement.
    private func wait(for key: Key, entry: Entry) async -> Reply {
        await withTaskCancellationHandler {
            await entry.task.value
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.release(key, entryID: entry.id)
            }
        }
    }

    private func release(_ key: Key, entryID: UUID) {
        // Only in-flight entries are ref-counted; a completed entry is cache.
        guard var entry = entries[key], entry.id == entryID, entry.expiry == nil else { return }
        entry.waiters -= 1
        if entry.waiters <= 0 {
            entries[key] = nil
            entry.task.cancel()
        } else {
            entries[key] = entry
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

enum Resource: String, CaseIterable, Identifiable {
    case containers, images, volumes, networks
    var id: Self { self }
    var symbol: String {
        switch self {
        case .containers: "shippingbox"
        case .images: "square.3.layers.3d"
        case .volumes: "externaldrive"
        case .networks: "network"
        }
    }
    var source: String {
        switch self {
        case .containers: "Image"
        case .images: "Platform / Tag"
        case .volumes: "Format / Driver"
        case .networks: "Driver"
        }
    }
}

struct Item: Decodable, Identifiable, Sendable {
    let key, name, source, state, detail: String
    let limits: String?
    let localPorts: [UInt16]?
    /// Stable identity computed once per decoded row. Joining the fields on
    /// every access allocated a fresh String each time SwiftUI asked for it.
    /// `id` is derived, not part of the JSON contract.
    let id: String

    enum CodingKeys: String, CodingKey {
        case key, name, source, state, detail, limits, localPorts
    }

    init(key: String, name: String, source: String, state: String, detail: String,
         limits: String? = nil, localPorts: [UInt16]? = nil) {
        self.key = key
        self.name = name
        self.source = source
        self.state = state
        self.detail = detail
        self.limits = limits
        self.localPorts = localPorts
        // Interpolation appends into one buffer; the array literal plus
        // `joined` allocated an array and a second string per row.
        self.id = "\(key):\(name):\(source)"
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let key = try container.decode(String.self, forKey: .key)
        let name = try container.decode(String.self, forKey: .name)
        let source = try container.decode(String.self, forKey: .source)
        self.init(
            key: key,
            name: name,
            source: source,
            state: try container.decode(String.self, forKey: .state),
            detail: try container.decode(String.self, forKey: .detail),
            limits: try container.decodeIfPresent(String.self, forKey: .limits),
            localPorts: try container.decodeIfPresent([UInt16].self, forKey: .localPorts)
        )
    }
}

/// Lets a cancelled Swift task terminate the engine process, even if the
/// cancellation lands before the process has finished starting.
private final class ProcessGate: @unchecked Sendable {
    private let lock = NSLock()
    private var cancelled = false
    private var process: Process?

    func register(_ process: Process) {
        lock.lock()
        self.process = process
        let cancelled = self.cancelled
        lock.unlock()
        if cancelled { process.terminate() }
    }

    func cancel() {
        lock.lock()
        cancelled = true
        let process = self.process
        lock.unlock()
        process?.terminate()
    }
}

struct Reply: Decodable, Sendable {
    var items: [Item]?
    var output: String?
    var error: String?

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

    enum CodingKeys: String, CodingKey { case items, output, error }

    init(items: [Item]? = nil, output: String? = nil, error: String? = nil) {
        self.items = items
        self.output = output
        self.error = error
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        items = try container.decodeIfPresent([Item].self, forKey: .items)
        let text = try container.decodeIfPresent(String.self, forKey: .output)
        // Keep the tail: the end of logs and exec output is the useful part.
        output = text.map { Self.tail($0, limit: Self.outputLimit) }
        error = try container.decodeIfPresent(String.self, forKey: .error)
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
                        timeout: Duration = listingTimeout) async -> Reply {
        let gate = ProcessGate()
        return await withTimeout(timeout) {
            await run(runtime, arguments, gate: gate)
        }
    }

    private static func run(_ runtime: Runtime, _ arguments: [String],
                            gate: ProcessGate) async -> Reply {
        let process = Process()
        process.executableURL = Bundle.main.executableURL!.deletingLastPathComponent().appendingPathComponent("kiln-engine")
        process.arguments = [runtime.rawValue] + arguments
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
        process.environment = env
        return await withTaskCancellationHandler {
            await Task.detached(priority: .userInitiated) {
                let pipe = Pipe()
                process.standardOutput = pipe
                process.standardInput = FileHandle.nullDevice
                do {
                    try process.run()
                    gate.register(process)
                    let data = pipe.fileHandleForReading.readDataToEndOfFile()
                    process.waitUntilExit()
                    return try JSONDecoder().decode(Reply.self, from: data)
                } catch { return Reply(error: error.localizedDescription) }
            }.value
        } onCancel: {
            gate.cancel()
        }
    }

    /// Races `operation` against a sleep and cancels the loser. The operation
    /// is expected to observe cancellation so the group can finish promptly.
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

