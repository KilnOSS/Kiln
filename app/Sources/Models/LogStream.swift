import Combine
import Foundation

/// UI-facing state for one live log stream. It consumes `EngineStream` events,
/// keeps a bounded ring, and publishes a coalesced snapshot at most every
/// 33 ms (30 Hz) so a noisy container cannot invalidate SwiftUI once per line.
@MainActor
final class LogStream: ObservableObject {
    enum Status: Equatable {
        case idle, connecting, streaming, paused, ended, failed

        var title: String {
            switch self {
            case .idle: "Idle"
            case .connecting: "Connecting…"
            case .streaming: "Streaming"
            case .paused: "Paused"
            case .ended: "Ended"
            case .failed: "Failed"
            }
        }

        var symbol: String {
            switch self {
            case .idle: "circle"
            case .connecting: "arrow.triangle.2.circlepath"
            case .streaming: "dot.radiowaves.left.and.right"
            case .paused: "pause.circle"
            case .ended: "stop.circle"
            case .failed: "exclamationmark.triangle"
            }
        }
    }

    @Published private(set) var lines: [LogLine] = []
    @Published private(set) var status: Status = .idle
    @Published private(set) var paused = false
    @Published private(set) var droppedFrames = 0
    // These two counters are read by the UI but deliberately not @Published:
    // mutating them per line would invalidate the sheet on every line and
    // defeat the 33 ms coalescer. They ride along with the coalesced publish.
    private(set) var bytesReceived = 0
    private(set) var totalLines = 0
    @Published private(set) var evictedLines = 0
    @Published private(set) var errorMessage: String?
    @Published private(set) var errorCode: String?
    @Published private(set) var exitCode: Int32?
    @Published var query = ""
    @Published private(set) var matchIDs: Set<UInt64> = []
    @Published private(set) var matchCount = 0
    @Published private(set) var matchIndex = 0

    private var ring = LogRing()
    private var task: Task<Void, Never>?
    private var stream: EngineStream?
    private var orderedMatches: [UInt64] = []
    private var lastPublish = ContinuousClock.now
    private var publishTask: Task<Void, Never>?
    private var needsPublish = false
    private static let publishInterval: Duration = .milliseconds(33)

    func start(runtime: Runtime, item: Item) {
        guard task == nil else { return }
        status = .connecting
        errorMessage = nil
        errorCode = nil
        exitCode = nil
        let engine = EngineStream(runtime: runtime, arguments: ["logs-follow", item.key])
        stream = engine
        task = Task { [weak self] in
            guard let self else { return }
            await self.consume(engine)
        }
    }

    /// Cancel button and sheet dismissal: terminate the engine child through
    /// the gate, then stop consuming. The buffer is kept for copying.
    func cancel() {
        stream?.cancel()
        task?.cancel()
        task = nil
        stream = nil
        publishTask?.cancel()
        publishTask = nil
        if status == .streaming || status == .connecting {
            status = .ended
        }
    }

    func togglePause() {
        paused.toggle()
        if paused {
            status = .paused
        } else if let exitCode {
            status = exitCode == 0 ? .ended : .failed
        } else {
            status = .streaming
        }
        if !paused { publish(force: true) }
    }

    func clear() {
        ring.clear()
        lines = []
        orderedMatches = []
        matchIDs = []
        matchCount = 0
        matchIndex = 0
    }

    func searchChanged() {
        recomputeMatches()
    }

    func nextMatch() {
        guard matchCount > 0 else { return }
        matchIndex = (matchIndex + 1) % matchCount
    }

    func previousMatch() {
        guard matchCount > 0 else { return }
        matchIndex = (matchIndex - 1 + matchCount) % matchCount
    }

    var currentMatchID: UInt64? {
        guard matchCount > 0, orderedMatches.indices.contains(matchIndex) else { return nil }
        return orderedMatches[matchIndex]
    }

    var copyText: String {
        lines.map(\.text).joined(separator: "\n")
    }

    private func consume(_ engine: EngineStream) async {
        for await event in engine.events {
            if Task.isCancelled { break }
            switch event {
            case .line(let text):
                if status == .connecting { status = .streaming }
                _ = ring.append(text: LogText.sanitize(text))
                totalLines += 1
                bytesReceived += text.utf8.count
                coalesce()
            case .failure(let message, let code):
                errorMessage = message
                errorCode = code
                status = .failed
                publish(force: true)
            case .exit(let code):
                exitCode = code
                if code == 0 {
                    if status != .failed { status = .ended }
                } else {
                    status = .failed
                    if errorMessage == nil {
                        errorMessage = "Log stream ended with status \(code)"
                    }
                }
                publish(force: true)
            case .dropped(let count):
                droppedFrames += count
            }
        }
        // `cancel()` may already have cleared both refs (and a restart may
        // have replaced them); only the still-current consume may clear
        // its own registrations, or it would orphan the replacement.
        if stream === engine {
            if status == .streaming || status == .connecting {
                status = .ended
            }
            publish(force: true)
            stream = nil
            task = nil
        }
        engine.cancel()
    }

    /// Publish immediately when 33 ms have passed, otherwise schedule one
    /// trailing publish. There is no timer when the stream is quiet.
    private func coalesce() {
        guard !paused else { return }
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

    private func publish(force: Bool = false) {
        guard force || !paused else { return }
        needsPublish = false
        lastPublish = ContinuousClock.now
        lines = ring.snapshot
        evictedLines = ring.evicted
        recomputeMatches()
    }

    private func recomputeMatches() {
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !needle.isEmpty else {
            orderedMatches = []
            matchIDs = []
            matchCount = 0
            matchIndex = 0
            return
        }
        var ids: [UInt64] = []
        for line in lines where line.text.range(of: needle, options: .caseInsensitive) != nil {
            ids.append(line.id)
            if ids.count == 5_000 { break }
        }
        let previous = currentMatchID
        orderedMatches = ids
        matchIDs = Set(ids)
        matchCount = ids.count
        if let previous, let index = ids.firstIndex(of: previous) {
            matchIndex = index
        } else {
            matchIndex = 0
        }
    }
}
