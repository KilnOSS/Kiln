import SwiftUI

/// Settings for the Docker VM. Writes the same ~/.kiln/vm.json that the
/// engine validates (cpus 1-8, memoryMiB 1024-8192); the VM reads it on start.
struct SettingsView: View {
    @State private var cpus = 2
    @State private var memory = 2048
    @State private var status = ""

    private var configURL: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appending(path: ".kiln")
            .appending(path: "vm.json")
    }

    var body: some View {
        Form {
            Section("Docker VM") {
                Stepper("CPUs: \(cpus)", value: $cpus, in: 1...8)
                Stepper("Memory: \(memory) MiB", value: $memory, in: 1024...8192, step: 512)
                Text("Takes effect the next time the Docker VM starts.")
                    .font(.caption).foregroundStyle(.secondary)
                HStack {
                    Button("Save") { save() }
                    if !status.isEmpty {
                        Text(status).font(.callout).foregroundStyle(.secondary)
                    }
                }
            }
            Section("Apple Container") {
                Text("Apple's runtime manages its own CPU and memory. Use the resource preset when creating a container.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(width: 480, height: 320)
        .onAppear { load() }
    }

    private func load() {
        guard let data = try? Data(contentsOf: configURL),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return }
        let c = object["cpus"] as? Int ?? object["vcpus"] as? Int ?? cpus
        let m = object["memoryMiB"] as? Int ?? object["memory"] as? Int ?? memory
        cpus = min(max(c, 1), 8)
        memory = min(max(m, 1024), 8192)
    }

    private func save() {
        do {
            let directory = configURL.deletingLastPathComponent()
            try FileManager.default.createDirectory(
                at: directory, withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            let data = try JSONSerialization.data(
                withJSONObject: ["cpus": cpus, "memoryMiB": memory],
                options: [.prettyPrinted, .sortedKeys]
            )
            try data.write(to: configURL, options: .atomic)
            try FileManager.default.setAttributes(
                [.posixPermissions: 0o600], ofItemAtPath: configURL.path
            )
            status = "Saved"
        } catch {
            status = "Could not save: \(error.localizedDescription)"
        }
    }
}
