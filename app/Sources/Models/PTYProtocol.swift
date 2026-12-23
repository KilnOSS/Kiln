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
        guard !line.isEmpty,
              let object = try? JSONSerialization.jsonObject(with: line) as? [String: Any]
        else { return .ignored }
        if let raw = object["out"] as? String {
            guard let data = Data(base64Encoded: raw) else {
                return .failure("The engine sent invalid base64 output")
            }
            return .output(data)
        }
        if let exit = object["exit"] as? NSNumber {
            return .exit(exit.int32Value)
        }
        if let error = object["error"] as? String {
            return .failure(error)
        }
        return .ignored
    }
}
