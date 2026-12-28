import SwiftUI

struct QuickDatabaseSheet: View {
    let runtime: Runtime
    @Binding var isPresented: Bool
    let onStart: (QuickDatabasePreset, String, Int, String) -> Void

    @State private var preset = QuickDatabasePreset.postgres
    @State private var name = QuickDatabasePreset.postgres.defaultName
    @State private var hostPort = QuickDatabasePreset.postgres.port
    @State private var password = UUID().uuidString.replacingOccurrences(of: "-", with: "")

    private var canStart: Bool {
        !name.isEmpty
            && name.utf8.count <= 63
            && name.first?.isASCII == true
            && (name.first?.isLetter == true || name.first?.isNumber == true)
            && name.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || "_.-".contains($0)) }
            && (1...65_535).contains(hostPort)
            && (!preset.requiresPassword || !password.isEmpty)
    }

    var body: some View {
        Form {
            Section {
                Picker("Database", selection: $preset) {
                    ForEach(QuickDatabasePreset.allCases) { option in
                        Text(option.title).tag(option)
                    }
                }
                Text(preset.image)
                    .font(.callout.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                TextField("Container name", text: $name)
                TextField("Local port", value: $hostPort, format: .number.grouping(.never))
                    .accessibilityHint("The database port is published on localhost only")
            } header: {
                Text("Database")
            } footer: {
                Text("Kiln publishes this port on 127.0.0.1 only and creates a named volume so database files survive container restarts.")
            }

            if preset.requiresPassword {
                Section("Credentials") {
                    SecureField("Password", text: $password)
                    Button("Generate password", systemImage: "arrow.clockwise") {
                        password = Self.newPassword()
                    }
                    Text("The generated password is shown once after startup and is not saved by Kiln.")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            } else {
                Section("Access") {
                    Label("\(preset.title) starts without authentication. Kiln publishes its port on localhost only.", systemImage: "exclamationmark.triangle")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
            }

            Section {
                HStack {
                    Button("Cancel", role: .cancel) { isPresented = false }
                        .keyboardShortcut(.cancelAction)
                    Spacer()
                    Button("Start Database", systemImage: "play.fill") {
                        onStart(preset, name, hostPort, password)
                        isPresented = false
                    }
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canStart)
                }
            }
        }
        .formStyle(.grouped)
        .padding(8)
        .frame(width: 460, height: preset.requiresPassword ? 440 : 360)
        .onChange(of: preset) {
            name = preset.defaultName
            hostPort = preset.port
        }
    }

    private static func newPassword() -> String {
        UUID().uuidString.replacingOccurrences(of: "-", with: "")
    }
}
