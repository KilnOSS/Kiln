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
        let descriptors = CommandCatalog.commands(on: .palette, subject: context.subject)
        let phrase = CommandSearch.normalize(query).split(whereSeparator: \.isWhitespace)
            .joined(separator: " ")
        var matches = CommandSearch.results(query: phrase, descriptors: descriptors, context: context)
        guard !phrase.isEmpty else { return matches }

        // Catalog search indexes static titles. Include visible alternatives such as Hide Sidebar.
        for descriptor in descriptors where descriptor.alternateTitle != nil {
            guard !matches.contains(where: { $0.id == descriptor.id }),
                  CommandSearch.normalize(descriptor.resolvedTitle(in: context)).contains(phrase)
            else { continue }
            matches.append(ResolvedCommand(descriptor: descriptor, availability: descriptor.availability(context)))
        }

        // Stable sorting preserves the catalog's fuzzy ranking within each group.
        func rank(_ command: ResolvedCommand) -> Int {
            let descriptor = command.descriptor
            let title = descriptor.alternateTitle == nil
                ? descriptor.normalizedTitle
                : CommandSearch.normalize(descriptor.resolvedTitle(in: context))
            if title == phrase { return 4 }
            if title.hasPrefix(phrase) { return 3 }
            if title.contains(" " + phrase) { return 2 }
            if descriptor.normalizedKeywords.contains(phrase) { return 1 }
            return 0
        }
        return matches.sorted { rank($0) > rank($1) }
    }

    var body: some View {
        let results = commands
        let available = results.filter(\.isAvailable)
        let preferred = available.first?.id ?? results.first?.id
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                TextField("Search commands", text: $query)
                    .textFieldStyle(.plain)
                    .font(.title3)
                    .focused($searchFocused)
                    .onSubmit { runHighlighted(in: results) }
                    .accessibilityLabel("Search commands")
                    .accessibilityHint(
                        "Type to filter. Use Up and Down to choose, Return to run, Escape to close."
                    )
                if !query.isEmpty {
                    Button("Clear search", systemImage: "xmark.circle.fill") {
                        query = ""
                        searchFocused = true
                    }
                    .labelStyle(.iconOnly)
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .help("Clear search")
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
            .modifier(PaletteSearchSurface())
            .padding(12)

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(spacing: 2) {
                        ForEach(results) { command in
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
                    .padding(.horizontal, 8)
                    .padding(.bottom, 8)
                }
                .overlay {
                    if results.isEmpty {
                        ContentUnavailableView.search(text: query)
                    }
                }
                .onChange(of: highlighted) { _, id in
                    guard let id else { return }
                    if reduceMotion {
                        proxy.scrollTo(id)
                    } else {
                        withAnimation { proxy.scrollTo(id) }
                    }
                }
            }

            Divider()
            footer(count: results.count)
        }
        .frame(width: 560, height: 420)
        .onAppear {
            searchFocused = true
            highlighted = preferred
            announce(count: results.count)
        }
        .onChange(of: query) { _, _ in
            highlighted = preferred
        }
        .onKeyPress(keys: [.upArrow, .downArrow], phases: [.down, .repeat]) { press in
            guard press.modifiers.intersection([.command, .option, .shift, .control]).isEmpty else {
                return .ignored
            }
            move(press.key == .downArrow ? 1 : -1, in: available)
            return .handled
        }
        .onKeyPress("k", phases: .down) { press in
            guard press.modifiers.contains(.command) else { return .ignored }
            dismiss()
            return .handled
        }
        .onExitCommand { dismiss() }
        .accessibilityAddTraits(.isModal)
    }

    private func footer(count: Int) -> some View {
        HStack(spacing: 12) {
            keyHint("↑↓", "Navigate", spoken: "Up and Down to navigate")
            keyHint("↩", "Run", spoken: "Return to run")
            keyHint("esc", "Close", spoken: "Escape to close")
            Spacer()
            Text(count == 1 ? "1 command" : "\(count) commands")
                .monospacedDigit()
                .foregroundStyle(.secondary)
        }
        .font(.caption)
        .padding(.horizontal, 12)
        .padding(.vertical, 8)
    }

    private func keyHint(_ keys: String, _ title: LocalizedStringKey, spoken: LocalizedStringKey) -> some View {
        HStack(spacing: 5) {
            Text(keys)
                .font(.caption.monospaced().weight(.medium))
                .padding(.horizontal, 5)
                .padding(.vertical, 2)
                .background(.quaternary, in: .rect(cornerRadius: 4))
            Text(title).foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(spoken)
    }

    private func move(_ offset: Int, in available: [ResolvedCommand]) {
        guard !available.isEmpty else { return }
        let current = available.firstIndex { $0.id == highlighted }
            ?? (offset > 0 ? -1 : 0)
        let next = (current + offset + available.count) % available.count
        highlighted = available[next].id
    }

    private func runHighlighted(in commands: [ResolvedCommand]) {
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

    private func announce(count: Int) {
        AccessibilityNotification.Announcement(
            "Command palette. \(count) commands."
        ).post()
    }
}

private struct PaletteSearchSurface: ViewModifier {
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency

    func body(content: Content) -> some View {
        if #available(macOS 26, *), !reduceTransparency {
            content.glassEffect(.regular, in: .capsule)
        } else {
            content.background(Color(nsColor: .textBackgroundColor), in: Capsule())
                .overlay(Capsule().strokeBorder(.separator))
        }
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
                    .foregroundStyle(command.isAvailable ? Color.accentColor : Color.secondary)
                    .frame(width: 20)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 2) {
                    HStack(spacing: 6) {
                        Text(command.descriptor.resolvedTitle(in: context))
                            .fontWeight(highlighted ? .semibold : .regular)
                            .lineLimit(1)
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
            .background(highlighted ? Color.accentColor.opacity(0.18) : Color.clear, in: .rect(cornerRadius: 9))
        }
        .buttonStyle(.plain)
        .onHover { if $0 { onHover() } }
        .accessibilityLabel(command.descriptor.resolvedTitle(in: context))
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
