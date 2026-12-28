import Darwin
import Foundation

/// One decoded frame from a streaming `kiln-engine` child.
enum LogEvent: Sendable, Equatable {
    case line(String)
    case failure(message: String, code: String?)
    case exit(Int32)
    case dropped(Int)
}

/// Tolerant frame shape: every field is optional, unknown fields and unknown
/// kinds are ignored, so a newer engine can add frames without breaking this.
struct LogFrame: Equatable, Sendable {
    var line: String?
    var error: String?
    var code: String?
    var exit: Int32?
}

/// Allocation-light decoder for streaming log frames. The wire shape is one
/// flat JSON object per line with three optional strings and an optional
/// integer; scanning it directly avoids creating a `JSONDecoder` and its
/// intermediate containers for every log line. Like `JSONDecoder`, known
/// fields with a wrong type reject the frame, first duplicate key wins, null
/// clears an optional, and unknown fields are skipped the way `JSONDecoder`
/// skips fields it does not decode.
enum LogFrameParser {
    static func decode(_ data: Data) -> LogFrame? {
        guard !data.isEmpty else { return nil }
        return data.withUnsafeBytes { raw -> LogFrame? in
            guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return nil }
            return decode(UnsafeBufferPointer(start: base, count: raw.count), from: 0, to: raw.count)
        }
    }

    static func decode(_ buffer: UnsafeBufferPointer<UInt8>, from start: Int, to end: Int)
        -> LogFrame? {
        var frame = LogFrame()
        var sawLine = false
        var sawError = false
        var sawCode = false
        var sawExit = false
        var valid = true
        let parsed = WireJSON.parseObjectSelective(
            buffer, from: start, to: end,
            shouldDecode: { key in
                switch key {
                case "line":
                    guard !sawLine else { return false }
                    sawLine = true
                    return true
                case "error":
                    guard !sawError else { return false }
                    sawError = true
                    return true
                case "code":
                    guard !sawCode else { return false }
                    sawCode = true
                    return true
                case "exit":
                    guard !sawExit else { return false }
                    sawExit = true
                    return true
                default:
                    return false
                }
            },
            { key, value in
                switch key {
                case "line":
                    switch value {
                    case .string(let text): frame.line = text
                    case .null: frame.line = nil
                    default: valid = false; return false
                    }
                case "error":
                    switch value {
                    case .string(let text): frame.error = text
                    case .null: frame.error = nil
                    default: valid = false; return false
                    }
                case "code":
                    switch value {
                    case .string(let text): frame.code = text
                    case .null: frame.code = nil
                    default: valid = false; return false
                    }
                case "exit":
                    switch value {
                    case .int(let number):
                        guard let code = Int32(exactly: number) else {
                            valid = false; return false
                        }
                        frame.exit = code
                    case .double(let number):
                        guard let code = Int32(exactly: number) else {
                            valid = false; return false
                        }
                        frame.exit = code
                    case .bigInt:
                        valid = false; return false
                    case .null: frame.exit = nil
                    default: valid = false; return false
                    }
                default:
                    break
                }
                return true
            })
        return parsed && valid ? frame : nil
    }
}

/// Terminates the engine child when the consuming task is cancelled. Mirrors
/// `ProcessGate` in Inventory.swift: cancellation can arrive before the process
/// has started, so it is remembered and applied on registration.
final class StreamGate: @unchecked Sendable {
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

/// A long-lived engine child, deliberately separate from `Reply.request`:
/// `Reply` reads one JSON document to EOF, while this reads NDJSON frames
/// incrementally and can be cancelled mid-stream.
final class EngineStream: @unchecked Sendable {
    let events: AsyncStream<LogEvent>
    private let gate: StreamGate

    init(runtime: Runtime, arguments: [String]) {
        let gate = StreamGate()
        self.gate = gate
        let (events, continuation) = AsyncStream<LogEvent>.makeStream(
            bufferingPolicy: .bufferingNewest(256))
        self.events = events

        let process = Process()
        process.executableURL = Bundle.main.executableURL?
            .deletingLastPathComponent()
            .appendingPathComponent("kiln-engine")
        process.arguments = [runtime.rawValue] + arguments
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
        process.environment = env
        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice
        process.standardInput = FileHandle.nullDevice

        let reader = FrameReader(
            handle: pipe.fileHandleForReading,
            continuation: continuation
        )
        gate.register(stopReading: { [weak reader] in reader?.stop() })
        continuation.onTermination = { @Sendable _ in gate.cancel() }

        Task.detached(priority: .userInitiated) {
            do {
                try process.run()
                gate.register(process)
                process.waitUntilExit()
                reader.processEnded(Int32(process.terminationStatus))
            } catch {
                reader.launchFailed(error.localizedDescription)
            }
        }
    }

