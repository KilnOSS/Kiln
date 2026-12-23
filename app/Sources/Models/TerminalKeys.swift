import AppKit
import Foundation

/// Maps an AppKit key event to the bytes a terminal would send. It never runs
/// a local command: Ctrl-C is byte 0x03 for the remote shell, not a signal to
/// the app. Command chords return nil so the view can own copy/paste.
enum TerminalKeys {
    static func bytes(for event: NSEvent, applicationCursorKeys: Bool) -> Data? {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        if flags.contains(.command) { return nil }
        let shift = flags.contains(.shift)
        let option = flags.contains(.option)
        let control = flags.contains(.control)

        if control, let scalars = event.charactersIgnoringModifiers?.unicodeScalars,
           let scalar = scalars.first {
            switch scalar.value {
            case 0x61...0x7A: return Data([UInt8(scalar.value - 0x60)]) // Ctrl-A..Ctrl-Z
            case 0x20, 0x40: return Data([0x00])                         // Ctrl-Space / Ctrl-@
            case 0x5B: return Data([0x1B])
            case 0x5C: return Data([0x1C])
            case 0x5D: return Data([0x1D])
            case 0x5E: return Data([0x1E])
            case 0x5F: return Data([0x1F])
            default: break
            }
        }

        // xterm modifier parameter: 1 + shift(1) + alt(2) + control(4).
        let modifier = 1 + (shift ? 1 : 0) + (option ? 2 : 0) + (control ? 4 : 0)
        func cursor(_ letter: Character) -> Data {
            if modifier > 1 { return Data("\u{1B}[1;\(modifier)\(letter)".utf8) }
            return applicationCursorKeys
                ? Data("\u{1B}O\(letter)".utf8)
                : Data("\u{1B}[\(letter)".utf8)
        }

        switch event.keyCode {
        case 36, 76: return Data([0x0D])
        case 48: return shift ? Data("\u{1B}[Z".utf8) : Data([0x09])
        case 51: return control ? Data([0x08]) : Data([0x7F])
        case 53: return Data([0x1B])
        case 123: return cursor("D")
        case 124: return cursor("C")
        case 125: return cursor("B")
        case 126: return cursor("A")
        case 115:
            if modifier > 1 { return Data("\u{1B}[1;\(modifier)H".utf8) }
            return applicationCursorKeys ? Data("\u{1B}OH".utf8) : Data("\u{1B}[H".utf8)
        case 119:
            if modifier > 1 { return Data("\u{1B}[1;\(modifier)F".utf8) }
            return applicationCursorKeys ? Data("\u{1B}OF".utf8) : Data("\u{1B}[F".utf8)
        case 116: return Data("\u{1B}[5\(modifier > 1 ? ";\(modifier)" : "")~".utf8)
        case 121: return Data("\u{1B}[6\(modifier > 1 ? ";\(modifier)" : "")~".utf8)
        case 117: return Data("\u{1B}[3~".utf8)
        case 114: return Data("\u{1B}[2~".utf8) // Insert
        case 122, 120, 99, 118:
            let letter: Character = [122: "P", 120: "Q", 99: "R", 118: "S"][event.keyCode] ?? "P"
            return modifier > 1
                ? Data("\u{1B}[1;\(modifier)\(letter)".utf8)
                : Data("\u{1B}O\(letter)".utf8)
        case 96, 97, 98, 100, 101, 109, 103, 111:
            let codes: [UInt16: Int] = [96: 15, 97: 17, 98: 18, 100: 19,
                                       101: 20, 109: 21, 103: 23, 111: 24]
            let code = codes[event.keyCode] ?? 15
            return Data("\u{1B}[\(code)\(modifier > 1 ? ";\(modifier)" : "")~".utf8)
        default:
            break
        }

        guard let characters = event.characters, !characters.isEmpty else { return nil }
        var data = Data()
        if option { data.append(0x1B) }
        data.append(contentsOf: characters.utf8)
        return data
    }

    /// Sanitize pasted text: strip NUL, ESC and C1 controls so a paste can never
    /// inject its own escape sequences, normalize line endings to LF and cap
    /// the payload.
    static func paste(_ text: String, bracketed: Bool, limit: Int = 1024 * 1024) -> Data {
        var clean = ""
        for scalar in text.unicodeScalars.prefix(limit) {
            switch scalar.value {
            case 0x00, 0x1B, 0x80...0x9F: continue
            case 0x0D: clean.append("\n")
            default: clean.unicodeScalars.append(scalar)
            }
        }
        if bracketed {
            return Data("\u{1B}[200~\(clean)\u{1B}[201~".utf8)
        }
        let lines = clean.split(separator: "\n", omittingEmptySubsequences: false)
        return Data(lines.joined(separator: "\r").utf8)
    }
}
