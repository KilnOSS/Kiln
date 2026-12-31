import AppKit
import SwiftUI

// MARK: - Machines

extension Workspace {
    /// Machine mutations always talk to the `machine` provider, never to the
    /// container runtime selected in the sidebar.
    func machineAct(_ verb: String, _ item: Item) {
        guard !inFlight.contains(item.key) else { return }
        inFlight.insert(item.key)
        let overlay = PendingAction.forAction(verb)
        if let overlay {
            pending[item.key] = overlay
            rebuildRows()
        }
        AccessibilityNotification.Announcement(overlay?.label ?? "Working").post()
        Task {
            let reply = await Reply.request(
                provider: "machine", [verb, item.key], timeout: Reply.actionTimeout)
            if let error = reply.error {
                pending[item.key] = nil
                inFlight.remove(item.key)
                settled.remove(item.key)
                rebuildRows()
                title = "Machine \(verb.capitalized)"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Machine \(verb) failed. \(error)").post()
            } else {
                // Hold the overlay until the refreshed list lands.
                settled.insert(item.key)
                AccessibilityNotification.Announcement(
                    reply.output ?? "Machine \(verb) finished").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    func setMachineResources(_ item: Item, cpus: Int, memoryMiB: Int) {
        guard !inFlight.contains(item.key) else { return }
        machineResourcesTarget = nil
        inFlight.insert(item.key)
        AccessibilityNotification.Announcement(
            "Updating resources for \(item.name)").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["set-resources", item.name, String(cpus), String(memoryMiB)]
            )
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "Machine Resources"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Updating resources failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Machine resources updated").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    func createMachine() {
        let name = machineName
        let existing = (snapshot?.items ?? []).map(\.name)
        guard MachinePresentation.nameProblem(name, existing: existing) == nil else { return }
        showMachineCreate = false
        guard !busy else { return }
        busy = true
        AccessibilityNotification.Announcement("Creating \(name)").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["create", name, String(machineCPUs), String(machineMemory)],
                timeout: Reply.actionTimeout)
            busy = false
            if let error = reply.error {
                title = "Create Machine"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Creating \(name) failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Created \(name)").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    func cloneMachine(_ item: Item, name: String) {
        let existing = (snapshot?.items ?? []).map(\.name)
        guard MachinePresentation.nameProblem(name, existing: existing) == nil,
              !busy, !inFlight.contains(item.key) else { return }
        machineCloneTarget = nil
        inFlight.insert(item.key)
        busy = true
        AccessibilityNotification.Announcement("Cloning \(item.name) as \(name)").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["clone", item.name, name],
                timeout: Reply.actionTimeout
            )
            busy = false
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "Clone Machine"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Cloning \(item.name) failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Cloned \(item.name) as \(name)").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    func pickMachinePackage() {
        let panel = NSOpenPanel()
        panel.title = "Import Linux Machine"
        panel.prompt = "Choose Package"
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let url = panel.url else { return }
        machineImportTarget = MachinePackageURL(url: url)
    }

    func exportMachine(_ item: Item) {
        guard !busy, !inFlight.contains(item.key) else { return }
        let panel = NSSavePanel()
        panel.title = "Export Linux Machine"
        panel.prompt = "Export"
        panel.canCreateDirectories = true
        panel.nameFieldStringValue = "\(item.name).kiln-machine"
        guard panel.runModal() == .OK, let url = panel.url else { return }
        performMachinePackageAction(
            "Export Machine",
            args: ["export", item.name, url.path],
            rowKey: item.key
        )
    }

    func importMachine(_ package: URL, name: String) {
        let existing = (snapshot?.items ?? []).map(\.name)
        guard MachinePresentation.nameProblem(name, existing: existing) == nil,
              !busy else { return }
        machineImportTarget = nil
        performMachinePackageAction(
            "Import Machine",
            args: ["import", package.path, name],
            rowKey: nil
        )
    }

    func setMachinePassthrough(_ item: Item, usb: String, serial: String) {
        guard !busy, !inFlight.contains(item.key) else { return }
        machinePassthroughTarget = nil
        inFlight.insert(item.key)
        busy = true
        Task {
            let reply = await Reply.request(
                provider: "machine",
                ["set-passthrough", item.name, usb.lowercased(), serial],
                timeout: Reply.actionTimeout
            )
            busy = false
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "Device Passthrough"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "Updating device passthrough failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(
                    reply.output ?? "Device passthrough updated").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    private func performMachinePackageAction(
        _ title: String,
        args: [String],
        rowKey: String?
    ) {
        guard !busy else { return }
        if let rowKey { inFlight.insert(rowKey) }
        busy = true
        AccessibilityNotification.Announcement("\(title) in progress").post()
        Task {
            let reply = await Reply.request(
                provider: "machine",
                args,
                timeout: Reply.actionTimeout
            )
            busy = false
            if let rowKey { inFlight.remove(rowKey) }
            if let error = reply.error {
                self.title = title
                message = error
                showResult = true
                AccessibilityNotification.Announcement("\(title) failed. \(error)").post()
            } else {
                AccessibilityNotification.Announcement(reply.output ?? "\(title) complete").post()
            }
            inventory.invalidate(.machines)
            refresh = UUID()
        }
    }

    func copySSHConfig(_ item: Item) {
        guard !inFlight.contains(item.key) else { return }
        inFlight.insert(item.key)
        Task {
            let reply = await Reply.request(
                provider: "machine", ["ssh-config", item.key])
            inFlight.remove(item.key)
            if let error = reply.error {
                title = "SSH Config"
                message = error
                showResult = true
                AccessibilityNotification.Announcement(
                    "SSH config failed. \(error)").post()
            } else {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(reply.output ?? "", forType: .string)
                AccessibilityNotification.Announcement(
                    "SSH config for \(item.name) copied").post()
            }
            rebuildRows()
        }
    }

    /// Deletion is confirmed with the exact name in the sheet. A running
    /// machine is stopped gracefully first; if that fails nothing is deleted.
    func deleteMachine(_ item: Item, stopFirst: Bool) {
        machineDelete = nil
        guard !inFlight.contains(item.key) else { return }
        inFlight.insert(item.key)
        pending[item.key] = .removing
        rebuildRows()
        Task {
            if stopFirst {
                let stop = await Reply.request(
                    provider: "machine", ["stop", item.key], timeout: Reply.actionTimeout)
                if let error = stop.error {
                    finishMachineDelete(item, error: error)
                    return
                }
            }
            let reply = await Reply.request(
                provider: "machine", ["delete", item.key], timeout: Reply.actionTimeout)
            finishMachineDelete(item, error: reply.error, output: reply.output)
        }
    }

    private func finishMachineDelete(_ item: Item, error: String?, output: String? = nil) {
        if let error {
            pending[item.key] = nil
            inFlight.remove(item.key)
            settled.remove(item.key)
            rebuildRows()
            title = "Delete Machine"
            message = error
            showResult = true
            AccessibilityNotification.Announcement(
                "Deleting \(item.name) failed. \(error)").post()
        } else {
            settled.insert(item.key)
            AccessibilityNotification.Announcement(
                output ?? "Deleted \(item.name)").post()
        }
        inventory.invalidate(.machines)
        refresh = UUID()
    }

    /// Read-only summary built from the decoded row, so Inspect never spawns a
    /// process that `machine.rs` does not implement.
    func machineDescription(_ item: Item) -> String {
        let machine = item.machine
        var lines = [
            "Name: \(item.name)",
            "State: \(MachineState(item.state).title)",
            "Distro: \(item.source.isEmpty ? "Unknown" : item.source)",
        ]
        if let backend = machine?.backend { lines.append("Backend: \(backend)") }
        if let arch = machine?.arch { lines.append("Architecture: \(arch)") }
        if let cpus = machine?.cpus { lines.append("CPUs: \(cpus)") }
        if let memory = MachinePresentation.memory(machine?.memoryMiB) {
            lines.append("Memory: \(memory)")
        }
        if let disk = MachinePresentation.disk(
            virtual: machine?.diskVirtualGiB, used: machine?.diskUsedGiB) {
            lines.append("Disk: \(disk)")
        }
        if let user = machine?.sshUser, let host = machine?.sshHost,
           let port = machine?.sshPort {
            lines.append("SSH: \(user)@\(host):\(port)")
        }
        if let isolated = machine?.isolated {
            lines.append("Isolated: \(isolated ? "yes" : "no")")
        }
        if let created = machine?.createdAt { lines.append("Created: \(created)") }
        if let path = machine?.configPath { lines.append("Config: \(path)") }
        return lines.joined(separator: "\n")
    }

    /// Routes the shared command palette's machine for machine.
    func machineEngine(_ caption: String, _ arguments: [String]) {
        guard let item = rows.first(where: { $0.item.key == arguments.last })?.item
        else { return }
        switch arguments.first {
        case "start": machineAct("start", item)
        case "stop": machineAct("stop", item)
        case "delete": machineDelete = item
        case "logs": machineLogs = item
        case "ssh-config": copySSHConfig(item)
        case "inspect":
            title = "Inspect \(item.name)"
            message = machineDescription(item)
            showResult = true
        default:
            title = caption
            message = "\(caption) is not available for machines."
            showResult = true
        }
    }
}
