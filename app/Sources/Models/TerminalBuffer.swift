import Foundation

/// A terminal color: the default, one palette index, or truecolor.
enum TermColor: Equatable, Sendable {
    case defaultColor
    case indexed(UInt8)
    case rgb(UInt8, UInt8, UInt8)
}

/// Graphic attributes carried by each cell.
struct TermAttributes: Equatable, Sendable {
    var foreground: TermColor = .defaultColor
    var background: TermColor = .defaultColor
    var bold = false
    var italic = false
    var underline = false
    var inverse = false
}

struct TermCell: Equatable, Sendable {
    var text = " "
    var attributes = TermAttributes()
}

/// One immutable row. Rows are value types, so a snapshot shares unchanged
/// rows with the live buffer instead of copying every cell.
struct TerminalRow: Equatable, Sendable {
    var cells: [TermCell]

    /// Row text with trailing blanks removed (the common display/copy form).
    var text: String {
        // Skip the trailing blank cells entirely instead of joining every
        // cell into an intermediate array and trimming it afterwards.
        var last = cells.count - 1
        while last >= 0 && cells[last].text == " " { last -= 1 }
        guard last >= 0 else { return "" }
        var result = String()
        result.reserveCapacity(last + 1)
        for index in 0...last {
            result.append(cells[index].text)
        }
        while result.last == " " { result.removeLast() }
        return result
    }
}

/// Immutable hand-off from the parser thread to the view. The view never
/// reads the live buffer.
struct TerminalSnapshot: Equatable, Sendable {
    var rows: [TerminalRow] = []
    var cursorRow = 0
    var cursorColumn = 0
    var cursorVisible = true
    var columns = 80
    var scrollbackLines = 0
    var title: String?
    var applicationCursorKeys = false
    var bracketedPaste = false

    static let empty = TerminalSnapshot()

    /// Plain text of the screen, used for accessibility and copy.
    var text: String {
        if rows.isEmpty { return "" }
        var result = String()
        result.reserveCapacity(rows.count * (columns + 1))
        for (index, row) in rows.enumerated() {
            if index > 0 { result.append("\n") }
            result.append(row.text)
        }
        return result
    }
}

/// Bounded character grid with cursor, scroll region, SGR attributes and a
/// primary/alternate screen pair. Every row is exactly `columns` cells and the
/// scrollback ring is capped by lines *and* approximate bytes, so a `yes`
/// stream cannot grow memory without bound.
final class TerminalBuffer {
    static let defaultScrollbackLines = 10_000
    static let defaultScrollbackBytes = 2 * 1024 * 1024

    private(set) var columns: Int
    private(set) var rows: Int
    private(set) var grid: [[TermCell]]
    private(set) var cursorRow = 0
    private(set) var cursorColumn = 0
    private(set) var scrollTop = 0
    private(set) var scrollBottom: Int
    private(set) var wrapPending = false
    private var scrollbackStorage: [TerminalRow] = []
    private var scrollbackByteCounts: [Int] = []
    private var scrollbackHead = 0
    private(set) var scrollbackBytes = 0

    /// Retained scrollback rows, oldest first. Backed by a head-indexed
    /// buffer so eviction is O(1) instead of shifting the whole array.
    var scrollback: [TerminalRow] {
        scrollbackHead == 0
            ? scrollbackStorage
            : Array(scrollbackStorage[scrollbackHead...])
    }

    private var scrollbackCount: Int { scrollbackStorage.count - scrollbackHead }

    var attributes = TermAttributes()
    var autowrap = true
    var cursorVisible = true
    var bellCount = 0
    var title: String?
    var modes: Set<Int> = []

    var scrollbackLineLimit = TerminalBuffer.defaultScrollbackLines
    var scrollbackByteLimit = TerminalBuffer.defaultScrollbackBytes

    private var savedRow = 0
    private var savedColumn = 0
    private var savedAttributes = TermAttributes()
    private var savedWrap = false
    private var primary: (grid: [[TermCell]], row: Int, column: Int,
                         scrollTop: Int, scrollBottom: Int, wrap: Bool)?
    private var onAlternate = false
    private var lastPrinted = " "