    /// Explicit cancellation for the sheet's Cancel button; task cancellation
    /// through the stream's termination handler also reaches the same gate.
    func cancel() {
        gate.cancel()
    }
}

/// Bridges a pipe's readability callback to the bounded event stream. Lines are
/// assembled across chunks, oversized lines are dropped, and the reader always
/// finishes the continuation so a cancelled consumer cannot hang.
private final class FrameReader: @unchecked Sendable {
    private let lock = NSLock()
    private let handle: FileHandle
    private let continuation: AsyncStream<LogEvent>.Continuation
    private var buffer = Data()
    private var skipping = false
    private var malformed = 0
    private var dropped = 0
    private var sawExit = false
    private var eof = false
    private var status: Int32?
    private var finished = false
    static let maxLine = 64 * 1024

    init(handle: FileHandle, continuation: AsyncStream<LogEvent>.Continuation) {
        self.handle = handle
        self.continuation = continuation
        handle.readabilityHandler = { [weak self] handle in
            self?.receive(handle.availableData)
        }
    }

    func receive(_ data: Data) {
        lock.lock()
        if finished {
            lock.unlock()
            return
        }
        if data.isEmpty {
            let leftover = buffer
            let skipping = self.skipping
            buffer.removeAll(keepingCapacity: false)
            self.skipping = false
            eof = true
            let ready = status != nil
            lock.unlock()
            if !leftover.isEmpty && !skipping { decode(leftover) }
            if ready { finish() }
            return
        }
        buffer.append(data)
        // Copy all complete lines into one contiguous block (one allocation)
        // instead of allocating a fresh Data per line; the parser then reads
        // slices straight out of that block.
        var complete = Data(capacity: buffer.count)
        var start = buffer.startIndex
        while let index = buffer[start...].firstIndex(of: 0x0A) {
            if !skipping {
                complete.append(contentsOf: buffer[start..<index])
                complete.append(0x0A)
            } else {
                skipping = false
            }
            start = buffer.index(after: index)
        }
        if start > buffer.startIndex {
            buffer.removeSubrange(buffer.startIndex..<start)
        }
        if buffer.count > Self.maxLine {
            buffer.removeAll(keepingCapacity: true)
            skipping = true
            malformed += 1
        }
        lock.unlock()
        if !complete.isEmpty {
            complete.withUnsafeBytes { raw in
                guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return }
                let bytes = UnsafeBufferPointer(start: base, count: raw.count)
                var lineStart = 0
                for index in 0..<bytes.count where bytes[index] == 0x0A {
                    if index > lineStart {
                        decode(bytes, from: lineStart, to: index)
                    }
                    lineStart = index + 1
                }
            }
        }
    }

    func processEnded(_ status: Int32) {
        lock.lock()
        self.status = status
        let ready = eof
        lock.unlock()
        if ready { finish() }
    }

    func launchFailed(_ message: String) {
        _ = continuation.yield(.failure(message: message, code: "runtime"))
        lock.lock()
        status = 1
        eof = true
        lock.unlock()
        finish()
    }

    /// Idempotent: clears the handler and ends the event stream. Cancellation
    /// lands here even if the child never wrote anything.
    func stop() {
        handle.readabilityHandler = nil
        lock.lock()
        if status == nil { status = -1 }
        eof = true
        lock.unlock()
        finish()
    }

    private func decode(_ data: Data) {
        guard !data.isEmpty else { return }
        guard let frame = LogFrameParser.decode(data) else {
            lock.lock(); malformed += 1; lock.unlock()
            return
        }
        emit(frame)
    }

    private func decode(_ buffer: UnsafeBufferPointer<UInt8>, from start: Int, to end: Int) {
        guard let frame = LogFrameParser.decode(buffer, from: start, to: end) else {
            lock.lock(); malformed += 1; lock.unlock()
            return
        }
        emit(frame)
    }

    private func emit(_ frame: LogFrame) {
        if let line = frame.line { yield(.line(line)) }
        if let error = frame.error { yield(.failure(message: error, code: frame.code)) }
        if let exit = frame.exit {
            lock.lock(); sawExit = true; lock.unlock()
            yield(.exit(exit))
        }
    }

    private func yield(_ event: LogEvent) {
        switch continuation.yield(event) {
        case .enqueued:
            break
        case .dropped:
            lock.lock(); dropped += 1; lock.unlock()
        case .terminated:
            break
        @unknown default:
            break
        }
    }

    private func finish() {
        lock.lock()
        if finished {
            lock.unlock()
            return
        }
        finished = true
        let status = self.status
        let dropped = self.dropped
        let sawExit = self.sawExit
        let malformed = self.malformed
        lock.unlock()
        handle.readabilityHandler = nil
        if dropped > 0 { _ = continuation.yield(.dropped(dropped)) }
        if malformed > 0 {
            _ = continuation.yield(.failure(
                message: "\(malformed) malformed log frame(s) were skipped",
                code: "invalid"
            ))
        }
        if !sawExit { _ = continuation.yield(.exit(status ?? -1)) }
        continuation.finish()
    }
}
