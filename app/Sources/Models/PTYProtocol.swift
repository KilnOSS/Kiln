import Foundation

/// One decoded frame from an interactive `kiln-engine exec-shell` child.
enum PTYEvent: Sendable, Equatable {
    case output(Data)
    case exit(Int32)
    case failure(String)
    /// A well-formed frame this version does not understand.
    case ignored
}

/// One frame written to the engine's stdin.
enum PTYInput: Equatable, Sendable {
    case data(Data)
    case resize(cols: Int, rows: Int)
    case close
}

/// NDJSON codec for the PTY wire protocol. Frames are one JSON object per
/// line; terminal bytes travel base64-encoded so a frame can never contain a
/// raw newline or control byte. Decoding is tolerant: unknown fields and
/// unknown frame kinds are ignored, and a malformed line never traps.
enum PTYProtocol {
    /// Protocol line cap, matching the engine.
    static let maxLine = 1024 * 1024
    /// Decoded keyboard/paste bytes accepted per input frame.
    static let maxInput = 64 * 1024
    /// Grid bounds, matching the engine's resize clamp.
    static let maxCols = 500
    static let maxRows = 200

    static func clamp(cols: Int, rows: Int) -> (cols: Int, rows: Int) {
        (min(max(1, cols), maxCols), min(max(1, rows), maxRows))
    }

    /// Encode one input frame, including its trailing newline. Resize values
    /// are clamped here as well as in the engine, so the UI can never ask for a
    /// grid the terminal buffer cannot hold.
    static func encode(_ input: PTYInput) -> Data {
        switch input {
        case .data(let data):
            // Caller keeps frames under `maxInput`; the engine rejects more.
            return Data("{\"in\":\"\(data.base64EncodedString())\"}\n".utf8)
        case .resize(let cols, let rows):
            let size = clamp(cols: cols, rows: rows)
            return Data("{\"resize\":{\"cols\":\(size.cols),\"rows\":\(size.rows)}}\n".utf8)
        case .close:
            return Data("{\"close\":true}\n".utf8)
        }
    }

    /// Decode one line (without its newline).
    static func decode(_ line: Data) -> PTYEvent {
        guard !line.isEmpty else { return .ignored }
        return line.withUnsafeBytes { raw in
            guard let base = raw.bindMemory(to: UInt8.self).baseAddress else {
                return .ignored
            }
            return decode(
                UnsafeBufferPointer(start: base, count: raw.count),
                from: 0,
                to: raw.count
            )
        }
    }

    /// Decode one line directly from a larger read buffer, without copying the
    /// line into a fresh `Data` first. Used by the PTY reader thread.
    static func decode(_ buffer: UnsafeBufferPointer<UInt8>, from start: Int, to end: Int)
        -> PTYEvent {
        var out: String?
        var exit: WireJSON.Value?
        var error: String?
        var sawOut = false
        var sawExit = false
        var sawError = false
        let valid = WireJSON.parseObject(buffer, from: start, to: end) { key, value in
            switch key {
            case "out":
                guard !sawOut else { break }
                sawOut = true
                if case .string(let text) = value { out = text }
            case "exit":
                guard !sawExit else { break }
                sawExit = true
                exit = value
            case "error":
                guard !sawError else { break }
                sawError = true
                if case .string(let text) = value { error = text }
            default:
                break
            }
            return true
        }
        guard valid else { return .ignored }
        if let out {
            guard let data = Data(base64Encoded: out) else {
                return .failure("The engine sent invalid base64 output")
            }
            return .output(data)
        }
        if let exit {
            switch exit {
            case .int(let value):
                return .exit(Int32(truncatingIfNeeded: value))
            case .bigInt(let negative):
                return .exit(negative ? .min : .max)
            case .double(let value):
                guard value.isFinite,
                      value >= Double(Int32.min), value <= Double(Int32.max)
                else { return .ignored }
                return .exit(Int32(value))
            case .bool(let value):
                // Matches JSONSerialization's NSNumber bridging for booleans.
                return .exit(value ? 1 : 0)
            default:
                break
            }
        }
        if let error { return .failure(error) }
        return .ignored
    }
}

