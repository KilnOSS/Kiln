import Foundation

/// The canonical machine state reported by `machine list`, mapped to display
/// text. Unknown values are treated as unreachable rather than as running.
enum MachineState: String, CaseIterable, Sendable {
    case stopped, running, unreachable, absent

    init(_ raw: String) {
        self = MachineState(rawValue: raw) ?? .unreachable
    }

    var title: String {
        switch self {
        case .stopped: "Stopped"
        case .running: "Running"
        case .unreachable: "Unreachable"
        case .absent: "Not Found"
        }
    }

    var symbol: String {
        switch self {
        case .stopped: "stop.circle"
        case .running: "play.circle.fill"
        case .unreachable: "exclamationmark.triangle"
        case .absent: "questionmark.circle"
        }
    }

    /// Start is refused for a running or unreachable machine; stop is only
    /// meaningful while a VM process exists.
    var canStart: Bool { self == .stopped }
    var canStop: Bool { self == .running || self == .unreachable }
    /// SSH material is only offered while the machine answers.
    var canSSH: Bool { self == .running }
}

/// Presentation and validation helpers for machine rows. Kept as a namespace
/// so no formatter is constructed inside a row body.
enum MachinePresentation {
    static func distroSymbol(_ distro: String?) -> String {
        switch distro?.lowercased() {
        case "ubuntu": "circle.hexagongrid"
        case "debian": "circle.grid.cross"
        case "fedora": "f.circle"
        case "alpine": "mountain.2"
        case "arch": "triangle"
        case "rocky", "alma", "almalinux": "m.circle"
        default: "terminal"
        }
    }

    static func memory(_ mib: Int?) -> String? {
        guard let mib else { return nil }
        return mib % 1024 == 0 ? "\(mib / 1024) GB" : "\(mib) MiB"
    }

    /// "used / virtual" whenever usage is known, otherwise only the virtual
    /// size. A virtual size is never presented as if it were used.
    static func disk(virtual: Double?, used: Double?) -> String? {
        let size = { (gib: Double) -> String in
            gib.rounded() == gib ? "\(Int(gib)) GB" : String(format: "%.1f GB", gib)
        }
        switch (virtual, used) {
        case let (virtual?, used?): return "\(size(used)) / \(size(virtual))"
        case let (virtual?, nil): return "Virtual \(size(virtual))"
        default: return nil
        }
    }

    /// One line under the machine name: CPUs, memory and disk, skipping the
    /// parts the engine did not report.
    static func summary(_ info: MachineInfo?, fallback: String?) -> String {
        guard let info else { return fallback ?? "" }
        var parts: [String] = []
        if let cpus = info.cpus { parts.append("\(cpus) CPU") }
        if let memory = memory(info.memoryMiB) { parts.append(memory) }
        if let disk = disk(virtual: info.diskVirtualGiB, used: info.diskUsedGiB) {
            parts.append(disk)
        }
        return parts.isEmpty ? (fallback ?? "") : parts.joined(separator: " · ")
    }

    /// The same rules the engine enforces, checked early for inline feedback.
    static func nameProblem(_ name: String, existing: [String] = []) -> String? {
        if name.isEmpty { return "Enter a name." }
        if name.count > 63 { return "Use at most 63 characters." }
        if name == "_images" { return "That name is reserved." }
        if existing.contains(name) { return "A machine with that name already exists." }
        let allowed = name.allSatisfy { character in
            character.isASCII
                && (character.isLowercase || character.isNumber || character == "-")
        }
        if !allowed { return "Use lowercase letters, digits and hyphens only." }
        guard let first = name.first, let last = name.last,
              first.isLowercase || first.isNumber,
              last.isLowercase || last.isNumber else {
            return "Start and end with a lowercase letter or digit."
        }
        return nil
    }
}

extension Row {
    var machineState: MachineState { MachineState(item.state) }
    var machineInfo: MachineInfo? { item.machine }
    var machineRunning: Bool { pendingLabel == nil && machineState == .running }
}