    init(columns: Int = 80, rows: Int = 24) {
        // Same bounds as `resize`, so the grid can never be allocated at a
        // size the wire protocol would reject.
        let columns = min(max(1, columns), PTYProtocol.maxCols)
        let rows = min(max(1, rows), PTYProtocol.maxRows)
        self.columns = columns
        self.rows = rows
        self.scrollBottom = rows - 1
        self.grid = (0..<rows).map { _ in
            Array(repeating: TermCell(), count: columns)
        }
    }

    private func blank() -> TermCell {
        TermCell(text: " ", attributes: TermAttributes(background: attributes.background))
    }

    private func blankRow() -> [TermCell] {
        Array(repeating: blank(), count: columns)
    }

    // MARK: Printing

    /// Reusable single-character strings for the printable ASCII range. Shared
    /// with the parser so bulk runs do not construct a String per byte.
    static let asciiText: [String] = (0x20...0x7E).map { String(UnicodeScalar($0)) }

    /// Write a run of printable ASCII bytes in one call without going through
    /// `put` for every character. The cursor, pending-wrap and scroll behavior
    /// are identical to calling `put` once per byte, including the autowrap-off
    /// case where the last column is overwritten.
    func putASCII(_ bytes: UnsafeBufferPointer<UInt8>, from start: Int, to end: Int) {
        guard start < end else { return }
        let table = Self.asciiText
        let attrs = attributes
        var index = start
        while index < end {
            if wrapPending && autowrap {
                wrapPending = false
                cursorColumn = 0
                lineFeed()
            }
            let room = columns - cursorColumn
            let chunk = min(end - index, room)
            let row = cursorRow
            let column = cursorColumn
            grid[row].withUnsafeMutableBufferPointer { cells in
                for offset in 0..<chunk {
                    let text = table[Int(bytes[index + offset]) - 0x20]
                    cells[column + offset] = TermCell(text: text, attributes: attrs)
                }
            }
            lastPrinted = table[Int(bytes[index + chunk - 1]) - 0x20]
            index += chunk
            if column + chunk >= columns {
                cursorColumn = columns - 1
                if autowrap { wrapPending = true }
            } else {
                cursorColumn = column + chunk
            }
        }
    }

    func put(_ text: String) {
        guard !text.isEmpty else { return }
        if wrapPending && autowrap {
            wrapPending = false
            cursorColumn = 0
            lineFeed()
        }
        grid[cursorRow][cursorColumn] = TermCell(text: text, attributes: attributes)
        lastPrinted = text
        if cursorColumn >= columns - 1 {
            if autowrap { wrapPending = true }
        } else {
            cursorColumn += 1
        }
    }

    func repeatLast(_ count: Int) {
        guard count > 0 else { return }
        for _ in 0..<min(count, columns * rows) {
            put(lastPrinted)
        }
    }

    // MARK: C0 controls

    func carriageReturn() {
        cursorColumn = 0
        wrapPending = false
    }

    func lineFeed() {
        wrapPending = false
        if cursorRow == scrollBottom {
            scrollUp(1)
        } else if cursorRow < rows - 1 {
            cursorRow += 1
        }
    }

    func reverseIndex() {
        wrapPending = false
        if cursorRow == scrollTop {
            scrollDown(1)
        } else if cursorRow > 0 {
            cursorRow -= 1
        }
    }

    func backspace() {
        wrapPending = false
        if cursorColumn > 0 { cursorColumn -= 1 }
    }

    func tab() {
        guard columns > 0 else { return }
        var next = (cursorColumn / 8 + 1) * 8
        if next >= columns { next = columns - 1 }
        cursorColumn = next
    }

    // MARK: Cursor

    func move(row deltaRow: Int, column deltaColumn: Int) {
        wrapPending = false
        cursorRow = min(max(0, cursorRow + deltaRow), rows - 1)
        cursorColumn = min(max(0, cursorColumn + deltaColumn), columns - 1)
    }

    func setPosition(row: Int, column: Int) {
        wrapPending = false
        cursorRow = min(max(0, row), rows - 1)
        cursorColumn = min(max(0, column), columns - 1)
    }

    func setColumn(_ column: Int) {
        wrapPending = false
        cursorColumn = min(max(0, column), columns - 1)
    }

    func setRow(_ row: Int) {
        wrapPending = false
        cursorRow = min(max(0, row), rows - 1)
    }

    func saveCursor() {
        savedRow = cursorRow
        savedColumn = cursorColumn
        savedAttributes = attributes
        savedWrap = wrapPending
    }