/// Small, allocation-light JSON object scanner for bounded wire frames. It is
/// deliberately narrower than a general JSON library: frames are flat objects
/// with a handful of scalar fields, and the hot path avoids building an
/// `NSDictionary`/`Any` tree per line. Invalid JSON, non-object roots and bad
/// escapes return false; unknown fields are parsed and discarded.
enum WireJSON {
    enum Value {
        case string(String)
        case int(Int64)
        /// An integer literal outside Int64. `JSONSerialization` hands this
        /// back as a numeric object whose `int32Value` saturates at the bound.
        case bigInt(negative: Bool)
        case double(Double)
        case bool(Bool)
        case null
        case other
    }

    static let maxDepth = 64

    /// Parse one top-level object in `buffer[start..<end]`. The callback sees
    /// each key/value in order; returning false rejects the frame.
    static func parseObject(_ buffer: UnsafeBufferPointer<UInt8>, from start: Int, to end: Int,
                            _ body: (String, Value) -> Bool) -> Bool {
        guard start >= 0, end <= buffer.count, start < end else { return false }
        var scanner = Scanner(buffer: buffer, index: start, end: end)
        return scanner.parseTopLevelObject(body) && scanner.atEnd()
    }

    /// A variant for decoders that only inspect a known set of keys. Values
    /// for other keys — and repeated known keys — are skipped with the same
    /// tolerant lexical scanner Swift's `JSONDecoder` uses when it ignores
    /// fields it will not decode: string escapes and number spellings are not
    /// validated until a value is actually decoded. This only affects malformed
    /// frames; accepted frames decode identically to `parseObject`.
    static func parseObjectSelective(
        _ buffer: UnsafeBufferPointer<UInt8>, from start: Int, to end: Int,
        shouldDecode: (String) -> Bool,
        _ body: (String, Value) -> Bool
    ) -> Bool {
        guard start >= 0, end <= buffer.count, start < end else { return false }
        var scanner = Scanner(buffer: buffer, index: start, end: end)
        return scanner.parseTopLevelObjectSelective(shouldDecode, body) && scanner.atEnd()
    }

    private struct Scanner {
        let buffer: UnsafeBufferPointer<UInt8>
        var index: Int
        let end: Int

        init(buffer: UnsafeBufferPointer<UInt8>, index: Int, end: Int) {
            self.buffer = buffer
            self.index = index
            self.end = end
        }

        mutating func skipWhitespace() {
            while index < end {
                switch buffer[index] {
                case 0x20, 0x09, 0x0A, 0x0D: index += 1
                default: return
                }
            }
        }

        mutating func atEnd() -> Bool {
            skipWhitespace()
            return index == end
        }

        mutating func parseTopLevelObject(_ body: (String, Value) -> Bool) -> Bool {
            // Foundation's JSON decoders accept a UTF-8 BOM at the start and
            // trailing commas; keep the fast scanner compatible with them.
            if index + 3 <= end, buffer[index] == 0xEF, buffer[index + 1] == 0xBB,
               buffer[index + 2] == 0xBF {
                index += 3
            }
            skipWhitespace()
            guard index < end, buffer[index] == 0x7B else { return false }
            index += 1
            skipWhitespace()
            if index < end && buffer[index] == 0x7D {
                index += 1
                return true
            }
            while true {
                skipWhitespace()
                guard let key = parseString() else { return false }
                skipWhitespace()
                guard index < end, buffer[index] == 0x3A else { return false }
                index += 1
                guard let value = parseValue(depth: 0) else { return false }
                if !body(key, value) { return false }
                skipWhitespace()
                guard index < end else { return false }
                if buffer[index] == 0x2C {
                    index += 1
                    skipWhitespace()
                    if index < end && buffer[index] == 0x7D {
                        index += 1
                        return true
                    }
                    continue
                }
                if buffer[index] == 0x7D {
                    index += 1
                    return true
                }
                return false
            }
        }

