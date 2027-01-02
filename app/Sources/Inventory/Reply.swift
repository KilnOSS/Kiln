import Darwin
import Foundation

private final class ProcessGate: @unchecked Sendable {
    private let lock = NSLock()
    private var cancelled = false
    private var process: Process?
    private var stopReading: (@Sendable () -> Void)?
    private var escalation: Task<Void, Never>?

    var isCancelled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return cancelled
    }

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
    /// Upper bound on one raw engine reply. The engine caps command output
    /// at 512 KiB and listings at 5,000 rows projected from that output, so
    /// a well-formed reply stays far below this; the bound only stops a
    /// malformed or future response from accumulating unbounded pipe data
    /// in memory before it is decoded.
    static let responseLimit = 4 * 1024 * 1024

    enum CodingKeys: String, CodingKey { case items, output, error, capabilities }

    init(items: [Item]? = nil, output: String? = nil, error: String? = nil,
         capabilities: RuntimeCapabilities? = nil) {
        self.items = items
        // Retained text stays capped however the reply was built, not only
        // when it came through the decoder.
        self.output = output.map { Self.tail($0, limit: Self.outputLimit) }
        self.error = error.map { Self.head($0, limit: Self.outputLimit) }
        self.capabilities = capabilities
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        items = try container.decodeIfPresent([Item].self, forKey: .items)
        let text = try container.decodeIfPresent(String.self, forKey: .output)
        // Keep the tail: the end of logs and exec output is the useful part.
        output = text.map { Self.tail($0, limit: Self.outputLimit) }
        let errorText = try container.decodeIfPresent(String.self, forKey: .error)
        error = errorText.map { Self.head($0, limit: Self.outputLimit) }
        capabilities = try container.decodeIfPresent(RuntimeCapabilities.self, forKey: .capabilities)
    }

    /// Keeps at most `limit` UTF-8 bytes from the start of `text`, never
    /// starting or ending inside a multi-byte scalar. Error prefixes carry
    /// the diagnosis the UI matches on, so the head is kept, not the tail.
    private static func head(_ text: String, limit: Int) -> String {
        let utf8 = text.utf8
        guard utf8.count > limit else { return text }
        var end = utf8.index(utf8.startIndex, offsetBy: limit)
        // A valid cut point is one whose byte is not a UTF-8 continuation
        // byte (0b10xxxxxx); back up until that holds.
        while end > utf8.startIndex, utf8[end] & 0xC0 == 0x80 {
            end = utf8.index(before: end)
        }
        return String(decoding: utf8[..<end], as: UTF8.self)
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
        guard let engine = Bundle.main.executableURL?.deletingLastPathComponent()
            .appendingPathComponent("kiln-engine") else {
            return Reply(error: "Engine executable not found.")
        }
        let process = Process()
        process.executableURL = engine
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
                    var oversized = false
                    for await chunk in reader.chunks() {
                        if data.count + chunk.count > Self.responseLimit {
                            oversized = true
                            break
                        }
                        data.append(chunk)
                    }
                    if oversized {
                        // Stop retaining an unbounded reply: unblock the
                        // read, terminate the child, and reap it before
                        // reporting the failure (gate.cancel escalates to
                        // SIGKILL if the child ignores SIGTERM).
                        reader.stop()
                        gate.cancel()
                        process.waitUntilExit()
                        return Reply(error: "Engine reply exceeded \(Self.responseLimit) bytes.")
                    }
                    process.waitUntilExit()
                    do {
                        return try JSONDecoder().decode(Reply.self, from: data)
                    } catch {
                        // Cancellation stops the reader mid-reply; report the
                        // cancellation instead of a misleading decode failure
                        // on the partial (or empty) data.
                        if gate.isCancelled { return Reply(error: Self.cancelledMessage) }
                        throw error
                    }
                } catch {
                    reader.stop()
                    if gate.isCancelled { return Reply(error: Self.cancelledMessage) }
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

