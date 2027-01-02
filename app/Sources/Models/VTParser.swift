import Foundation

/// Incremental VT state machine feeding a `TerminalBuffer`.
///
/// It is deliberately minimal but never unbounded: CSI parameters are capped,
/// OSC/DCS payloads are capped and discarded (never executed), and malformed
/// input always returns to the ground state. Bytes above 0x7F go through an
/// incremental UTF-8 decoder, so a scalar split across two frames is not
/// mangled. Wide and combining clusters are documented v1 limits: each
/// decoded scalar occupies one cell.
final class VTParser {
    let buffer: TerminalBuffer

    private enum State {
        case ground, escape, csi, csiIgnore, charset
        case osc, dcs, stringEscape
    }

    private var state: State = .ground
    private var params: [Int] = []
    private var current: Int?
    private var privateMarker: UInt8?
    private var sequenceLength = 0
    private var stringPayload: [UInt8] = []
    private var stringOverflow = false
    private var stringIsOSC = false
    private var utf8: [UInt8] = []
    private var utf8Needed = 0
    /// Replies the terminal owes the shell (DSR/DA). Drained by the session
    /// and written back as input; capped so a hostile program cannot use them
    /// as a byte amplifier.
    private var replies: [Data] = []

    private static let maxParameters = 32
    private static let maxSequence = 256
    private static let maxString = 4096
    private static let maxReplies = 16

    init(buffer: TerminalBuffer = TerminalBuffer()) {
        self.buffer = buffer
    }

    func feed(_ data: Data) {
        data.withUnsafeBytes { (raw: UnsafeRawBufferPointer) in
            guard let base = raw.bindMemory(to: UInt8.self).baseAddress else { return }
            parse(UnsafeBufferPointer(start: base, count: raw.count))
        }
    }

    func feed(_ bytes: [UInt8]) {
        bytes.withUnsafeBufferPointer { parse($0) }
    }

    /// Drive the state machine, batching printable ASCII runs in the ground
    /// state so normal terminal output crosses into the buffer in chunks
    /// instead of one closure call per character.
    private func parse(_ bytes: UnsafeBufferPointer<UInt8>) {
        var index = 0
        let count = bytes.count
        while index < count {
            let byte = bytes[index]
            if state == .ground && utf8Needed == 0 && byte >= 0x20 && byte <= 0x7E {
                let start = index
                index += 1
                while index < count {
                    let next = bytes[index]
                    if next < 0x20 || next > 0x7E { break }
                    index += 1
                }
                buffer.putASCII(bytes, from: start, to: index)
            } else {
                consume(byte)
                index += 1
            }
        }
    }

    /// Terminal replies generated since the last call, in order.
    func takeReplies() -> [Data] {
        defer { replies.removeAll(keepingCapacity: true) }
        return replies
    }

    private func reply(_ text: String) {
        guard replies.count < Self.maxReplies else { return }
        replies.append(Data(text.utf8))
    }

    private func consume(_ byte: UInt8) {
        switch state {
        case .ground: ground(byte)
        case .escape: escape(byte)
        case .csi, .csiIgnore: csi(byte)
        case .charset: state = .ground
        case .osc, .dcs: string(byte)
        case .stringEscape:
            if byte == 0x5C { finishString() }
            else {
                state = stringIsOSC ? .osc : .dcs
                string(byte)
            }
        }
    }

    // MARK: Ground

    private func dropPendingUTF8() {
        utf8.removeAll(keepingCapacity: true)
        utf8Needed = 0
    }

    private func ground(_ byte: UInt8) {
        switch byte {
        case 0x1B:
            // An escape ends any pending scalar; a later continuation byte
            // must not resurrect bytes from before the sequence.
            dropPendingUTF8()
            state = .escape
        case 0x00...0x1F:
            dropPendingUTF8()
            control(byte)
        case 0x7F:
            dropPendingUTF8()
        case 0x20...0x7E:
            dropPendingUTF8()
            buffer.put(TerminalBuffer.asciiText[Int(byte) - 0x20])
        default:
            utf8Byte(byte)
        }
    }

    private func control(_ byte: UInt8) {
        switch byte {
        case 0x07: buffer.bellCount += 1
        case 0x08: buffer.backspace()
        case 0x09: buffer.tab()
        case 0x0A, 0x0B, 0x0C: buffer.lineFeed()
        case 0x0D: buffer.carriageReturn()
        default: break
        }
    }

    /// Incremental UTF-8: hold at most three continuation bytes and emit U+FFFD
    /// for anything invalid instead of getting stuck.
    private func utf8Byte(_ byte: UInt8) {
        if utf8.isEmpty {
            switch byte {
            case 0xC2...0xDF: utf8Needed = 2
            case 0xE0...0xEF: utf8Needed = 3
            case 0xF0...0xF4: utf8Needed = 4
            default:
                buffer.put("\u{FFFD}")
                return
            }
            utf8.append(byte)
        } else if byte < 0x80 || byte > 0xBF {
            // A non-continuation byte interrupts the pending scalar. Emit
            // the replacement for the truncated sequence, then reprocess
            // this byte as a fresh lead instead of swallowing it into the
            // dead sequence.
            dropPendingUTF8()
            buffer.put("\u{FFFD}")
            utf8Byte(byte)
        } else {
            utf8.append(byte)
            if utf8.count == utf8Needed {
                if let text = String(bytes: utf8, encoding: .utf8) {
                    buffer.put(text)
                } else {
                    buffer.put("\u{FFFD}")
                }
                utf8.removeAll(keepingCapacity: true)
                utf8Needed = 0
            }
        }
    }

