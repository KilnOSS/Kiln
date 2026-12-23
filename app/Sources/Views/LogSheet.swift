import AppKit
import SwiftUI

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

    private var toolbar: some View {
        HStack(spacing: 8) {
            TextField("Search logs", text: $stream.query)
                .textFieldStyle(.roundedBorder)
                .frame(minWidth: 160, maxWidth: 240)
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
            .help("Previous match")
            .accessibilityLabel("Previous match")
            Button {
                stream.nextMatch()
            } label: {
                Image(systemName: "chevron.down")
            }
            .disabled(stream.matchCount == 0)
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
                                if stream.matchIDs.contains(line.id) {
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
