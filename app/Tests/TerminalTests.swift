import Foundation

/// Pure unit tests for the terminal wire protocol and VT parser. Compiled with
/// the matching model sources:
///
///     swiftc -O -parse-as-library app/Sources/Models/PTYProtocol.swift \
///       app/Sources/Models/TerminalBuffer.swift app/Sources/Models/VTParser.swift \
///       app/Tests/TerminalTests.swift -o .build/terminal-tests
///
/// No AppKit, no runtime and no network: every case is bytes in, rows out.
@main
struct TerminalTests {
    static func main() {
        protocolFrames()
        base64RoundTrip()
        resizeValidation()
        parserCases()
        incrementalParsing()
        dataParsing()
        print("Terminal tests passed")
    }

    // MARK: Helpers

    static func check(_ condition: Bool, _ message: String,
                      line: UInt = #line) {
        precondition(condition, "line \(line): \(message)")
    }

    static func parser(columns: Int, rows: Int) -> VTParser {
        VTParser(buffer: TerminalBuffer(columns: columns, rows: rows))
    }

    static func feed(_ parser: VTParser, _ text: String) {
        parser.feed(Array(text.utf8))
    }

    static func screen(_ parser: VTParser) -> [String] {
        parser.buffer.snapshot().rows.map(\.text)
    }

    // MARK: Protocol

    static func outputFrame(_ data: Data) -> Data {
        Data("{\"out\":\"\(data.base64EncodedString())\"}".utf8)
    }

