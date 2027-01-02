import Combine
import Darwin
import Foundation

/// Serializes access to the parser: output arrives on the pipe's reader
/// thread, while the view asks for snapshots on the main actor.
final class TerminalEmulator: @unchecked Sendable {
    private let lock = NSLock()
    private let parser = VTParser()

    func feed(_ data: Data) -> [Data] {
        lock.lock()
        parser.feed(data)
        let replies = parser.takeReplies()
        lock.unlock()
        return replies
    }

    func resize(cols: Int, rows: Int) {
        lock.lock()
        parser.buffer.resize(columns: cols, rows: rows)
        lock.unlock()
    }

    func snapshot() -> TerminalSnapshot {
        lock.lock()
        defer { lock.unlock() }
        return parser.buffer.snapshot()
    }
}

/// Writes input frames off the main actor so a full pipe never blocks the UI.
private final class PTYWriter: @unchecked Sendable {
    private let handle: FileHandle
    private let queue = DispatchQueue(label: "kiln.pty.write")

    init(_ handle: FileHandle) {
        self.handle = handle
    }

    func write(_ data: Data) {
        queue.async { [handle] in
            try? handle.write(contentsOf: data)
        }
    }
}

/// Reads NDJSON from the engine, feeding terminal output to the emulator and
/// forwarding control events. Bounded: one capped line buffer, no per-cell
/// storage here.
private final class PTYReader: @unchecked Sendable {
    private let lock = NSLock()
    private let handle: FileHandle
    private let emulator: TerminalEmulator
    private var buffer = Data()
    private var skipping = false
    private var finished = false
    private var sawExit = false

    var onOutput: (@Sendable () -> Void)?
    var onEvent: (@Sendable (PTYEvent) -> Void)?
    var onReply: (@Sendable (Data) -> Void)?

    init(handle: FileHandle, emulator: TerminalEmulator) {
        self.handle = handle
        self.emulator = emulator
        handle.readabilityHandler = { [weak self] handle in
            self?.receive(handle.availableData)
        }
    }

    private func receive(_ data: Data) {
        lock.lock()
        if finished {
            lock.unlock()
            return
        }
        if data.isEmpty {
            buffer.removeAll()
            finished = true
            let disconnected = !sawExit
            lock.unlock()
            handle.readabilityHandler = nil
            if disconnected { onEvent?(.failure("The shell disconnected")) }
            return
        }
        buffer.append(data)
        // Copy complete lines into one block and decode slices from it, so a
        // read carrying many small output frames does not allocate a Data per
        // line before touching the JSON.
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
        if buffer.count > PTYProtocol.maxLine {
            buffer.removeAll(keepingCapacity: true)
            skipping = true
        }
        lock.unlock()

        if !complete.isEmpty {
            var producedOutput = false
            complete.withUnsafeBytes { raw in
                guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return }
                let bytes = UnsafeBufferPointer(start: base, count: raw.count)
                var lineStart = 0
                for index in 0..<bytes.count where bytes[index] == 0x0A {
                    if handle(PTYProtocol.decode(bytes, from: lineStart, to: index)) {
                        producedOutput = true
                    }
                    lineStart = index + 1
                }
            }
            if producedOutput {
                onOutput?()
            }
        }
    }

    private func handle(_ event: PTYEvent) -> Bool {
        switch event {
        case .output(let bytes):
            for reply in emulator.feed(bytes) { onReply?(reply) }
            return true
        case .exit(let code):
            lock.lock(); sawExit = true; lock.unlock()
            onEvent?(.exit(code))
            return false
        case .failure(let message):
            onEvent?(.failure(message))
            return false
        case .ignored:
            return false
        }
    }

    func stop() {
        lock.lock()
        if finished {
            lock.unlock()
            return
        }
        finished = true
        lock.unlock()
        handle.readabilityHandler = nil
    }
}

/// One interactive shell session: owns the engine child, the pipes, the
/// emulator and the coalesced snapshot publishing.
@MainActor
final class PTYSession: ObservableObject {
    enum Status: Equatable {
        case idle, connecting, running, closed
        case exited(Int32)
        case failed(String)

        var title: String {
            switch self {
            case .idle: "Idle"
            case .connecting: "Connecting…"
            case .running: "Connected"
            case .closed: "Closed"
            case .exited(let code): "Exited \(code)"
            case .failed(let message): message
            }
        }
    }

    @Published private(set) var snapshot = TerminalSnapshot.empty
    @Published private(set) var status: Status = .idle

    private var process: Process?
    private var writer: PTYWriter?
    private var reader: PTYReader?
    private let emulator = TerminalEmulator()
    private var publishTask: Task<Void, Never>?
    private var needsPublish = false
    private var lastPublish = ContinuousClock.now
    private var lastCols = 0
    private var lastRows = 0
    private static let publishInterval: Duration = .milliseconds(33)

