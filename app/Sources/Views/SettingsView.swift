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
    @State private var shareRoot: String?
    @State private var additionalShareRoots: [String] = []
    @State private var status = ""
    @State private var configExists = false
    @State private var updateState = UpdateState.idle
    @State private var updateCheckID = UUID()
    @State private var confirmUninstallDomains = false
    @AppStorage("kiln.domainsProxy.enabled") private var domainsProxyEnabled = false
    @AppStorage("kiln.domainsProxy.port") private var domainsProxyPort = Int(DomainsProxy.defaultPort)
    @AppStorage("kiln.domainsProxy.baseDomain") private var domainsBaseDomain = DomainHost.defaultBase
    @AppStorage("kiln.domainsProxy.httpsPort") private var domainsHTTPSPort = Int(DomainsProxy.httpsPort)
    @AppStorage("kiln.dockerSocket.autoStart") private var dockerSocketAutoStart = false
    @AppStorage("kiln.updates.autoCheck") private var autoCheckUpdates = true
    @ObservedObject private var domainsProxy = DomainsProxy.shared
    @ObservedObject private var domainsInstaller = LocalDomainsInstaller.shared
    @State private var showDomainCommands = false

    /// The stored port is user-editable text, so clamp it before it reaches the
    /// listener instead of trusting the defaults database.
    private var proxyPort: UInt16 {
        UInt16(min(max(domainsProxyPort, 1), Int(UInt16.max)))
    }

    private var proxyPortProblem: String? {
        (1...Int(UInt16.max)).contains(domainsProxyPort) ? nil
            : "Port must be between 1 and 65535; Kiln will use \(proxyPort)."
    }

    // The engine refuses a VM sized past this Mac (CPUs past the host count,
    // memory past half of host RAM) at boot, so surface that here instead of
    // writing a vm.json the next boot rejects.
    private var hostCPUs: Int { ProcessInfo.processInfo.processorCount }
    private var hostMemoryMiB: Int {
        Int(ProcessInfo.processInfo.physicalMemory / (1024 * 1024))
    }

    private var vmResourceProblem: String? {
        if cpus > hostCPUs {
            return "This Mac has \(hostCPUs) CPU\(hostCPUs == 1 ? "" : "s"), so the Docker VM can use at most \(hostCPUs)."
        }
        let cap = hostMemoryMiB / 2
        if memory > cap {
            return "This Mac has \(hostMemoryMiB) MiB of RAM, so the Docker VM is capped at \(cap) MiB (half of host RAM)."
        }
        return nil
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
                if let vmResourceProblem {
                    Text(vmResourceProblem)
                        .font(.caption).foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityLabel("Docker VM resource problem: \(vmResourceProblem)")
                }
                Text("The engine ignores out-of-range or non-numeric values field by field and falls back to 2 CPUs and 2048 MiB.")
                    .font(.caption).foregroundStyle(.secondary)
                Text("Dynamic memory return (virtio-balloon free-page reporting) is active automatically so unused guest RAM is released back to macOS.")
                    .font(.caption).foregroundStyle(.secondary)
                Text("Takes effect the next time the Docker VM starts.")
                    .font(.caption).foregroundStyle(.secondary)
                Toggle("Auto-start Docker API socket on launch (~/.kiln/docker.sock)", isOn: $dockerSocketAutoStart)
                    .accessibilityLabel("Auto-start Docker API socket on launch")
                HStack {
                    Button("Save") { save() }
                        .disabled(vmResourceProblem != nil)
                        .accessibilityLabel("Save Docker VM resources")
                        .accessibilityHint(vmResourceProblem ?? "Writes the CPU and memory settings to vm.json")
                    Button("Auto (Recommended)") {
                        cpus = min(8, min(hostCPUs, max(hostCPUs / 2, 2)))
                        let targetMiB = (hostMemoryMiB / 4 / 512) * 512
                        let memoryCap = min(8192, max(1024, hostMemoryMiB / 2))
                        memory = min(max(targetMiB, 2048), memoryCap)
                    }
                    .accessibilityLabel("Use recommended Docker VM resources")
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

            Section("Live file shares") {
                Text("Allow the Docker guest to read and write up to \(DockerVMSettings.maxShareRoots) selected folders. Changes take effect after restarting the Docker VM.")
                    .font(.callout).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                if liveShareRoots.isEmpty {
                    Text("No live folders configured. Bind mounts are staged read-only by default.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                ForEach(liveShareRoots, id: \.self) { root in
                    HStack(spacing: 8) {
                        Text(root)
                            .font(.caption.monospaced())
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .textSelection(.enabled)
                            .accessibilityLabel("Live shared folder")
                            .accessibilityValue(root)
                        Spacer(minLength: 4)
                        Button("Remove", systemImage: "minus.circle") {
                            if shareRoot == root {
                                shareRoot = nil
                            } else {
                                additionalShareRoots.removeAll { $0 == root }
                            }
                        }
                        .accessibilityLabel("Remove live shared folder \(root)")
                    }
                }
                Button("Add Folder…", systemImage: "folder.badge.plus") {
                    chooseShareRoot()
                }
                .disabled(liveShareRoots.count >= DockerVMSettings.maxShareRoots)
                if shareRoot != nil {
                    Text("The primary folder keeps its existing guest path at /mnt/kiln-rw. Additional folders use stable guest paths.")
                        .font(.caption).foregroundStyle(.secondary)
                }
                Text("The guest gets write access to each selected folder. Kiln rejects your home folder, its parents, and Kiln's own state directory.")
                    .font(.caption).foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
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
                Toggle("Enable automatic container domains", isOn: $domainsProxyEnabled)
                    .accessibilityLabel("Local domains proxy")
                    .accessibilityHint("Listens on loopback and routes container.kiln.local names to published container ports")
                HStack {
                    TextField("Base domain", text: $domainsBaseDomain)
                        .frame(width: 160)
                        .disabled(domainsProxyEnabled)
                        .accessibilityLabel("Local domains base domain")
                    TextField("HTTPS port", value: $domainsHTTPSPort, format: .number)
                        .frame(width: 80)
                        .disabled(domainsProxyEnabled)
                        .accessibilityLabel("Local domains HTTPS port")
                    Spacer()
                }
                Text("Set HTTP port to 80 and HTTPS port to 443 for port-less URLs.")
                    .font(.caption2).foregroundStyle(.secondary)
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
                if let proxyPortProblem {
                    Text(proxyPortProblem)
                        .font(.caption).foregroundStyle(.red)
                        .accessibilityLabel("Local domains port problem: \(proxyPortProblem)")
                }
                Text("curl -H 'Host: web.kiln.local' http://127.0.0.1:\(proxyPort)")
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .accessibilityLabel("Test command for local domains")
                    .accessibilityValue("curl with a Host header for web dot kiln dot local")
                Text("The proxy listens on 127.0.0.1 only and forwards only to ports a running container already publishes. Replace web with the container name.")
                    .font(.caption).foregroundStyle(.secondary)
            }

            Section("kiln.local") {
                LabeledContent("HTTP proxy") {
                    Text(domainsProxy.status.text)
                        .accessibilityLabel("HTTP proxy status")
                        .accessibilityValue(domainsProxy.status.text)
                }
                LabeledContent("HTTPS proxy") {
                    Text(domainsProxy.httpsStatus.text)
                        .accessibilityLabel("HTTPS proxy status")
                        .accessibilityValue(domainsProxy.httpsStatus.text)
                }
                LabeledContent("DNS responder") {
                    Text(domainsProxy.dnsStatus.text)
                        .accessibilityLabel("DNS responder status")
                        .accessibilityValue(domainsProxy.dnsStatus.text)
                }
                LabeledContent("Resolver file") {
                    Text(domainsInstaller.status.resolverInstalled ? "Installed" : "Not installed")
                        .accessibilityLabel("Resolver file state")
                        .accessibilityValue(domainsInstaller.status.resolverInstalled ? "Installed" : "Not installed")
                }
                LabeledContent("Local CA") {
                    Text(domainsInstaller.status.caCreated
                        ? (domainsInstaller.status.caTrusted ? "Created and trusted" : "Created, not trusted")
                        : "Not created")
                        .accessibilityLabel("Local certificate authority state")
                }

                Label("This only affects this Mac. Other devices on your network cannot use these names.",
                      systemImage: "exclamationmark.triangle")
                    .font(.caption).foregroundStyle(.secondary)

                ForEach(domainsProxy.domainNames.filter {
                    DomainHost.parse($0.lowercased() + "." + (DomainHost.normalizeBase(domainsBaseDomain) ?? DomainHost.defaultBase),
                                     base: DomainHost.normalizeBase(domainsBaseDomain) ?? DomainHost.defaultBase) != nil
                }.prefix(20), id: \.self) { name in
                    let activeBase = DomainHost.normalizeBase(domainsBaseDomain) ?? DomainHost.defaultBase
                    let label = name.lowercased()
                    let ports = domainsProxy.ports(for: label)
                    let httpsListenPort = UInt16(min(max(domainsHTTPSPort, 1), Int(UInt16.max)))
                    VStack(alignment: .leading, spacing: 2) {
                        Text("\(label).\(activeBase)")
                            .font(.caption.monospaced())
                            .accessibilityLabel("Domain for container \(name)")
                        ForEach(ports.count > 1 ? ports.map { Optional($0) } : [nil], id: \.self) { port in
                            HStack(spacing: 6) {
                                let httpURL = DomainsProxy.previewURL(
                                    for: label, port: port, scheme: "http", listenPort: proxyPort, base: activeBase
                                )
                                if case .running = domainsProxy.status, let url = URL(string: httpURL) {
                                    Link(httpURL, destination: url)
                                        .font(.caption2.monospaced())
                                } else {
                                    Text(httpURL)
                                        .font(.caption2.monospaced())
                                        .textSelection(.enabled)
                                }
                                Button("Copy") { copyToPasteboard(httpURL) }
                                    .accessibilityLabel("Copy HTTP URL for \(label)")
                                let httpsURL = DomainsProxy.previewURL(
                                    for: label, port: port, scheme: "https", listenPort: httpsListenPort, base: activeBase
                                )
                                if case .running = domainsProxy.httpsStatus, let url = URL(string: httpsURL) {
                                    Link(httpsURL, destination: url)
                                        .font(.caption2.monospaced())
                                } else {
                                    Text(httpsURL)
                                        .font(.caption2.monospaced())
                                        .textSelection(.enabled)
                                }
                                Button("Copy") { copyToPasteboard(httpsURL) }
                                    .accessibilityLabel("Copy HTTPS URL for \(label)")
                            }
                            .buttonStyle(.borderless)
                        }
                    }
                }

                HStack {
                    Button("Install kiln.local…") {
                        domainsInstaller.install()
                        if domainsProxyEnabled { domainsProxy.restart(port: proxyPort) }
                    }
                    .disabled(domainsInstaller.isWorking)
                    .accessibilityLabel("Install kiln.local")
                    .accessibilityHint("Asks for an administrator password once, writes the resolver file and trusts the local CA")

                    Button("Uninstall", role: .destructive) {
                        domainsInstaller.uninstall()
                        if domainsProxyEnabled { domainsProxy.restart(port: proxyPort) }
                    }
                    .disabled(domainsInstaller.isWorking)
                    .accessibilityLabel("Uninstall kiln.local")
                    .accessibilityHint("Removes only Kiln's resolver file and local CA")

                    Spacer()
                }

                if !domainsInstaller.outcome.text.isEmpty {
                    Text(domainsInstaller.outcome.text)
                        .font(.callout)
                        .foregroundStyle(installerFailed ? .red : .secondary)
                        .fixedSize(horizontal: false, vertical: true)
                        .accessibilityLabel("Local domains result")
                        .accessibilityValue(domainsInstaller.outcome.text)
                }

                DisclosureGroup("Commands that will run", isExpanded: $showDomainCommands) {
                    Text(installCommands)
                        .font(.caption.monospaced())
                        .textSelection(.enabled)
                        .accessibilityLabel("Administrator commands for local domains")
                    Button("Copy Commands") { copyToPasteboard(installCommands) }
                        .accessibilityLabel("Copy administrator commands")
                }
            }

            Section {
                Toggle("Check for updates automatically on launch", isOn: $autoCheckUpdates)
                    .accessibilityLabel("Check for updates automatically on launch")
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
            } header: {
                Label("Updates", systemImage: "arrow.triangle.2.circlepath")
            }

            Section {
                Text("Apple's runtime manages its own CPU and memory. Use the resource preset when creating a container.")
                    .font(.callout).foregroundStyle(.secondary)
            } header: {
                Label("Apple Container", systemImage: "shippingbox")
            }
        }
        .formStyle(.grouped)
        .frame(width: 540, height: 700)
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
            domainsInstaller.refresh()
            if domainsProxyEnabled, domainsProxy.status == .stopped {
                domainsProxy.start(port: proxyPort)
            }
        }
    }

    private var installerFailed: Bool {
        if case .failed = domainsInstaller.outcome { return true }
        return false
    }

    private var liveShareRoots: [String] {
        [shareRoot].compactMap { $0 } + additionalShareRoots
    }

    private var installCommands: String {
        """
        # Install (one administrator prompt)
        sudo mkdir -p /etc/resolver
        printf 'nameserver 127.0.0.1\\nport 15353\\nsearch_order 1\\ntimeout 1\\n' | sudo tee /etc/resolver/kiln.local
        security add-trusted-cert -r trustRoot -k ~/Library/Keychains/login.keychain-db ~/.kiln/domains/ca.pem

        # Uninstall (removes only Kiln's own resolver file and CA)
        sudo rm /etc/resolver/kiln.local
        security remove-trusted-cert -k ~/Library/Keychains/login.keychain-db ~/.kiln/domains/ca.pem
        rm -rf ~/.kiln/domains
        """
    }

    private func copyToPasteboard(_ value: String) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(value, forType: .string)
    }

    @ViewBuilder
    private var updateStatus: some View {
        VStack(alignment: .leading, spacing: 4) {
            switch updateState {
            case .idle:
                Text("Not checked yet").font(.callout)
                Text("This asks GitHub only when you click. With automatic checks enabled, Kiln also checks once at launch and never installs anything without asking.")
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
        let loaded = DockerVMSettings.decode(
            from: try? Data(contentsOf: configURL),
            fallback: DockerVMSettings(cpus: cpus, memoryMiB: memory)
        )
        guard let loaded else {
            configExists = false
            return
        }
        configExists = true
        cpus = loaded.cpus
        memory = loaded.memoryMiB
        shareRoot = loaded.shareRoot
        additionalShareRoots = loaded.additionalShareRoots
    }

    private func save() {
        guard liveShareRoots.count <= DockerVMSettings.maxShareRoots else {
            status = "Choose at most \(DockerVMSettings.maxShareRoots) live folders."
            return
        }
        do {
            let directory = configURL.deletingLastPathComponent()
            try FileManager.default.createDirectory(
                at: directory, withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            // Read-modify-write: this sheet edits resources only, so other
            // boot settings in vm.json (the read-write share, for one) must
            // survive a save instead of being silently dropped.
            let settings = DockerVMSettings(
                cpus: cpus, memoryMiB: memory,
                shareRoot: shareRoot, additionalShareRoots: additionalShareRoots)
            let data = try settings.encoded(
                preserving: try? Data(contentsOf: configURL)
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

    private func chooseShareRoot() {
        let panel = NSOpenPanel()
        panel.title = "Choose a Live Docker Share"
        panel.prompt = "Share Folder"
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK,
              let url = panel.url?.standardizedFileURL else { return }
        let path = url.path
        guard !liveShareRoots.contains(path) else {
            status = "That folder is already configured."
            return
        }
        guard liveShareRoots.count < DockerVMSettings.maxShareRoots else {
            status = "Choose at most \(DockerVMSettings.maxShareRoots) live folders."
            return
        }
        if shareRoot == nil {
            shareRoot = path
        } else {
            additionalShareRoots.append(path)
        }
        status = "Folder added. Save to apply it after the next VM restart."
    }
}
