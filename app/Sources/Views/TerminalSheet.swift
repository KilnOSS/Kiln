import AppKit
import SwiftUI

/// Interactive shell sheet: owns one `PTYSession`, renders its snapshot and
/// forwards keys and resizes. Closing the sheet closes the child.
@MainActor
struct TerminalSheet: View {
    let runtime: Runtime
    let item: Item
    /// `exec-shell` for a container, `guest-shell` for the Docker VM itself.
    var action: String = "exec-shell"
    @Environment(\.dismiss) private var dismiss
    @StateObject private var session = PTYSession()

    var body: some View {
        VStack(spacing: 0) {
            header
            Divider()
            TerminalView(
                snapshot: session.snapshot,
                onInput: { data in
                    // Typing into an ended shell must not write frames
                    // after the close frame (or into a dead pipe).
                    switch session.status {
                    case .closed, .exited, .failed: return
                    default: session.send(data)
                    }
                },
                onResize: { cols, rows in
                    // A resize settling after the shell ended must not
                    // write a frame behind the close frame.
                    switch session.status {
                    case .closed, .exited, .failed: return
                    default: session.resize(cols: cols, rows: rows)
                    }
                }
            )
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .accessibilityLabel("Terminal for \(item.name)")
            Divider()
            footer
        }
        .frame(width: 820, height: 560)
        .onAppear { session.start(runtime: runtime, id: item.key, action: action) }
        .onDisappear { session.close() }
    }

    private var header: some View {
        HStack(spacing: 10) {
            Image(systemName: "terminal")
                .font(.title3)
                .foregroundStyle(.tint)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                Text(item.name).font(.headline)
                Text("\(runtime.title) · Interactive shell")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            Label(statusTitle, systemImage: statusSymbol)
                .font(.callout)
                .foregroundStyle(statusColor)
                .accessibilityLabel("Shell status")
                .accessibilityValue(statusTitle)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    private var footer: some View {
        HStack(spacing: 10) {
            Text(hint)
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(2)
            Spacer()
            Button("Copy Screen", systemImage: "doc.on.doc") {
                let text = copyText
                guard !text.isEmpty else { return }
                let clipboard = NSPasteboard.general
                clipboard.clearContents()
                clipboard.setString(text, forType: .string)
            }
            .disabled(copyText.isEmpty)
            .keyboardShortcut("c", modifiers: [.command, .shift])
            .help("Copy visible terminal text without scrollback")
            Button("Close") {
                session.close()
                dismiss()
            }
            .keyboardShortcut(.cancelAction)
            .accessibilityHint("Closes the shell and ends the session")
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    /// Visible screen as plain text, without the blank rows below the last
    /// printed line or trailing blanks on the final (partial) line.
    private var copyText: String {
        var text = session.snapshot.text
        while let last = text.last, last == "\n" || last == " " || last == "\t" {
            text.removeLast()
        }
        return text
    }

    private var statusTitle: String {
        switch session.status {
        case .idle: "Idle"
        case .connecting: "Connecting…"
        case .running: "Connected"
        case .closed: "Closed"
        case .exited(let code): "Exited \(code)"
        case .failed(let message): message
        }
    }

    private var statusSymbol: String {
        switch session.status {
        case .running: "dot.radiowaves.left.and.right"
        case .exited, .closed: "stop.circle"
        case .failed: "exclamationmark.triangle"
        default: "arrow.triangle.2.circlepath"
        }
    }

    private var statusColor: Color {
        switch session.status {
        case .failed: .orange
        case .running: .green
        default: .secondary
        }
    }

    private var hint: String {
        switch session.status {
        case .running:
            "Type in the terminal. Resize the sheet to resize the shell. Close ends the session."
        case .exited, .closed:
            "The shell has ended. Close this sheet to return to the workspace."
        case .failed(let message):
            message
        default:
            "Starting the shell…"
        }
    }
}