    // MARK: Escape

    private func escape(_ byte: UInt8) {
        state = .ground
        switch byte {
        case UInt8(ascii: "["):
            params.removeAll()
            current = nil
            privateMarker = nil
            sequenceLength = 0
            state = .csi
        case UInt8(ascii: "]"):
            startString(osc: true)
        case UInt8(ascii: "P"), UInt8(ascii: "X"), UInt8(ascii: "^"), UInt8(ascii: "_"):
            startString(osc: false)
        case UInt8(ascii: "("), UInt8(ascii: ")"), UInt8(ascii: "*"),
             UInt8(ascii: "+"), UInt8(ascii: "#"):
            state = .charset
        case UInt8(ascii: "7"): buffer.saveCursor()
        case UInt8(ascii: "8"): buffer.restoreCursor()
        case UInt8(ascii: "D"): buffer.lineFeed()
        case UInt8(ascii: "E"):
            buffer.carriageReturn()
            buffer.lineFeed()
        case UInt8(ascii: "M"): buffer.reverseIndex()
        case UInt8(ascii: "c"): buffer.reset()
        case 0x1B: state = .escape // A second ESC restarts the escape.
        default: break
        }
    }

    // MARK: CSI

    private func csi(_ byte: UInt8) {
        if byte == 0x1B {
            // ESC aborts the partial sequence and starts a fresh escape,
            // even after the sequence overflowed into `csiIgnore`.
            params.removeAll(keepingCapacity: true)
            current = nil
            privateMarker = nil
            state = .escape
            return
        }
        if state == .csiIgnore {
            if (0x40...0x7E).contains(byte) { state = .ground }
            return
        }
        sequenceLength += 1
        if sequenceLength > Self.maxSequence {
            state = .csiIgnore
            return
        }
        switch byte {
        case 0x30...0x39:
            let digit = Int(byte - 0x30)
            current = min((current ?? 0) * 10 + digit, 65535)
        case UInt8(ascii: ";"), UInt8(ascii: ":"):
            finishParameter()
        case UInt8(ascii: "?"), UInt8(ascii: ">"), UInt8(ascii: "<"), UInt8(ascii: "="):
            if current == nil && params.isEmpty { privateMarker = byte }
        case 0x20...0x2F:
            break // intermediates are not used by the supported set
        case 0x40...0x7E:
            finishParameter()
            dispatch(byte)
            state = .ground
        case 0x00...0x1F:
            break
        default:
            state = .csiIgnore
        }
    }

    private func finishParameter() {
        guard params.count < Self.maxParameters else {
            current = nil
            return
        }
        params.append(current ?? 0)
        current = nil
    }

    /// A count where an omitted or zero value means `fallback`.
    private func count(_ index: Int, _ fallback: Int = 1) -> Int {
        guard index < params.count else { return fallback }
        return params[index] == 0 ? fallback : params[index]
    }

    private func raw(_ index: Int, _ fallback: Int = 0) -> Int {
        index < params.count ? params[index] : fallback
    }

    private func dispatch(_ final: UInt8) {
        switch final {
        case UInt8(ascii: "m"): sgr()
        case UInt8(ascii: "H"), UInt8(ascii: "f"):
            buffer.setPosition(row: count(0) - 1, column: count(1) - 1)
        case UInt8(ascii: "A"): buffer.move(row: -count(0), column: 0)
        case UInt8(ascii: "B"), UInt8(ascii: "e"): buffer.move(row: count(0), column: 0)
        case UInt8(ascii: "C"), UInt8(ascii: "a"): buffer.move(row: 0, column: count(0))
        case UInt8(ascii: "D"): buffer.move(row: 0, column: -count(0))
        case UInt8(ascii: "E"): buffer.move(row: count(0), column: 0)
        case UInt8(ascii: "F"): buffer.move(row: -count(0), column: 0)
        case UInt8(ascii: "G"), UInt8(ascii: "`"): buffer.setColumn(count(0) - 1)
        case UInt8(ascii: "d"): buffer.setRow(count(0) - 1)
        case UInt8(ascii: "J"): buffer.eraseDisplay(raw(0))
        case UInt8(ascii: "K"): buffer.eraseLine(raw(0))
        case UInt8(ascii: "h"): setModes(true)
        case UInt8(ascii: "l"): setModes(false)
        case UInt8(ascii: "r"):
            buffer.setScrollRegion(top: count(0), bottom: count(1, buffer.rows))
        case UInt8(ascii: "s"): buffer.saveCursor()
        case UInt8(ascii: "u"): buffer.restoreCursor()
        case UInt8(ascii: "X"): buffer.eraseCharacters(count(0))
        case UInt8(ascii: "P"): buffer.deleteCharacters(count(0))
        case UInt8(ascii: "@"): buffer.insertCharacters(count(0))
        case UInt8(ascii: "L"): buffer.insertLines(count(0))
        case UInt8(ascii: "M"): buffer.deleteLines(count(0))
        case UInt8(ascii: "S"): buffer.scrollUp(count(0))
        case UInt8(ascii: "T"): buffer.scrollDown(count(0))
        case UInt8(ascii: "b"): buffer.repeatLast(count(0))
        case UInt8(ascii: "n"):
            // Device status report: the shell blocks on the cursor position
            // reply before it reads a line, so this is required for input.
            switch raw(0) {
            case 6: reply("\u{1B}[\(buffer.cursorRow + 1);\(buffer.cursorColumn + 1)R")
            case 5: reply("\u{1B}[0n")
            default: break
            }
        case UInt8(ascii: "c"):
            // Device attributes: VT220 class, no optional capabilities.
            reply("\u{1B}[?62;0c")
        default:
            break // Unknown CSI is consumed, never rendered.
        }
    }