        mutating func parseTopLevelObjectSelective(
            _ shouldDecode: (String) -> Bool, _ body: (String, Value) -> Bool
        ) -> Bool {
            if index + 3 <= end, buffer[index] == 0xEF, buffer[index + 1] == 0xBB,
               buffer[index + 2] == 0xBF {
                index += 3
            }
            skipWhitespace()
            guard index < end, buffer[index] == 0x7B else { return false }
            index += 1
            skipWhitespace()
            if index < end && buffer[index] == 0x7D {
                index += 1
                return true
            }
            while true {
                skipWhitespace()
                guard let key = parseString() else { return false }
                skipWhitespace()
                guard index < end, buffer[index] == 0x3A else { return false }
                index += 1
                if shouldDecode(key) {
                    guard let value = parseValue(depth: 0) else { return false }
                    if !body(key, value) { return false }
                } else {
                    guard skipValueLenient(depth: 0) else { return false }
                }
                skipWhitespace()
                guard index < end else { return false }
                if buffer[index] == 0x2C {
                    index += 1
                    skipWhitespace()
                    if index < end && buffer[index] == 0x7D {
                        index += 1
                        return true
                    }
                    continue
                }
                if buffer[index] == 0x7D {
                    index += 1
                    return true
                }
                return false
            }
        }

        mutating func parseValue(depth: Int) -> Value? {
            skipWhitespace()
            guard index < end else { return nil }
            switch buffer[index] {
            case 0x22:
                guard let text = parseString() else { return nil }
                return .string(text)
            case 0x7B:
                guard depth < WireJSON.maxDepth, skipObject(depth: depth + 1) else { return nil }
                return .other
            case 0x5B:
                guard depth < WireJSON.maxDepth, skipArray(depth: depth + 1) else { return nil }
                return .other
            case 0x74:
                guard consumeLiteral("true") else { return nil }
                return .bool(true)
            case 0x66:
                guard consumeLiteral("false") else { return nil }
                return .bool(false)
            case 0x6E:
                guard consumeLiteral("null") else { return nil }
                return .null
            case 0x2D, 0x30...0x39:
                return parseNumber()
            default:
                return nil
            }
        }

        mutating func consumeLiteral(_ literal: StaticString) -> Bool {
            let length = literal.utf8CodeUnitCount
            guard index + length <= end else { return false }
            let pointer = literal.utf8Start
            for offset in 0..<length where buffer[index + offset] != pointer[offset] {
                return false
            }
            index += length
            return true
        }

        mutating func parseNumber() -> Value? {
            let start = index
            if buffer[index] == 0x2D { index += 1 }
            guard index < end else { return nil }
            if buffer[index] == 0x30 {
                index += 1
            } else if buffer[index] >= 0x31 && buffer[index] <= 0x39 {
                index += 1
                while index < end && buffer[index] >= 0x30 && buffer[index] <= 0x39 {
                    index += 1
                }
            } else {
                return nil
            }
            var isInteger = true
            if index < end && buffer[index] == 0x2E {
                isInteger = false
                index += 1
                guard index < end, buffer[index] >= 0x30, buffer[index] <= 0x39 else {
                    return nil
                }
                index += 1
                while index < end && buffer[index] >= 0x30 && buffer[index] <= 0x39 {
                    index += 1
                }
            }
            if index < end && (buffer[index] == 0x65 || buffer[index] == 0x45) {
                isInteger = false
                index += 1
                if index < end && (buffer[index] == 0x2B || buffer[index] == 0x2D) {
                    index += 1
                }
                guard index < end, buffer[index] >= 0x30, buffer[index] <= 0x39 else {
                    return nil
                }
                index += 1
                while index < end && buffer[index] >= 0x30 && buffer[index] <= 0x39 {
                    index += 1
                }
            }
            let text = String(decoding: UnsafeBufferPointer(rebasing: buffer[start..<index]),
                              as: UTF8.self)
            if isInteger {
                if let value = Int64(text) { return .int(value) }
                return .bigInt(negative: buffer[start] == 0x2D)
            }
            if let value = Double(text) { return .double(value) }
            return nil
        }

