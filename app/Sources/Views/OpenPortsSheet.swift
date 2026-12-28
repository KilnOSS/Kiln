import AppKit
import SwiftUI

struct OpenPortsSheet: View {
    private enum Exposure: String, CaseIterable {
        case any = "Any"
        case loopback = "Loopback"
        case wildcard = "All Interfaces"
        case specific = "Specific Interface"

        static func classify(_ address: String) -> Self {
            let host = address.lowercased().prefix { $0 != "%" }
            if host == "*" || host == "0.0.0.0" || host == "::" { return .wildcard }
            if host == "::1" || host == "localhost" || host.hasPrefix("127.")
                || host.hasPrefix("::ffff:127.") { return .loopback }
            return .specific
        }
    }

    @State private var protocolFilter = "All"
    @State private var exposure = Exposure.any
    @State private var ports: [OpenPort] = []
    @State private var error: String?
    @State private var loading = false

    private var filteredPorts: [OpenPort] {
        ports.filter {
            (protocolFilter == "All" || $0.protocolName == protocolFilter)
                && (exposure == .any || Exposure.classify($0.address) == exposure)
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                VStack(alignment: .leading, spacing: 3) {
                    Text("Open Ports").font(.title2.weight(.semibold))
                    Text("Listening TCP ports and bound UDP ports on this Mac")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button {
                    refresh()
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .disabled(loading)
                .keyboardShortcut("r", modifiers: .command)
            }

            if let error {
                ContentUnavailableView(
                    "Couldn’t Read Ports",
                    systemImage: "exclamationmark.triangle",
                    description: Text(error)
                )
            } else if loading && ports.isEmpty {
                ProgressView("Scanning local ports…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if ports.isEmpty {
                ContentUnavailableView(
                    "No Open Ports",
                    systemImage: "network",
                    description: Text("No listening TCP or bound UDP ports were found.")
                )
            } else {
                let visible = filteredPorts
                HStack {
                    Picker("Protocol", selection: $protocolFilter) {
                        ForEach(["All", "TCP", "UDP"], id: \.self) { Text($0) }
                    }
                    .pickerStyle(.segmented)
                    .fixedSize()
                    Picker("Exposure", selection: $exposure) {
                        ForEach(Exposure.allCases, id: \.self) { Text($0.rawValue) }
                    }
                    .fixedSize()
                    .help("Based on the bound address. Firewall rules may limit access.")
                    Spacer()
                    Button("Copy List") {
                        copy(visible.map {
                            "\($0.protocolName)\t\($0.endpoint)\t\($0.processName)\t\($0.processID)"
                        }.joined(separator: "\n"))
                    }
                    .disabled(visible.isEmpty)
                    .help("Copy visible protocols, endpoints, processes, and PIDs")
                }
                VStack(spacing: 0) {
                    Table(visible) {
                        TableColumn("Port") { port in
                            Text(String(port.port)).monospacedDigit()
                        }
                        .width(min: 58, ideal: 72)
                        TableColumn("Protocol", value: \.protocolName)
                            .width(min: 70, ideal: 86)
                        TableColumn("Address", value: \.address)
                        TableColumn("Process") { port in
                            Text(port.processName)
                                .lineLimit(1)
                                .help("\(port.processName) · PID \(port.processID)")
                        }
                        TableColumn("Action") { port in
                            HStack(spacing: 6) {
                                Button {
                                    copy(port.endpoint)
                                } label: {
                                    Label("Copy", systemImage: "doc.on.doc")
                                        .labelStyle(.iconOnly)
                                }
                                .buttonStyle(.borderless)
                                .help("Copy \(port.endpoint)")
                                .accessibilityLabel("Copy \(port.protocolName) endpoint \(port.endpoint)")
                                Menu {
                                    Button("Copy Endpoint") { copy(port.endpoint) }
                                    Button("Copy Port") { copy(String(port.port)) }
                                    Button("Copy Address") { copy(port.address) }
                                    Button("Copy Process Name") { copy(port.processName) }
                                    Button("Copy PID") { copy(String(port.processID)) }
                                } label: {
                                    Label("More Copy Options", systemImage: "ellipsis.circle")
                                        .labelStyle(.iconOnly)
                                }
                                .menuStyle(.borderlessButton)
                                .fixedSize()
                            }
                        }
                        .width(min: 70, ideal: 80)
                    }
                    .tableStyle(.inset(alternatesRowBackgrounds: true))
                    .overlay {
                        if visible.isEmpty {
                            ContentUnavailableView {
                                Label("No Matching Ports", systemImage: "line.3.horizontal.decrease.circle")
                            } actions: {
                                Button("Clear Filters") {
                                    protocolFilter = "All"
                                    exposure = .any
                                }
                            }
                        }
                    }
                    HStack {
                        Text("\(visible.count) of \(ports.count) endpoint\(ports.count == 1 ? "" : "s")")
                            .accessibilityLabel("Showing \(visible.count) of \(ports.count) open port endpoints")
                        Spacer()
                        if loading { ProgressView().controlSize(.small) }
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.top, 6)
                }
            }

            Text("Only processes visible to your user are listed; privileged processes may be omitted.")
                .font(.caption)
                .foregroundStyle(.secondary)
        }
        .padding(16)
        .frame(minWidth: 620, idealWidth: 740, minHeight: 360, idealHeight: 480)
        .task {
            refresh()
        }
    }

    private func copy(_ value: String) {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(value, forType: .string)
    }

    private func refresh() {
        guard !loading else { return }
        loading = true
        error = nil
        Task {
            do {
                let result = try await Task.detached {
                    try OpenPortScanner.scan()
                }.value
                ports = result
            } catch {
                self.error = error.localizedDescription
            }
            loading = false
        }
    }
}