    func restoreCursor() {
        cursorRow = min(savedRow, rows - 1)
        cursorColumn = min(savedColumn, columns - 1)
        attributes = savedAttributes
        wrapPending = savedWrap
    }

    // MARK: Erase and edit

    func eraseLine(_ mode: Int) {
        let range: ClosedRange<Int>?
        switch mode {
        case 0: range = cursorColumn...(columns - 1)
        case 1: range = 0...cursorColumn
        case 2: range = 0...(columns - 1)
        default: range = nil
        }
        if let range, range.lowerBound <= range.upperBound {
            for column in range { grid[cursorRow][column] = blank() }
        }
        wrapPending = false
    }

    func eraseDisplay(_ mode: Int) {
        switch mode {
        case 0:
            eraseLine(0)
            if cursorRow + 1 < rows {
                for row in (cursorRow + 1)..<rows {
                    grid[row] = blankRow()
                }
            }
        case 1:
            eraseLine(1)
            for row in 0..<cursorRow { grid[row] = blankRow() }
        case 2:
            for row in 0..<rows { grid[row] = blankRow() }
        case 3:
            clearScrollback()
        default:
            break
        }
        wrapPending = false
    }

    func insertCharacters(_ count: Int) {
        let count = min(max(1, count), columns - cursorColumn)
        let blanks = Array(repeating: blank(), count: count)
        grid[cursorRow].insert(contentsOf: blanks, at: cursorColumn)
        grid[cursorRow].removeLast(count)
    }

    func deleteCharacters(_ count: Int) {
        let count = min(max(1, count), columns - cursorColumn)
        grid[cursorRow].removeSubrange(cursorColumn..<(cursorColumn + count))
        grid[cursorRow].append(contentsOf: Array(repeating: blank(), count: count))
    }

    func eraseCharacters(_ count: Int) {
        let count = min(max(1, count), columns - cursorColumn)
        for column in cursorColumn..<(cursorColumn + count) {
            grid[cursorRow][column] = blank()
        }
    }

    // MARK: Scrolling

    func setScrollRegion(top: Int, bottom: Int) {
        let top = top - 1
        let bottom = bottom - 1
        if top < 0 || bottom >= rows || top >= bottom {
            scrollTop = 0
            scrollBottom = rows - 1
        } else {
            scrollTop = top
            scrollBottom = bottom
        }
        setPosition(row: 0, column: 0)
    }

    /// Scroll the region up (content moves up, blank line at the bottom). A
    /// line leaving a region that starts at row 0 is a full terminal line and
    /// goes into scrollback; a line leaving a sub-region is discarded.
    func scrollUp(_ count: Int) {
        let height = scrollBottom - scrollTop + 1
        for _ in 0..<min(max(1, count), height) {
            let removed = grid.remove(at: scrollTop)
            if scrollTop == 0 && !onAlternate { pushScrollback(removed) }
            grid.insert(blankRow(), at: scrollBottom)
        }
    }

    func scrollDown(_ count: Int) {
        let height = scrollBottom - scrollTop + 1
        for _ in 0..<min(max(1, count), height) {
            grid.remove(at: scrollBottom)
            grid.insert(blankRow(), at: scrollTop)
        }
    }

    func insertLines(_ count: Int) {
        guard (scrollTop...scrollBottom).contains(cursorRow) else { return }
        for _ in 0..<min(max(1, count), scrollBottom - cursorRow + 1) {
            grid.remove(at: scrollBottom)
            grid.insert(blankRow(), at: cursorRow)
        }
    }

    func deleteLines(_ count: Int) {
        guard (scrollTop...scrollBottom).contains(cursorRow) else { return }
        for _ in 0..<min(max(1, count), scrollBottom - cursorRow + 1) {
            grid.remove(at: cursorRow)
            grid.insert(blankRow(), at: scrollBottom)
        }
    }