        /// Strictly validate UTF-8 and build a String without stripping a
        /// leading BOM. `String(bytes:encoding:)` removes one, which would make
        /// a BOM-prefixed JSON key compare equal to the unprefixed key.
        static func utf8String(_ bytes: UnsafeBufferPointer<UInt8>) -> String? {
            var index = 0
            let count = bytes.count
            while index < count {
                let lead = bytes[index]
                if lead < 0x80 {
                    index += 1
                    continue
                }
                let extra: Int
                var secondMin: UInt8 = 0x80
                var secondMax: UInt8 = 0xBF
                if lead >= 0xC2 && lead <= 0xDF {
                    extra = 1
                } else if lead >= 0xE0 && lead <= 0xEF {
                    extra = 2
                    if lead == 0xE0 { secondMin = 0xA0 }
                    if lead == 0xED { secondMax = 0x9F }
                } else if lead >= 0xF0 && lead <= 0xF4 {
                    extra = 3
                    if lead == 0xF0 { secondMin = 0x90 }
                    if lead == 0xF4 { secondMax = 0x8F }
                } else {
                    return nil
                }
                guard index + extra < count else { return nil }
                let second = bytes[index + 1]
                guard second >= secondMin && second <= secondMax else { return nil }
                var offset = 2
                while offset <= extra {
                    let next = bytes[index + offset]
                    guard next >= 0x80 && next <= 0xBF else { return nil }
                    offset += 1
                }
                index += extra + 1
            }
            return String(decoding: bytes, as: UTF8.self)
        }

        mutating func parseString() -> String? {
            guard index < end, buffer[index] == 0x22 else { return nil }
            index += 1
            let start = index
            var bytes: [UInt8]?
            while index < end {
                let byte = buffer[index]
                if byte == 0x22 {
                    index += 1
                    if let collected = bytes {
                        return collected.withUnsafeBufferPointer { Self.utf8String($0) }
                    }
                    let slice = UnsafeBufferPointer(rebasing: buffer[start..<index - 1])
                    return Self.utf8String(slice)
                }
                if byte < 0x20 { return nil }
                if byte == 0x5C {
                    if bytes == nil {
                        var collected: [UInt8] = []
                        collected.reserveCapacity(index - start + 16)
                        collected.append(contentsOf: buffer[start..<index])
                        bytes = collected
                    }
                    index += 1
                    guard index < end else { return nil }
                    let escape = buffer[index]
                    index += 1
                    switch escape {
                    case 0x22: bytes!.append(0x22)
                    case 0x5C: bytes!.append(0x5C)
                    case 0x2F: bytes!.append(0x2F)
                    case 0x62: bytes!.append(0x08)
                    case 0x66: bytes!.append(0x0C)
                    case 0x6E: bytes!.append(0x0A)
                    case 0x72: bytes!.append(0x0D)
                    case 0x74: bytes!.append(0x09)
                    case 0x75:
                        guard let scalar = parseUnicodeEscape() else { return nil }
                        for utf8Byte in scalar.utf8 { bytes!.append(utf8Byte) }
                    default:
                        return nil
                    }
                    continue
                }
                if bytes != nil { bytes!.append(byte) }
                index += 1
            }
            return nil
        }

        mutating func readHex4() -> UInt32? {
            guard index + 4 <= end else { return nil }
            var value: UInt32 = 0
            for _ in 0..<4 {
                let byte = buffer[index]
                index += 1
                let digit: UInt32
                switch byte {
                case 0x30...0x39: digit = UInt32(byte - 0x30)
                case 0x41...0x46: digit = UInt32(byte - 0x41 + 10)
                case 0x61...0x66: digit = UInt32(byte - 0x61 + 10)
                default: return nil
                }
                value = value << 4 | digit
            }
            return value
        }

