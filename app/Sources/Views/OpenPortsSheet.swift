import AppKit
import SwiftUI

struct OpenPortsSheet: View {
    @Environment(\.dismiss) private var dismiss
    @State private var ports: [OpenPort] = []
    @State private var error: String?
    @State private var loading = false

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
                VStack(spacing: 0) {
                    Table(ports) {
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
                            Button {
                                NSPasteboard.general.clearContents()
                                NSPasteboard.general.setString(port.endpoint, forType: .string)
                            } label: {
                                Label("Copy", systemImage: "doc.on.doc")
                                    .labelStyle(.iconOnly)
                            }
                            .buttonStyle(.borderless)
                            .help("Copy \(port.endpoint)")
                            .accessibilityLabel("Copy \(port.protocolName) endpoint \(port.endpoint)")
                        }
                        .width(min: 48, ideal: 56)
                    }
                    .tableStyle(.inset(alternatesRowBackgrounds: true))
                    HStack {
                        Text("\(ports.count) endpoint\(ports.count == 1 ? "" : "s")")
                            .accessibilityLabel("\(ports.count) open port endpoints")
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
