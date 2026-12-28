import Foundation

// Compiled alongside each revision's models by benchmark-swift.sh.
@main
enum SwiftBenchmark {
    static func measure(_ name: String, _ work: () -> Int) {
        let runs = Int(CommandLine.arguments[1])!
        let expected = work()
        var samples = [UInt64]()
        for _ in 0..<runs {
            let start = DispatchTime.now().uptimeNanoseconds
            let result = work()
            samples.append(DispatchTime.now().uptimeNanoseconds - start)
            precondition(result == expected, "Unstable result for \(name)")
        }
        print(name, Double(samples.sorted()[runs / 2]) / 1e6, expected)
    }

    static func main() {
        let lines = (0..<1024).map { "worker[\($0)] GET /health HTTP/1.1 200 OK" }
        let longLines = lines.map { $0 + String(repeating: "x", count: 512) }
        let colored = lines.map { "\u{1b}[32m\($0)\u{1b}[0m\t✓" }
        for (name, input) in [("plain", lines), ("ansi", colored)] {
            measure("sanitize-\(name)") {
                var total = 0
                for i in 0..<50_000 {
                    total += LogText.sanitize(input[i % input.count]).utf8.count
                }
                return total
            }
        }
        for (name, input, interval) in [("line-limit", lines, 1_000_000),
                                        ("byte-limit", longLines, 1_000_000),
                                        ("snapshots", lines, 250)] {
            measure("ring-\(name)") {
                var ring = LogRing()
                var total = 0
                for i in 0..<(interval == 250 ? 100_000 : 1_000_000) {
                    _ = ring.append(text: input[i % input.count])
                    if (i + 1) % interval == 0 {
                        let snapshot = ring.snapshot
                        total += snapshot.count + Int(snapshot[0].id)
                    }
                }
                return total + ring.bytes + ring.evicted
            }
        }
        for (name, input) in [("plain", lines), ("ansi", colored)] {
            let bytes = Array((input.joined(separator: "\r\n") + "\r\n").utf8)
            let chunks = stride(from: 0, to: bytes.count, by: 4096).map {
                Array(bytes[$0..<min($0 + 4096, bytes.count)])
            }
            measure("terminal-\(name)") {
                let buffer = TerminalBuffer(columns: 80, rows: 24)
                let parser = VTParser(buffer: buffer)
                var total = 0
                for _ in 0..<12 {
                    for chunk in chunks {
                        parser.feed(chunk)
                        let screen = buffer.snapshot()
                        total += screen.scrollbackLines + screen.text.utf8.count
                    }
                }
                return total
            }
        }
    }
}