        mutating func parseUnicodeEscape() -> UnicodeScalar? {
            guard let first = readHex4() else { return nil }
            if first >= 0xD800 && first <= 0xDBFF {
                guard index + 2 <= end, buffer[index] == 0x5C, buffer[index + 1] == 0x75
                else { return nil }
                index += 2
                guard let second = readHex4(), second >= 0xDC00, second <= 0xDFFF else {
                    return nil
                }
                let combined = 0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                return UnicodeScalar(combined)
            }
            if first >= 0xDC00 && first <= 0xDFFF { return nil }
            return UnicodeScalar(first)
        }

        mutating func skipString() -> Bool {
            guard index < end, buffer[index] == 0x22 else { return false }
            index += 1
            while index < end {
                let byte = buffer[index]
                if byte == 0x22 {
                    index += 1
                    return true
                }
                if byte < 0x20 { return false }
                if byte == 0x5C {
                    index += 1
                    guard index < end else { return false }
                    let escape = buffer[index]
                    index += 1
                    switch escape {
                    case 0x22, 0x5C, 0x2F, 0x62, 0x66, 0x6E, 0x72, 0x74, 0x75:
                        if escape == 0x75 {
                            guard readHex4() != nil else { return false }
                        }
                    default:
                        return false
                    }
                    continue
                }
                index += 1
            }
            return false
        }

        mutating func skipObject(depth: Int) -> Bool {
            guard index < end, buffer[index] == 0x7B else { return false }
            index += 1
            skipWhitespace()
            if index < end && buffer[index] == 0x7D {
                index += 1
                return true
            }
            while true {
                skipWhitespace()
                guard skipString() else { return false }
                skipWhitespace()
                guard index < end, buffer[index] == 0x3A else { return false }
                index += 1
                guard skipValue(depth: depth) else { return false }
                skipWhitespace()
                guard index < end else { return false }
                if buffer[index] == 0x2C {
                    index += 1
                    skipWhitespace()
                    if index < end && buffer[index] == 0x7D {
                        index += 1
                        return true
                    }
                    continue
                }
                if buffer[index] == 0x7D {
                    index += 1
                    return true
                }
                return false
            }
        }

        mutating func skipArray(depth: Int) -> Bool {
            guard index < end, buffer[index] == 0x5B else { return false }
            index += 1
            skipWhitespace()
            if index < end && buffer[index] == 0x5D {
                index += 1
                return true
            }
            while true {
                guard skipValue(depth: depth) else { return false }
                skipWhitespace()
                guard index < end else { return false }
                if buffer[index] == 0x2C {
                    index += 1
                    skipWhitespace()
                    if index < end && buffer[index] == 0x5D {
                        index += 1
                        return true
                    }
                    continue
                }
                if buffer[index] == 0x5D {
                    index += 1
                    return true
                }
                return false
            }
        }

        mutating func skipValue(depth: Int) -> Bool {
            skipWhitespace()
            guard index < end else { return false }
            switch buffer[index] {
            case 0x22:
                return skipString()
            case 0x7B:
                guard depth < WireJSON.maxDepth else { return false }
                return skipObject(depth: depth + 1)
            case 0x5B:
                guard depth < WireJSON.maxDepth else { return false }
                return skipArray(depth: depth + 1)
            case 0x74:
                return consumeLiteral("true")
            case 0x66:
                return consumeLiteral("false")
            case 0x6E:
                return consumeLiteral("null")
            case 0x2D, 0x30...0x39:
                return parseNumber() != nil
            default:
                return false
            }
        }

