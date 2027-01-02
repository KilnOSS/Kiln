import AppKit
import SwiftUI

/// Bridges the terminal snapshot into AppKit. The surface draws the last
/// immutable snapshot; it never reads the live buffer.
struct TerminalView: NSViewRepresentable {
    let snapshot: TerminalSnapshot
    let onInput: (Data) -> Void
    let onResize: (Int, Int) -> Void

    func makeNSView(context: Context) -> TerminalSurface {
        let view = TerminalSurface()
        view.onInput = onInput
        view.onResize = onResize
        view.snapshot = snapshot
        return view
    }

    func updateNSView(_ view: TerminalSurface, context: Context) {
        view.onInput = onInput
        view.onResize = onResize
        if view.snapshot != snapshot { view.snapshot = snapshot }
    }
}

/// A minimal Core Text terminal surface: monospaced grid, per-row attribute
/// runs, block cursor and direct key encoding.
final class TerminalSurface: NSView {
    var snapshot = TerminalSnapshot.empty {
        didSet {
            needsDisplay = true
            setAccessibilityValue(snapshot.text)
        }
    }
    var onInput: ((Data) -> Void)?
    var onResize: ((Int, Int) -> Void)?

    private let font = NSFont.monospacedSystemFont(ofSize: 12, weight: .regular)
    private lazy var boldFont = NSFont.monospacedSystemFont(ofSize: 12, weight: .semibold)
    private lazy var italicFont = NSFontManager.shared.convert(font, toHaveTrait: .italicFontMask)
    private let cellWidth: CGFloat
    private let cellHeight: CGFloat
    private var lastCols = 0
    private var lastRows = 0
    private var reportedOnce = false
    private var pendingResize: DispatchWorkItem?

    override var acceptsFirstResponder: Bool { true }
    override var isFlipped: Bool { true }

    override init(frame frameRect: NSRect) {
        let sample = ("M" as NSString).size(withAttributes: [.font: font])
        cellWidth = max(1, sample.width)
        cellHeight = max(1, (font.ascender - font.descender + font.leading).rounded(.up))
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.backgroundColor = NSColor.textBackgroundColor.cgColor
        setAccessibilityRole(.textArea)
        setAccessibilityLabel("Terminal")
        setAccessibilityHelp("Interactive shell. Type commands. Command-V pastes.")
        setAccessibilityValue("")
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("TerminalSurface is created in code")
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        if window == nil {
            pendingResize?.cancel()
            pendingResize = nil
            // Forget the pending size so re-adding the view re-reports it,
            // immediately rather than 50 ms later.
            lastCols = 0
            lastRows = 0
            reportedOnce = false
            return
        }
        window?.makeFirstResponder(self)
        reportSize()
    }

    override func mouseDown(with event: NSEvent) {
        window?.makeFirstResponder(self)
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        reportSize()
    }

    override func becomeFirstResponder() -> Bool {
        needsDisplay = true
        return true
    }

    override func resignFirstResponder() -> Bool {
        needsDisplay = true
        return true
    }