    func start(runtime: Runtime, id: String, action: String = "exec-shell", command: String? = nil) {
        guard process == nil else { return }
        status = .connecting
        let process = Process()
        process.executableURL = Bundle.main.executableURL?
            .deletingLastPathComponent()
            .appendingPathComponent("kiln-engine")
        // The guest shell takes no id: it opens a shell on the VM itself.
        process.arguments = [runtime.rawValue, action] + (id.isEmpty ? [] : [id])
            + (command.map { [$0] } ?? [])
        var environment = ProcessInfo.processInfo.environment
        environment["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
        process.environment = environment
        let output = Pipe()
        let input = Pipe()
        process.standardOutput = output
        process.standardError = FileHandle.nullDevice
        process.standardInput = input
        do {
            try process.run()
        } catch {
            status = .failed(error.localizedDescription)
            return
        }
        self.process = process
        let writer = PTYWriter(input.fileHandleForWriting)
        self.writer = writer
        let reader = PTYReader(handle: output.fileHandleForReading, emulator: emulator)
        reader.onOutput = { [weak self] in
            Task { @MainActor in self?.outputArrived() }
        }
        reader.onEvent = { [weak self] event in
            Task { @MainActor in self?.handle(event) }
        }
        // Terminal replies (cursor position, attributes) are input to the
        // child, written from the reader thread through the same queue.
        reader.onReply = { reply in
            writer.write(PTYProtocol.encode(.data(reply)))
        }
        self.reader = reader
        status = .running
        process.terminationHandler = { [weak self] process in
            let status = process.terminationStatus
            Task { @MainActor in self?.processEnded(status) }
        }
    }

    /// Forward keyboard/paste bytes to the engine.
    func send(_ data: Data) {
        guard !data.isEmpty, let writer else { return }
        switch status {
        case .closed, .exited, .failed: return
        default: break
        }
        // The engine bounds one frame; split anything larger.
        var offset = data.startIndex
        while offset < data.endIndex {
            let end = data.index(offset, offsetBy: PTYProtocol.maxInput,
                                limitedBy: data.endIndex) ?? data.endIndex
            writer.write(PTYProtocol.encode(.data(Data(data[offset..<end]))))
            offset = end
        }
    }

    /// Tell both the emulator and the engine about a new grid size. Repeated
    /// sizes are dropped, so a drag-resize only sends the sizes that settle.
    func resize(cols: Int, rows: Int) {
        let size = PTYProtocol.clamp(cols: cols, rows: rows)
        guard size.cols != lastCols || size.rows != lastRows else { return }
        lastCols = size.cols
        lastRows = size.rows
        emulator.resize(cols: size.cols, rows: size.rows)
        writer?.write(PTYProtocol.encode(.resize(cols: size.cols, rows: size.rows)))
        outputArrived()
    }

    /// Cancel: ask the engine to hang up, then escalate if it does not exit.
    func close() {
        guard status != .closed else { return }
        status = .closed
        writer?.write(PTYProtocol.encode(.close))
        // Stop reading and publishing now, not only after the escalation
        // below: late output must not feed the emulator, emit terminal
        // replies behind the close frame, or publish into a dismissed sheet.
        reader?.stop()
        publishTask?.cancel()
        publishTask = nil
        needsPublish = false
        let process = self.process
        Task { [weak self] in
            try? await Task.sleep(for: .seconds(2))
            if let process, process.isRunning { process.terminate() }
            try? await Task.sleep(for: .seconds(2))
            if let process, process.isRunning { kill(process.processIdentifier, SIGKILL) }
            self?.reader?.stop()
        }
    }

    private func handle(_ event: PTYEvent) {
        switch event {
        case .exit(let code):
            if status != .closed { status = .exited(code) }
        case .failure(let message):
            if status != .closed { status = .failed(message) }
        case .output, .ignored:
            break
        }
        outputArrived()
    }

    private func processEnded(_ code: Int32) {
        reader?.stop()
        if status == .running || status == .connecting {
            status = .exited(code)
        }
        process = nil
        writer = nil
        outputArrived()
    }

    /// Publish at most every 33 ms, with one trailing publish. There is no
    /// timer while output is quiet.
    private func outputArrived() {
        let now = ContinuousClock.now
        if lastPublish.duration(to: now) >= Self.publishInterval {
            publish()
        } else if publishTask == nil {
            needsPublish = true
            publishTask = Task { [weak self] in
                try? await Task.sleep(for: Self.publishInterval)
                guard let self, !Task.isCancelled else { return }
                self.publishTask = nil
                if self.needsPublish { self.publish() }
            }
        } else {
            needsPublish = true
        }
    }

    private func publish() {
        needsPublish = false
        lastPublish = ContinuousClock.now
        snapshot = emulator.snapshot()
    }
}
