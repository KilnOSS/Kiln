import SwiftUI

/// The ⌘K surface. It is presented as a sheet so it stays native, modal and
/// accessible. Search runs only while this view exists; nothing polls.
struct CommandPalette: View {
    let context: CommandContext
    let onRun: (CommandInvocation) -> Void

    @State private var query = ""
    @State private var highlighted: CommandID?
    @FocusState private var searchFocused: Bool
    @Environment(\.dismiss) private var dismiss
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.accessibilityDifferentiateWithoutColor) private var differentiateWithoutColor

    private var commands: [ResolvedCommand] {
        CommandSearch.results(
            query: query,
            descriptors: CommandCatalog.commands(on: .palette, subject: context.subject),
            context: context
        )
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                TextField("Search commands", text: $query)
                    .textFieldStyle(.plain)
                    .font(.title3)
                    .focused($searchFocused)
                    .onSubmit { runHighlighted() }
                    .accessibilityLabel("Search commands")
                    .accessibilityHint(
                        "Type to filter. Use Up and Down to choose, Return to run, Escape to close."
                    )
            }
            .padding(12)

            Divider()

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(commands) { command in
                            CommandPaletteRow(
                                command: command,
                                context: context,
                                highlighted: command.id == highlighted,
                                differentiateWithoutColor: differentiateWithoutColor,
                                onHover: { highlighted = command.id },
                                onRun: { run(command) }
                            )
                            .id(command.id)
                        }
                    }
                }
                .onChange(of: highlighted) { _, id in
                    guard let id else { return }
                    if reduceMotion {
                        proxy.scrollTo(id, anchor: .center)
                    } else {
                        withAnimation { proxy.scrollTo(id, anchor: .center) }
                    }
                }
            }

            Divider()
            footer
        }
        .frame(width: 560, height: 420)
        .onAppear {
            searchFocused = true
            highlighted = commands.first(where: \.isAvailable)?.id ?? commands.first?.id
            announce()
        }
        .onChange(of: query) { _, _ in
            highlighted = commands.first(where: \.isAvailable)?.id ?? commands.first?.id
        }
        .onKeyPress(.downArrow) { move(1); return .handled }
        .onKeyPress(.upArrow) { move(-1); return .handled }
        .onKeyPress("k", phases: .down) { press in
            guard press.modifiers.contains(.command) else { return .ignored }
            dismiss()
            return .handled
        }
        .onExitCommand { dismiss() }
        .accessibilityAddTraits(.isModal)
    }

    private var footer: some View {
        HStack(spacing: 12) {
            Text("↑↓ Navigate   Return Run   Esc Close")
                .accessibilityLabel("Use Up and Down to navigate, Return to run, Escape to close")
            Spacer()
            Text("\(commands.count) commands")
                .foregroundStyle(.secondary)
                .accessibilityLabel("\(commands.count) commands")
        }
        .font(.caption)
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }

    private func move(_ offset: Int) {
        let all = commands
        guard !all.isEmpty else { return }
        let current = all.firstIndex { $0.id == highlighted }
            ?? (offset > 0 ? -1 : all.count)
        let next = min(max(current + offset, 0), all.count - 1)
        highlighted = all[next].id
    }

    private func runHighlighted() {
        guard let command = commands.first(where: { $0.id == highlighted }) else { return }
        run(command)
    }

    private func run(_ command: ResolvedCommand) {
        guard command.isAvailable else {
            AccessibilityNotification.Announcement(
                command.availability.explanation ?? "Unavailable"
            ).post()
            return
        }
        onRun(CommandInvocation(id: command.id, subject: context.subject))
    }

    private func announce() {
        AccessibilityNotification.Announcement(
            "Command palette. \(commands.count) commands."
        ).post()
    }
}

struct CommandPaletteRow: View {
    let command: ResolvedCommand
    let context: CommandContext
    let highlighted: Bool
    let differentiateWithoutColor: Bool
    let onHover: () -> Void
    let onRun: () -> Void

    var body: some View {
        Button(action: onRun) {
            HStack(spacing: 10) {
                Image(systemName: command.descriptor.symbol)
                    .frame(width: 20)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(command.descriptor.resolvedTitle(in: context))
                        if command.descriptor.impact == .destructive {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .font(.caption)
                                .foregroundStyle(.orange)
                                .accessibilityHidden(true)
                        }
                    }
                    Text(secondary)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
                Spacer()
                if highlighted && differentiateWithoutColor {
                    Image(systemName: "checkmark")
                        .font(.caption)
                        .accessibilityHidden(true)
                }
                if let shortcut = command.descriptor.shortcut {
                    Text(shortcut.glyphs)
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .accessibilityLabel(shortcut.spoken)
                }
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 7)
            .contentShape(Rectangle())
            .background(highlighted ? Color.accentColor.opacity(0.18) : Color.clear)
        }
        .buttonStyle(.plain)
        .onHover { if $0 { onHover() } }
        .accessibilityLabel(command.descriptor.title)
        .accessibilityValue(
            command.availability.explanation.map { "Unavailable. \($0)" } ?? "Available"
        )
        .accessibilityHint(hint)
        .accessibilityAddTraits(highlighted ? .isSelected : [])
    }

    private var secondary: String {
        if command.descriptor.impact == .destructive && command.isAvailable {
            return "Asks for confirmation"
        }
        return command.availability.explanation ?? command.descriptor.subtitle
    }

    private var hint: String {
        if command.descriptor.impact == .destructive {
            return command.descriptor.subtitle + " Destructive. Asks for confirmation."
        }
        return command.descriptor.subtitle
    }
}