    private func setModes(_ enabled: Bool) {
        let values = params.isEmpty ? [0] : params
        let isPrivate = privateMarker == UInt8(ascii: "?")
        for value in values {
            guard isPrivate else { continue }
            switch value {
            case 1, 7, 25, 47, 1047, 1048, 1049, 2004:
                if enabled { buffer.modes.insert(value) } else { buffer.modes.remove(value) }
            default:
                break
            }
            switch (value, enabled) {
            case (25, true): buffer.cursorVisible = true
            case (25, false): buffer.cursorVisible = false
            case (7, true): buffer.autowrap = true
            case (7, false): buffer.autowrap = false
            case (1049, true):
                buffer.saveCursor()
                buffer.enterAlternate(clear: true)
            case (47, true), (1047, true):
                buffer.enterAlternate(clear: false)
            case (1049, false):
                buffer.exitAlternate()
                buffer.restoreCursor()
            case (47, false), (1047, false):
                buffer.exitAlternate()
            default:
                break
            }
        }
    }

    private func sgr() {
        let values = params.isEmpty ? [0] : params
        var index = 0
        while index < values.count {
            let value = values[index]
            switch value {
            case 0: buffer.attributes = TermAttributes()
            case 1: buffer.attributes.bold = true
            case 3: buffer.attributes.italic = true
            case 4: buffer.attributes.underline = true
            case 7: buffer.attributes.inverse = true
            case 22: buffer.attributes.bold = false
            case 23: buffer.attributes.italic = false
            case 24: buffer.attributes.underline = false
            case 27: buffer.attributes.inverse = false
            case 30...37: buffer.attributes.foreground = .indexed(UInt8(value - 30))
            case 39: buffer.attributes.foreground = .defaultColor
            case 40...47: buffer.attributes.background = .indexed(UInt8(value - 40))
            case 49: buffer.attributes.background = .defaultColor
            case 90...97: buffer.attributes.foreground = .indexed(UInt8(value - 90 + 8))
            case 100...107: buffer.attributes.background = .indexed(UInt8(value - 100 + 8))
            case 38, 48:
                let foreground = value == 38
                if index + 2 < values.count && values[index + 1] == 5 {
                    let color = TermColor.indexed(UInt8(clamping: values[index + 2]))
                    if foreground { buffer.attributes.foreground = color }
                    else { buffer.attributes.background = color }
                    index += 2
                } else if index + 4 < values.count && values[index + 1] == 2 {
                    let color = TermColor.rgb(
                        UInt8(clamping: values[index + 2]),
                        UInt8(clamping: values[index + 3]),
                        UInt8(clamping: values[index + 4]))
                    if foreground { buffer.attributes.foreground = color }
                    else { buffer.attributes.background = color }
                    index += 4
                }
            default:
                break
            }
            index += 1
        }
    }

    // MARK: OSC / DCS strings

    private func startString(osc: Bool) {
        stringPayload.removeAll()
        stringOverflow = false
        stringIsOSC = osc
        state = osc ? .osc : .dcs
    }

    private func string(_ byte: UInt8) {
        switch byte {
        case 0x07 where stringIsOSC:
            finishString()
        case 0x1B:
            state = .stringEscape
        default:
            if stringPayload.count < Self.maxString {
                stringPayload.append(byte)
            } else {
                stringOverflow = true
            }
        }
    }

    private func finishString() {
        // OSC 0/2 set the session title. Everything else, including OSC 52
        // clipboard writes, is parsed and discarded: the clipboard is never
        // touched from terminal output.
        if stringIsOSC, !stringOverflow,
           let text = String(bytes: stringPayload, encoding: .utf8),
           text.hasPrefix("0;") || text.hasPrefix("2;") {
            buffer.title = String(text.dropFirst(2).prefix(256))
        }
        stringPayload.removeAll()
        stringOverflow = false
        state = .ground
    }
}
