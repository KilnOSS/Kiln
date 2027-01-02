import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// Live log sheet: streams one container's logs through `LogStream`, with
/// pause/resume, clear, search, copy and a Cancel that terminates the child.
@MainActor
struct LogSheet: View {
    let runtime: Runtime
    let item: Item
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @StateObject private var stream = LogStream()
    @State private var followsTail = true
    @State private var exportError: String?
    @FocusState private var searchFocused: Bool

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            toolbar
            Divider()
            console
            Divider()
            footer
        }
        .frame(width: 760, height: 520)
        .alert("Couldn’t export logs", isPresented: Binding(
            get: { exportError != nil },
            set: { if !$0 { exportError = nil } }
        )) {
            Button("OK", role: .cancel) {}
        } message: {
            Text(exportError ?? "")
        }
        .onAppear { stream.start(runtime: runtime, item: item) }
        .onDisappear { stream.cancel() }
        .onChange(of: stream.query) { stream.searchChanged() }
    }

    private var header: some View {
        HStack(spacing: 10) {
            Image(systemName: "text.alignleft")
                .font(.title3)
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.name).font(.headline)
                Text("\(runtime.title) · \(stream.status.title)")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Text(summary)
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .accessibilityLabel("Stream statistics")
                .accessibilityValue(summary)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    private var summary: String {
        var parts = ["\(stream.lines.count) lines", bytes(stream.bytesReceived)]
        if stream.evictedLines > 0 { parts.append("\(stream.evictedLines) evicted") }
        if stream.droppedFrames > 0 { parts.append("\(stream.droppedFrames) dropped") }
        return parts.joined(separator: " · ")
    }

    private func bytes(_ count: Int) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(count), countStyle: .memory)
    }

    private var searchTerm: String {
        stream.query.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    private func exportLogs() {
        let term = searchTerm
        // Navigation tracks only the first 5,000 matches. Snapshot every matching line.
        let snapshot = term.isEmpty ? stream.copyText : stream.lines.lazy
            .map(\.text)
            .filter { $0.range(of: term, options: .caseInsensitive) != nil }
            .joined(separator: "\n")
        // Lines may have been cleared between the button being enabled
        // and the click; never offer an empty file.
        guard !snapshot.isEmpty else {
            exportError = "There are no lines to export."
            return
        }
        let text = snapshot.hasSuffix("\n") ? snapshot : snapshot + "\n"
        let panel = NSSavePanel()
        panel.title = term.isEmpty ? "Export Logs" : "Export Matching Lines"
        panel.prompt = "Export"
        panel.allowedContentTypes = [.plainText]
        // Item names are engine-supplied: keep them a single path component
        // (no separators or control characters) and bounded in length.
        let invalid = CharacterSet(charactersIn: "/:\\").union(.controlCharacters)
        var name = String(item.name.components(separatedBy: invalid)
            .joined(separator: "-").prefix(128))
        while name.first == "." { name.removeFirst() }
        if name.isEmpty { name = "kiln" }
        panel.nameFieldStringValue = name + (term.isEmpty ? "-logs.txt" : "-matches.txt")
        guard panel.runModal() == .OK, let url = panel.url else { return }
        do {
            try text.write(to: url, atomically: true, encoding: .utf8)
        } catch {
            exportError = error.localizedDescription
        }
    }

    private var toolbar: some View {
        HStack(spacing: 8) {
            Button("Find", systemImage: "magnifyingglass") {
                searchFocused = true
            }
            .labelStyle(.iconOnly)
            .keyboardShortcut("f")
            .help("Find in logs")
            TextField("Search logs", text: $stream.query)
                .textFieldStyle(.roundedBorder)
                .padding(.trailing, stream.query.isEmpty ? 0 : 22)
                .overlay(alignment: .trailing) {
                    if !stream.query.isEmpty {
                        Button("Clear search", systemImage: "xmark.circle.fill") {
                            stream.query = ""
                            searchFocused = true
                        }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.plain)
                        .foregroundStyle(.secondary)
                        .padding(.trailing, 4)
                        .help("Clear search")
                    }
                }
                .frame(minWidth: 120, maxWidth: 240)
                .onSubmit { stream.nextMatch() }
                // Esc while searching leaves the field; it must not fall
                // through to the footer's Cancel and kill the stream.
                .onExitCommand { searchFocused = false }
                .focused($searchFocused)
                .accessibilityLabel("Search logs")
                .accessibilityValue(
                    stream.query.isEmpty ? "No search"
                        : "\(stream.matchCount == 0 ? 0 : stream.matchIndex + 1) of \(stream.matchCount)")
            Text(stream.matchCount == 0 ? "0 of 0" : "\(stream.matchIndex + 1) of \(stream.matchCount)")
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .frame(minWidth: 56, alignment: .leading)
            Button {
                stream.previousMatch()
            } label: {
                Image(systemName: "chevron.up")
            }
            .disabled(stream.matchCount == 0)
            .keyboardShortcut("g", modifiers: [.command, .shift])
            .help("Previous match")
            .accessibilityLabel("Previous match")
            Button {
                stream.nextMatch()
            } label: {
                Image(systemName: "chevron.down")
            }
            .disabled(stream.matchCount == 0)
            .keyboardShortcut("g")
            .help("Next match")
            .accessibilityLabel("Next match")

            Spacer()

            Button {
                stream.togglePause()
            } label: {
                Label(stream.paused ? "Resume" : "Pause",
                      systemImage: stream.paused ? "play.fill" : "pause.fill")
            }
            .help(stream.paused ? "Resume updating the view" : "Pause the view; the stream keeps running")
            .accessibilityHint("Pausing stops updates without stopping the log stream")
            Button {
                stream.clear()
            } label: {
                Label("Clear", systemImage: "trash")
            }
            .disabled(stream.lines.isEmpty)
            .keyboardShortcut("k", modifiers: .command)
            Button {
                followsTail.toggle()
            } label: {
                Label("Follow", systemImage: followsTail ? "arrow.down.to.line" : "arrow.down.to.line.compact")
            }
            .help(followsTail ? "Stop scrolling with new lines" : "Scroll with new lines")
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 8)
    }

    private var console: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 1) {
                    ForEach(stream.lines) { line in
                        Text(line.text)
                            .font(.system(.body, design: .monospaced))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.horizontal, 8)
                            .padding(.vertical, 1)
                            // A conditional background view rather than a
                            // ternary color: non-matching lines draw nothing.
                            .background {
                                if line.id == stream.currentMatchID {
                                    Color.accentColor.opacity(0.25)
                                        .overlay(alignment: .leading) {
                                            Rectangle().fill(.tint).frame(width: 3)
                                        }
                                } else if stream.matchIDs.contains(line.id) {
                                    Color.yellow.opacity(0.18)
                                }
                            }
                            .id(line.id)
                    }
                }
                .padding(.vertical, 4)
                // One modifier for the whole console instead of one per line.
                .textSelection(.enabled)
            }
            .defaultScrollAnchor(.bottom)
            .overlay {
                if stream.lines.isEmpty {
                    Text(stream.status == .failed ? "No output" : "Waiting for output…")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }
            .accessibilityLabel("Log output")
            .accessibilityValue(
                "\(stream.lines.count) lines, \(stream.status.title)")
            .onChange(of: stream.lines.last?.id) { _, id in
                guard followsTail, !stream.paused, let id else { return }
                if reduceMotion { proxy.scrollTo(id, anchor: .bottom) }
                else { withAnimation(.easeOut(duration: 0.15)) { proxy.scrollTo(id, anchor: .bottom) } }
            }
            .onChange(of: stream.currentMatchID) { _, id in
                guard let id else { return }
                if reduceMotion { proxy.scrollTo(id, anchor: .center) }
                else { withAnimation(.easeInOut(duration: 0.2)) { proxy.scrollTo(id, anchor: .center) } }
            }
        }
    }

    private var footer: some View {
        HStack(spacing: 10) {
            if let message = stream.errorMessage {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(.orange)
                    .accessibilityHidden(true)
                Text(message)
                    .font(.callout)
                    .lineLimit(2)
                    .textSelection(.enabled)
                    .help(message)
            } else if let code = stream.exitCode {
                Text("Stream ended with status \(code).")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            } else {
                Text(stream.paused
                     ? "Paused. New lines are still buffered."
                     : "Following logs. The buffer keeps the newest 2 MiB or 10,000 lines.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Button("Copy") {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(stream.copyText, forType: .string)
            }
            .disabled(stream.lines.isEmpty)
            .keyboardShortcut("c", modifiers: [.command, .shift])
            Button(searchTerm.isEmpty ? "Export…" : "Export Matches…") {
                exportLogs()
            }
            .disabled(searchTerm.isEmpty ? stream.lines.isEmpty : stream.matchCount == 0)
            .help(searchTerm.isEmpty ? "Save all buffered lines" : "Save all lines matching the search")
            .keyboardShortcut("e", modifiers: [.command, .shift])
            Button("Cancel") {
                stream.cancel()
                dismiss()
            }
            .keyboardShortcut(.cancelAction)
            .accessibilityHint("Stops the log stream and closes this sheet")
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }
}