    private func pushScrollback(_ row: [TermCell]) {
        let entry = TerminalRow(cells: row)
        let bytes = entry.cells.reduce(0) { $0 + $1.text.utf8.count + 24 }
        scrollbackStorage.append(entry)
        scrollbackByteCounts.append(bytes)
        scrollbackBytes += bytes
        while scrollbackCount > scrollbackLineLimit
            || (scrollbackBytes > scrollbackByteLimit && scrollbackCount > 1) {
            scrollbackBytes -= scrollbackByteCounts[scrollbackHead]
            scrollbackHead += 1
        }
        // Reclaim the dead prefix once it dominates, keeping eviction O(1)
        // amortized without letting the backing array grow unboundedly.
        if scrollbackHead > 1024 && scrollbackHead * 2 > scrollbackStorage.count {
            scrollbackStorage.removeFirst(scrollbackHead)
            scrollbackByteCounts.removeFirst(scrollbackHead)
            scrollbackHead = 0
        }
    }

    private func clearScrollback() {
        scrollbackStorage.removeAll()
        scrollbackByteCounts.removeAll()
        scrollbackHead = 0
        scrollbackBytes = 0
    }

    // MARK: Alternate screen

    func enterAlternate(clear: Bool) {
        guard !onAlternate else { return }
        primary = (grid, cursorRow, cursorColumn, scrollTop, scrollBottom, wrapPending)
        onAlternate = true
        grid = (0..<rows).map { _ in blankRow() }
        cursorRow = 0
        cursorColumn = 0
        scrollTop = 0
        scrollBottom = rows - 1
        wrapPending = false
        if !clear { /* fresh grid already blank; kept for clarity */ }
    }

    func exitAlternate() {
        guard onAlternate, let saved = primary else { return }
        grid = saved.grid
        cursorRow = min(saved.row, rows - 1)
        cursorColumn = min(saved.column, columns - 1)
        scrollTop = min(saved.scrollTop, rows - 1)
        scrollBottom = min(saved.scrollBottom, rows - 1)
        wrapPending = saved.wrap
        primary = nil
        onAlternate = false
    }

    // MARK: Resize and reset

    /// No reflow: rows are truncated or padded, the cursor and region are
    /// clamped. Reflow is a documented later feature.
    /// Truncate or pad a grid to the given size without reflow.
    private func resizedGrid(_ source: [[TermCell]], columns newColumns: Int,
                             rows newRows: Int) -> [[TermCell]] {
        var source = source
        for index in source.indices {
            if source[index].count > newColumns {
                source[index].removeLast(source[index].count - newColumns)
            } else if source[index].count < newColumns {
                source[index].append(contentsOf: Array(
                    repeating: TermCell(), count: newColumns - source[index].count))
            }
        }
        if source.count > newRows {
            source.removeLast(source.count - newRows)
        } else if source.count < newRows {
            source.append(contentsOf: (source.count..<newRows).map { _ in
                Array(repeating: TermCell(), count: newColumns)
            })
        }
        return source
    }

    func resize(columns newColumns: Int, rows newRows: Int) {
        let newColumns = min(max(1, newColumns), PTYProtocol.maxCols)
        let newRows = min(max(1, newRows), PTYProtocol.maxRows)
        grid = resizedGrid(grid, columns: newColumns, rows: newRows)
        // The saved primary grid must follow the same size, or returning
        // from the alternate screen would restore a grid whose dimensions
        // no longer match `rows`/`columns` and later prints could trap.
        if var saved = primary {
            saved.grid = resizedGrid(saved.grid, columns: newColumns, rows: newRows)
            primary = saved
        }
        columns = newColumns
        rows = newRows
        cursorRow = min(cursorRow, rows - 1)
        cursorColumn = min(cursorColumn, columns - 1)
        scrollTop = min(scrollTop, rows - 1)
        scrollBottom = min(max(scrollBottom, scrollTop), rows - 1)
        wrapPending = false
    }

    func reset() {
        attributes = TermAttributes()
        modes = []
        autowrap = true
        cursorVisible = true
        scrollTop = 0
        scrollBottom = rows - 1
        cursorRow = 0
        cursorColumn = 0
        wrapPending = false
        grid = (0..<rows).map { _ in blankRow() }
        clearScrollback()
        primary = nil
        onAlternate = false
    }

    // MARK: Snapshot

    func snapshot() -> TerminalSnapshot {
        TerminalSnapshot(
            rows: grid.map { TerminalRow(cells: $0) },
            cursorRow: cursorRow,
            cursorColumn: cursorColumn,
            cursorVisible: cursorVisible,
            columns: columns,
            scrollbackLines: scrollbackCount,
            title: title,
            applicationCursorKeys: modes.contains(1),
            bracketedPaste: modes.contains(2004)
        )
    }
}