    private func reportSize() {
        guard window != nil, bounds.width >= 1, bounds.height >= 1 else { return }
        let cols = min(max(1, Int(bounds.width / cellWidth)), PTYProtocol.maxCols)
        let rows = min(max(1, Int(bounds.height / cellHeight)), PTYProtocol.maxRows)
        guard cols != lastCols || rows != lastRows else { return }
        lastCols = cols
        lastRows = rows
        // The first size goes out immediately (the shell may ask for its
        // size before printing a prompt); later sizes are coalesced so a
        // drag or presentation animation sends one resize for the size
        // that settles instead of one per intermediate frame size.
        pendingResize?.cancel()
        guard reportedOnce else {
            reportedOnce = true
            onResize?(cols, rows)
            return
        }
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.window != nil else { return }
            self.onResize?(cols, rows)
        }
        pendingResize = work
        DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(50), execute: work)
    }

    // MARK: Drawing

    override func draw(_ dirtyRect: NSRect) {
        NSColor.textBackgroundColor.setFill()
        bounds.fill()
        for (index, row) in snapshot.rows.enumerated() {
            let y = CGFloat(index) * cellHeight
            if y >= bounds.height || y >= dirtyRect.maxY { break }
            if y + cellHeight <= dirtyRect.minY { continue }
            draw(row: row, at: y)
        }
        drawCursor()
    }

    private func draw(row: TerminalRow, at y: CGFloat) {
        var runText = ""
        var runStartColumn = 0
        var runAttributes = row.cells.first?.attributes ?? TermAttributes()
        func flush() {
            guard !runText.isEmpty else { return }
            NSAttributedString(string: runText, attributes: attributes(for: runAttributes))
                .draw(at: NSPoint(x: CGFloat(runStartColumn) * cellWidth, y: y))
            runText = ""
        }
        for (column, cell) in row.cells.enumerated() {
            if cell.attributes != runAttributes {
                flush()
                runStartColumn = column
                runAttributes = cell.attributes
            }
            runText += cell.text
        }
        flush()
    }

    private func drawCursor() {
        guard snapshot.cursorVisible, window?.firstResponder === self else { return }
        let rect = NSRect(
            x: CGFloat(snapshot.cursorColumn) * cellWidth,
            y: CGFloat(snapshot.cursorRow) * cellHeight,
            width: cellWidth,
            height: cellHeight
        )
        NSColor.controlAccentColor.withAlphaComponent(0.55).setFill()
        NSBezierPath(rect: rect).fill()
    }

    private func attributes(for term: TermAttributes) -> [NSAttributedString.Key: Any] {
        var result: [NSAttributedString.Key: Any] = [
            .font: term.bold ? boldFont : (term.italic ? italicFont : font),
        ]
        var foreground = color(term.foreground, foreground: true)
        var background = color(term.background, foreground: false)
        if term.inverse { swap(&foreground, &background) }
        result[.foregroundColor] = foreground
        if background != .clear { result[.backgroundColor] = background }
        if term.underline { result[.underlineStyle] = NSUnderlineStyle.single.rawValue }
        return result
    }

    private func color(_ value: TermColor, foreground: Bool) -> NSColor {
        switch value {
        case .defaultColor:
            return foreground ? .textColor : .clear
        case .rgb(let r, let g, let b):
            return NSColor(srgbRed: CGFloat(r) / 255, green: CGFloat(g) / 255,
                           blue: CGFloat(b) / 255, alpha: 1)
        case .indexed(let index):
            return Self.palette(index)
        }
    }

    /// ANSI 16, the 6x6x6 cube and the grayscale ramp.
    static func palette(_ index: UInt8) -> NSColor {
        let base: [NSColor] = [
            .black, .systemRed, .systemGreen, .systemYellow,
            .systemBlue, .magenta, .systemCyan, .lightGray,
            .darkGray, .systemRed, .systemGreen, .systemYellow,
            .systemBlue, .magenta, .systemCyan, .white,
        ]
        switch index {
        case 0...15:
            return base[Int(index)]
        case 16...231:
            let value = Int(index) - 16
            func component(_ c: Int) -> CGFloat {
                CGFloat(c == 0 ? 0 : 55 + c * 40) / 255
            }
            return NSColor(srgbRed: component(value / 36),
                           green: component((value / 6) % 6),
                           blue: component(value % 6), alpha: 1)
        default:
            let level = CGFloat(8 + (Int(index) - 232) * 10) / 255
            return NSColor(srgbRed: level, green: level, blue: level, alpha: 1)
        }
    }

    // MARK: Input

    override func keyDown(with event: NSEvent) {
        if let bytes = TerminalKeys.bytes(
            for: event, applicationCursorKeys: snapshot.applicationCursorKeys) {
            onInput?(bytes)
        } else {
            super.keyDown(with: event)
        }
    }

    override func performKeyEquivalent(with event: NSEvent) -> Bool {
        let flags = event.modifierFlags.intersection(.deviceIndependentFlagsMask)
        if flags == .command, event.charactersIgnoringModifiers == "v" {
            if let text = NSPasteboard.general.string(forType: .string) {
                onInput?(TerminalKeys.paste(text, bracketed: snapshot.bracketedPaste))
            }
            return true
        }
        return super.performKeyEquivalent(with: event)
    }
}
