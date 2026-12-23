import AppKit
import SwiftUI

/// Settings for updates, the Docker VM and the inventory cache.
///
/// The VM section writes the same ~/.kiln/vm.json that the engine validates
/// (cpus 1-8, memoryMiB 1024-8192); the VM reads it on start.
struct SettingsView: View {
    /// Idle, in flight, or a settled result. Kept local to the view so no
    /// update work survives the Settings window.
    private enum UpdateState: Equatable {
        case idle
        case checking
        case result(UpdateStatus)
    }

    @State private var cpus = 2
    @State private var memory = 2048
    @State private var status = ""
    @State private var configExists = false
    @State private var updateState = UpdateState.idle
    @AppStorage("kiln.domainsProxy.enabled") private var domainsProxyEnabled = false
    @AppStorage("kiln.domainsProxy.port") private var domainsProxyPort = Int(DomainsProxy.defaultPort)
    @ObservedObject private var domainsProxy = DomainsProxy.shared

    /// The stored port is user-editable text, so clamp it before it reaches the
    /// listener instead of trusting the defaults database.
    private var proxyPort: UInt16 {
        UInt16(min(max(domainsProxyPort, 1), Int(UInt16.max)))
    }

    private var configURL: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appending(path: ".kiln")
            .appending(path: "vm.json")
    }

    var body: some View {
        Form {
            Section("Docker VM") {
                Stepper("CPUs: \(cpus)", value: $cpus, in: 1...8)
                    .accessibilityLabel("Docker VM CPU count")
                    .accessibilityValue("\(cpus) CPUs")
                Stepper("Memory: \(memory) MiB", value: $memory, in: 1024...8192, step: 512)
                    .accessibilityLabel("Docker VM memory")
                    .accessibilityValue("\(memory) mebibytes")
                Text("Allowed: 1–8 CPUs and 1024–8192 MiB of memory, in 512 MiB steps.")
                    .font(.caption).foregroundStyle(.secondary)
                Text("The engine ignores out-of-range or non-numeric values field by field and falls back to 2 CPUs and 2048 MiB.")
                    .font(.caption).foregroundStyle(.secondary)
                Text("Takes effect the next time the Docker VM starts.")
                    .font(.caption).foregroundStyle(.secondary)
                HStack {
                    Button("Save") { save() }
                        .accessibilityLabel("Save Docker VM resources")
                        .accessibilityHint("Writes the CPU and memory settings to vm.json")
                    if !status.isEmpty {
                        Text(status).font(.callout).foregroundStyle(.secondary)
                    }
                }
                VStack(alignment: .leading, spacing: 2) {
                    Text("Config file")
                        .font(.caption).foregroundStyle(.secondary)
                    Text(configURL.path)
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .accessibilityLabel("Docker VM config file path")
                        .accessibilityValue(configURL.path)
                    Text(configExists ? "Loaded from this file." : "Not created yet; using the engine defaults.")
                        .font(.caption2).foregroundStyle(.tertiary)
                }
            }

            Section("Inventory cache") {
                LabeledContent("Cache lifetime") {
                    Text("\(Inventory.defaultLifetime.components.seconds) seconds")
                        .accessibilityLabel("Inventory cache lifetime")
                        .accessibilityValue("\(Inventory.defaultLifetime.components.seconds) seconds")
                }
                Text("Read-only. Inventory uses a compiled-in default, not a stored setting, so this value can only be changed by editing Inventory.swift.")
                    .font(.caption).foregroundStyle(.secondary)
                Text("Refreshing, switching provider or changing anything invalidates the cache immediately, so the lifetime only bounds reuse between pages.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            Section("Local Domains") {
                Toggle("Route Host-header requests to containers", isOn: $domainsProxyEnabled)
                    .accessibilityLabel("Local domains proxy")
                    .accessibilityHint("Listens on loopback and routes container.kiln.local names to published container ports")
                HStack {
                    TextField("Port", value: $domainsProxyPort, format: .number)
                        .frame(width: 80)
                        .disabled(domainsProxyEnabled)
                        .accessibilityLabel("Local domains proxy port")
                        .accessibilityValue("\(proxyPort)")
                    Spacer()
                    Text(domainsProxy.status.text)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                        .accessibilityLabel("Local domains proxy status")
                        .accessibilityValue(domainsProxy.status.text)
                }
                Text("curl -H 'Host: web.kiln.local' http://127.0.0.1:\(proxyPort)")
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .accessibilityLabel("Test command for local domains")
                    .accessibilityValue("curl with a Host header for web dot kiln dot local")
                Text("The proxy listens on 127.0.0.1 only and forwards only to ports a running container already publishes. No DNS change or administrator rights are needed; replace web with the container name.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            Section("Updates") {
                HStack(alignment: .top, spacing: 12) {
                    updateStatus
                    Spacer(minLength: 0)
                    Button("Check for Updates") { checkForUpdates() }
                        .disabled(updateState == .checking)
                        .accessibilityLabel("Check for updates")
                        .accessibilityHint("Asks GitHub for the latest Kiln release")
                }
                if case let .result(result) = updateState, let url = result.downloadURL {
                    Button("Open Release Page") { _ = NSWorkspace.shared.open(url) }
                        .accessibilityLabel("Open the Kiln release page")
                        .accessibilityHint("Opens the release page in your browser")
                }
            }

            Section("Apple Container") {
                Text("Apple's runtime manages its own CPU and memory. Use the resource preset when creating a container.")
                    .font(.callout).foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(width: 520, height: 580)
        .onChange(of: domainsProxyEnabled) { _, enabled in
            if enabled {
                domainsProxy.start(port: proxyPort)
            } else {
                domainsProxy.stop()
            }
        }
        .onChange(of: domainsProxyPort) { _, _ in
            guard domainsProxyEnabled else { return }
            domainsProxy.stop()
            domainsProxy.start(port: proxyPort)
        }
        .onAppear {
            load()
            if domainsProxyEnabled, domainsProxy.status == .stopped {
                domainsProxy.start(port: proxyPort)
            }
        }
    }

    @ViewBuilder
    private var updateStatus: some View {
        VStack(alignment: .leading, spacing: 4) {
            switch updateState {
            case .idle:
                Text("Not checked yet").font(.callout)
                Text("Nothing is checked automatically; this asks GitHub only when you click.")
                    .font(.caption).foregroundStyle(.secondary)
            case .checking:
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                        .accessibilityLabel("Checking for updates")
                    Text("Checking GitHub…").font(.callout)
                }
            case let .result(result):
                Text(result.title).font(.callout).fontWeight(.medium)
                Text(result.message)
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    @MainActor
    private func checkForUpdates() {
        guard updateState != .checking else { return }
        updateState = .checking
        Task {
            let result = await UpdateChecker.check()
            updateState = .result(result)
        }
    }

    private func load() {
        status = ""
        guard let data = try? Data(contentsOf: configURL),
              let object = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else {
            configExists = false
            return
        }
        configExists = true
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
            configExists = true
            status = "Saved"
        } catch {
            status = "Could not save: \(error.localizedDescription)"
        }
    }
}