        /// Tolerant skip for ignored fields. Mirrors `JSONDecoder`'s scanner:
        /// strings end at the next unescaped quote and `\u` consumes four raw
        /// bytes without checking them; numbers allow leading zeros and empty
        /// fraction/exponent digits. Structural syntax stays strict.
        mutating func skipValueLenient(depth: Int) -> Bool {
            skipWhitespace()
            guard index < end else { return false }
            switch buffer[index] {
            case 0x22:
                return skipStringLenient()
            case 0x7B:
                guard depth < WireJSON.maxDepth, skipObjectLenient(depth: depth + 1) else {
                    return false
                }
                return true
            case 0x5B:
                guard depth < WireJSON.maxDepth, skipArrayLenient(depth: depth + 1) else {
                    return false
                }
                return true
            case 0x74:
                return consumeLiteral("true")
            case 0x66:
                return consumeLiteral("false")
            case 0x6E:
                return consumeLiteral("null")
            case 0x2D, 0x30...0x39:
                return skipNumberLenient()
            default:
                return false
            }
        }

        mutating func skipStringLenient() -> Bool {
            guard index < end, buffer[index] == 0x22 else { return false }
            index += 1
            while index < end {
                let byte = buffer[index]
                if byte == 0x22 {
                    index += 1
                    return true
                }
                if byte == 0x5C {
                    index += 1
                    guard index < end else { return false }
                    let escape = buffer[index]
                    index += 1
                    if escape == 0x75 {
                        guard index + 4 <= end else { return false }
                        index += 4
                    }
                } else {
                    index += 1
                }
            }
            return false
        }

        mutating func skipNumberLenient() -> Bool {
            if buffer[index] == 0x2D { index += 1 }
            guard index < end, buffer[index] >= 0x30, buffer[index] <= 0x39 else {
                return false
            }
            index += 1
            while index < end && buffer[index] >= 0x30 && buffer[index] <= 0x39 {
                index += 1
            }
            if index < end && buffer[index] == 0x2E {
                index += 1
                while index < end && buffer[index] >= 0x30 && buffer[index] <= 0x39 {
                    index += 1
                }
            }
            if index < end && (buffer[index] == 0x65 || buffer[index] == 0x45) {
                index += 1
                if index < end && (buffer[index] == 0x2B || buffer[index] == 0x2D) {
                    index += 1
                }
                while index < end && buffer[index] >= 0x30 && buffer[index] <= 0x39 {
                    index += 1
                }
            }
            return true
        }

        mutating func skipObjectLenient(depth: Int) -> Bool {
            guard index < end, buffer[index] == 0x7B else { return false }
            index += 1
            skipWhitespace()
            if index < end && buffer[index] == 0x7D {
                index += 1
                return true
            }
            while true {
                skipWhitespace()
                guard skipStringLenient() else { return false }
                skipWhitespace()
                guard index < end, buffer[index] == 0x3A else { return false }
                index += 1
                guard skipValueLenient(depth: depth) else { return false }
                skipWhitespace()
                guard index < end else { return false }
                if buffer[index] == 0x2C {
                    index += 1
                    skipWhitespace()
                    if index < end && buffer[index] == 0x7D {
                        index += 1
                        return true
                    }
                    continue
                }
                if buffer[index] == 0x7D {
                    index += 1
                    return true
                }
                return false
            }
        }

        mutating func skipArrayLenient(depth: Int) -> Bool {
            guard index < end, buffer[index] == 0x5B else { return false }
            index += 1
            skipWhitespace()
            if index < end && buffer[index] == 0x5D {
                index += 1
                return true
            }
            while true {
                guard skipValueLenient(depth: depth) else { return false }
                skipWhitespace()
                guard index < end else { return false }
                if buffer[index] == 0x2C {
                    index += 1
                    skipWhitespace()
                    if index < end && buffer[index] == 0x5D {
                        index += 1
                        return true
                    }
                    continue
                }
                if buffer[index] == 0x5D {
                    index += 1
                    return true
                }
                return false
            }
        }
    }
}
