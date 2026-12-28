import Foundation

/// One rendered log line. `id` is monotonic for the whole session so SwiftUI
/// rows stay stable across ring evictions and clears.
struct LogLine: Identifiable, Sendable, Equatable {
    let id: UInt64
    let text: String

    /// Approximate retained size: the UTF-8 text plus a small fixed overhead
    /// for the struct and the String header.
    var byteCount: Int { text.utf8.count + 32 }
}

/// Bounded log storage: at most 10,000 lines or 2 MiB of text, whichever comes
/// first. Old lines are evicted from the front and the array is compacted so
/// the backing storage cannot grow without bound.
struct LogRing: Sendable {
    static let maxLines = 10_000
    static let maxBytes = 2 * 1024 * 1024

    private var storage: [LogLine] = []
    private var head = 0
    private var nextID: UInt64 = 0
    private(set) var bytes = 0
    private(set) var evicted = 0

    var count: Int { storage.count - head }

    mutating func append(text: String) -> LogLine {
        let line = LogLine(id: nextID, text: text)
        nextID &+= 1
        storage.append(line)
        bytes += line.byteCount
        while count > Self.maxLines || bytes > Self.maxBytes {
            bytes -= storage[head].byteCount
            head += 1
            evicted += 1
        }
        // Compact once the dead prefix dominates, keeping append O(1) amortized.
        if head > 1024 && head * 2 > storage.count {
            storage.removeFirst(head)
            head = 0
        }
        return line
    }

    mutating func clear() {
        storage.removeAll(keepingCapacity: true)
        head = 0
        bytes = 0
    }

    var snapshot: [LogLine] {
        Array(storage[head...])
    }
}

/// Minimal ANSI/control sanitizer for log text. It strips escape sequences and
/// C0 controls, applies carriage returns as line resets and backspaces, and
/// truncates absurdly long lines. Pure and incremental per line: the engine
/// has already split the stream on newlines.
enum LogText {
    static let maxLine = 64 * 1024

    static func sanitize(_ raw: String, limit: Int = maxLine) -> String {
        // UTF-8 byte count bounds scalar count. Plain lines need no rebuilding.
        let utf8 = raw.utf8
        let count = utf8.count
        if count <= limit {
            let clean = utf8.withContiguousStorageIfAvailable { bytes -> Bool in
                for byte in bytes where byte < 0x20 || byte == 0x7F {
                    return false
                }
                return true
            }
            if clean == true { return raw }
        }
        // Scan UTF-8 bytes directly rather than building a UnicodeScalarView:
        // escape sequences and controls are ASCII, so non-ASCII scalars can be
        // copied through as a unit without decoding them.
        return utf8.withContiguousStorageIfAvailable { bytes in
            sanitize(bytes, limit: limit)
        } ?? sanitize(Array(utf8), limit: limit)
    }

    private static func sanitize(_ bytes: UnsafeBufferPointer<UInt8>, limit: Int) -> String {
        let count = bytes.count
        var out: [UInt8] = []
        if limit > 0 {
            out.reserveCapacity(min(count, limit + 32))
        } else {
            out.reserveCapacity(min(count, 32))
        }
        var written = 0
        // 0 ground, 1 escape, 2 CSI, 3 OSC, 4 DCS, 5 OSC/DCS string terminator.
        var state: UInt8 = 0
        var truncated = false
        var index = 0
        while index < count {
            let byte = bytes[index]
            if state == 0 {
                if byte < 0x80 {
                    index += 1
                    switch byte {
                    case 0x1B: state = 1
                    case 0x0A:
                        if written < limit { out.append(0x0A); written += 1 }
                    case 0x0D:
                        out.removeAll(keepingCapacity: true)
                        written = 0
                    case 0x08:
                        if written > 0 {
                            var start = out.count - 1
                            while start > 0 && out[start] & 0xC0 == 0x80 {
                                start -= 1
                            }
                            out.removeSubrange(start..<out.count)
                            written -= 1
                        }
                    case 0x09:
                        if written < limit { out.append(0x20); written += 1 }
                    case 0x00..<0x20, 0x7F:
                        break
                    default:
                        if written < limit {
                            out.append(byte)
                            written += 1
                        } else {
                            truncated = true
                        }
                    }
                } else {
                    // Copy one complete multi-byte UTF-8 scalar.
                    var end = index + 1
                    while end < count && bytes[end] & 0xC0 == 0x80 { end += 1 }
                    if written < limit {
                        out.append(contentsOf: bytes[index..<end])
                        written += 1
                    } else {
                        truncated = true
                    }
                    index = end
                }
            } else {
                // Escape/CSI/OSC/DCS: consume a full scalar even though only
                // ASCII values can change state, matching unicodeScalars.
                let value = Int(byte)
                index += 1
                if byte >= 0x80 {
                    while index < count && bytes[index] & 0xC0 == 0x80 { index += 1 }
                }
                switch state {
                case 1:
                    switch value {
                    case 0x5B: state = 2   // CSI
                    case 0x5D: state = 3   // OSC
                    case 0x50: state = 4   // DCS
                    default: state = 0
                    }
                case 2:
                    // CSI ends at a final byte in 0x40...0x7E.
                    if value >= 0x40 && value <= 0x7E { state = 0 }
                case 3:
                    if value == 0x07 { state = 0 }
                    else if value == 0x1B { state = 5 }
                case 4:
                    if value == 0x1B { state = 5 }
                case 5:
                    state = value == 0x5C ? 0 : 3
                default:
                    state = 0
                }
            }
        }
        if truncated {
            out.append(contentsOf: "… [line truncated]".utf8)
        }
        return String(decoding: out, as: UTF8.self)
    }

    private static func sanitize(_ bytes: [UInt8], limit: Int) -> String {
        bytes.withUnsafeBufferPointer { sanitize($0, limit: limit) }
    }
}
