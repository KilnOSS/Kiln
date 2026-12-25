import SwiftUI

struct ContainerArchiveTarget: Identifiable {
    let url: URL
    var id: URL { url }
}

struct ContainerImportSheet: View {
    let archive: URL
    let onImport: (String) -> Void

    @Environment(\.dismiss) private var dismiss
    @State private var reference: String
    @FocusState private var referenceFocused: Bool

    init(archive: URL, onImport: @escaping (String) -> Void) {
        self.archive = archive
        self.onImport = onImport
        let base = archive.deletingPathExtension().lastPathComponent
            .lowercased()
            .map { $0.isASCII && ($0.isLetter || $0.isNumber || "._-".contains($0)) ? $0 : "-" }
        let slug = String(base).trimmingCharacters(in: CharacterSet(charactersIn: "-._"))
        let name = slug.isEmpty ? "container" : slug
        _reference = State(initialValue: "kiln/\(name).imported:latest")
    }

    private var problem: String? {
        guard !reference.isEmpty,
              !reference.hasPrefix("-"),
              !reference.contains(where: \.isWhitespace)
        else { return "Enter an image reference without spaces or a leading hyphen." }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Label("Import Container Filesystem", systemImage: "shippingbox")
                .font(.title2.bold())
            Text(archive.path)
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(2)
                .textSelection(.enabled)
            Text("Docker imports this root filesystem archive as an image. It does not restore container settings such as ports, environment variables or volumes.")
                .font(.callout)
                .fixedSize(horizontal: false, vertical: true)
            TextField("Image reference", text: $reference)
                .textFieldStyle(.roundedBorder)
                .focused($referenceFocused)
                .accessibilityLabel("Imported image reference")
            if let problem {
                Text(problem).font(.caption).foregroundStyle(.red)
            }
            HStack {
                Button("Cancel", role: .cancel) { dismiss() }
                    .keyboardShortcut(.cancelAction)
                Spacer()
                Button("Import Image") { onImport(reference) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(problem != nil)
            }
        }
        .padding(24)
        .frame(width: 500)
        .onAppear { referenceFocused = true }
    }
}