    static func protocolFrames() {
        let raw = Data([0x68, 0x69, 0x0D, 0x0A, 0xFF])
        let line = PTYProtocol.encode(.data(raw))
        check(line.last == 0x0A, "input frame ends with a newline")
        check(String(decoding: line.dropLast(), as: UTF8.self)
              == "{\"in\":\"\(raw.base64EncodedString())\"}", "input frame carries base64")
        check(PTYProtocol.decode(outputFrame(raw)) == .output(raw), "data round trips")

        check(PTYProtocol.decode(Data(#"{"exit":0}"#.utf8)) == .exit(0), "exit 0")
        check(PTYProtocol.decode(Data(#"{"exit":130}"#.utf8)) == .exit(130), "exit 130")
        check(PTYProtocol.decode(Data(#"{"error":"boom"}"#.utf8)) == .failure("boom"), "error frame")
        check(PTYProtocol.decode(Data(#"{"future":1}"#.utf8)) == .ignored, "unknown frame ignored")
        check(PTYProtocol.decode(Data("not json".utf8)) == .ignored, "malformed line ignored")
        check(PTYProtocol.decode(Data(#"{"out":"!!!"}"#.utf8))
              == .failure("The engine sent invalid base64 output"), "bad base64 fails")
        check(PTYProtocol.decode(Data(#"{"out":"aGk=","out":"!!!"}"#.utf8))
              == .output(Data(raw.prefix(2))), "first duplicate output key wins")
        check(PTYProtocol.decode(Data(#"{"out":"aGk=","out":123}"#.utf8))
              == .output(Data(raw.prefix(2))), "duplicate values are ignored")
        check(PTYProtocol.decode(Data("{\"\u{FEFF}out\":\"aGk=\"}".utf8)) == .ignored,
              "BOM-prefixed keys are distinct from protocol keys")

        // Decoding a slice of a larger read buffer matches decoding the line.
        let frame = outputFrame(raw)
        let buffer = Data([0x0A]) + frame + Data([0x0A])
        let slice = buffer.withUnsafeBytes { rawBuffer -> PTYEvent in
            let base = rawBuffer.bindMemory(to: UInt8.self).baseAddress!
            let bytes = UnsafeBufferPointer(start: base, count: rawBuffer.count)
            return PTYProtocol.decode(bytes, from: 1, to: 1 + frame.count)
        }
        check(slice == .output(raw), "slice decode matches whole line")
    }

    static func base64RoundTrip() {
        let all = Data((0...255).map { UInt8($0) })
        for length in 0...all.count {
            let slice = Data(all.prefix(length))
            check(PTYProtocol.decode(outputFrame(slice)) == .output(slice),
                  "length \(length)")
        }
        check(PTYProtocol.encode(.close) == Data(#"{"close":true}"#.utf8) + Data([0x0A]),
              "close frame")
    }

    static func resizeValidation() {
        check(PTYProtocol.clamp(cols: 0, rows: 0) == (1, 1), "zero clamps to one")
        check(PTYProtocol.clamp(cols: 9999, rows: 9999) == (500, 200), "oversize clamps")
        check(PTYProtocol.clamp(cols: 120, rows: 32) == (120, 32), "valid size kept")
        let line = PTYProtocol.encode(.resize(cols: 9999, rows: 0))
        check(String(decoding: line, as: UTF8.self)
              == "{\"resize\":{\"cols\":500,\"rows\":1}}\n", "resize encodes clamped")
    }

    // MARK: Parser fixtures

    static func expect(_ input: String, size: (Int, Int), rows: [String],
                       cursor: (Int, Int)? = nil) {
        let parser = TerminalTests.parser(columns: size.0, rows: size.1)
        feed(parser, input)
        check(screen(parser) == rows, "\(rows) != \(screen(parser))")
        if let cursor {
            let snapshot = parser.buffer.snapshot()
            check((snapshot.cursorRow, snapshot.cursorColumn) == cursor,
                  "cursor \(cursor) != \((snapshot.cursorRow, snapshot.cursorColumn))")
        }
    }

    static func parserCases() {
        expect("ab\r\ncd", size: (8, 3), rows: ["ab", "cd", ""], cursor: (1, 2))
        expect("ab\ncd", size: (8, 2), rows: ["ab", "  cd"], cursor: (1, 4))
        expect("12345\rXY", size: (8, 1), rows: ["XY345"], cursor: (0, 2))
        expect("abc\u{08}X", size: (8, 1), rows: ["abX"], cursor: (0, 3))
        expect("abcdef\u{1B}[3G\u{1B}[K", size: (8, 1), rows: ["ab"], cursor: (0, 2))
        expect("\u{1B}[2;3HAB", size: (8, 3), rows: ["", "  AB", ""], cursor: (1, 4))
        expect("\u{1B}[2;3r\u{1B}[3;1HA\r\nB\r\nC", size: (6, 4),
               rows: ["", "B", "C", ""], cursor: (2, 1))
        expect("abcdX", size: (4, 2), rows: ["abcd", "X"], cursor: (1, 1))
        expect("\u{1B}[?7labcdX", size: (4, 1), rows: ["abcX"], cursor: (0, 3))
        expect("main\u{1B}[?1049h\u{1B}[2J\u{1B}[Halt\u{1B}[?1049l",
               size: (5, 2), rows: ["main", ""], cursor: (0, 4))
        expect("A\u{1B}[1$mB", size: (8, 1), rows: ["AB"], cursor: (0, 2))

        let colored = self.parser(columns: 12, rows: 1)
        feed(colored, "\u{1B}[31mred\u{1B}[0m normal")
        check(screen(colored) == ["red normal"], "SGR text")
        let cell = colored.buffer.grid[0][0]
        check(cell.attributes.foreground == .indexed(1), "SGR sets red")
        check(colored.buffer.grid[0][3].attributes.foreground == .defaultColor, "SGR reset")

        let truecolor = self.parser(columns: 4, rows: 1)
        feed(truecolor, "\u{1B}[38;5;196mX\u{1B}[38;2;1;2;3mY\u{1B}[0m")
        check(truecolor.buffer.grid[0][0].attributes.foreground == .indexed(196), "256 color")
        check(truecolor.buffer.grid[0][1].attributes.foreground == .rgb(1, 2, 3), "truecolor")

        let titled = self.parser(columns: 8, rows: 1)
        feed(titled, "\u{1B}]0;t\u{7}\u{1B}]52;c;SGVsbG8=\u{7}X")
        check(screen(titled) == ["X"], "OSC 52 writes nothing")
        check(titled.buffer.title == "t", "OSC 0 sets the title")

        let scrolled = self.parser(columns: 4, rows: 2)
        feed(scrolled, "a\r\nb\r\nc")
        check(screen(scrolled) == ["b", "c"], "scroll keeps the screen exact")
        check(scrolled.buffer.scrollback.count == 1, "evicted line goes to scrollback")

        let capped = self.parser(columns: 4, rows: 2)
        capped.buffer.scrollbackLineLimit = 2
        capped.buffer.scrollbackByteLimit = .max
        feed(capped, "1\r\n2\r\n3\r\n4\r\n5")
        check(capped.buffer.scrollback.count == 2, "scrollback line cap holds")
        check(capped.buffer.scrollback.map(\.text) == ["2", "3"],
              "scrollback evicts oldest lines in order")

        // The shell blocks on the cursor-position reply before reading a line.
        let dsr = self.parser(columns: 8, rows: 3)
        feed(dsr, "\u{1B}[2;3H\u{1B}[6n")
        check(dsr.takeReplies() == [Data("\u{1B}[2;3R".utf8)],
              "DSR replies with the cursor position")
        check(dsr.takeReplies().isEmpty, "replies are drained once")
    }

    /// Every fixture above also parses one byte at a time, proving incremental
    /// state handling (including UTF-8 split across chunks).
    static func dataParsing() {
        let output = parser(columns: 110, rows: 1)
        let printable = Array(UInt8(0x20)...0x7E)
        let frame = Data([0, 0] + printable + [0x7F, 0xE4])
        output.feed(frame.dropFirst(2))
        output.feed(Data())
        output.feed(Data([0xB8, 0xAD, 0xE2]))
        output.feed(Data("Xé🙂".utf8))
        check(screen(output) == [String(decoding: printable, as: UTF8.self) + "中Xé🙂"],
              "sliced Data preserves ASCII, skips DEL and resets interrupted UTF-8")
    }

    static func incrementalParsing() {
        let input = "ab\u{1B}[31mcd\u{1B}[0m\r\ne\u{1B}[2;3Hf"
        let whole = parser(columns: 10, rows: 4)
        feed(whole, input)
        let split = parser(columns: 10, rows: 4)
        for byte in Array(input.utf8) {
            split.feed([byte])
        }
        check(screen(whole) == screen(split), "byte-by-byte matches whole input")
        check(whole.buffer.snapshot() == split.buffer.snapshot(), "full snapshot matches")

        let utf8 = parser(columns: 4, rows: 1)
        utf8.feed([0xE4, 0xB8])
        utf8.feed([0xAD] + Array("X".utf8))
        check(screen(utf8) == ["中X"], "split UTF-8 scalar")
    }
}
