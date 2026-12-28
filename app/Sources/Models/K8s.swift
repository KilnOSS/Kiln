import Foundation

struct K8sStatusPresentation: Equatable {
    let phase: String
    let title: String
    let canStart: Bool
    let canManageKubeconfig: Bool
    let symbol: String
    let detail: String?

    init(item: Item?, error: String?) {
        let meta = item?.k8s
        phase = meta?.phase ?? (error == nil ? "unknown" : "error")
        let installed = meta?.isInstalled ?? false
        canStart = phase == "stopped"
        canManageKubeconfig = installed

        var parts = ["Kubernetes", installed ? "installed" : "not installed"]
        switch phase {
        case "running": parts.append("running")
        case "starting": parts.append("starting")
        case "stopped": parts.append("stopped")
        case "disabled": parts.append("not set up")
        default: parts.append("unavailable")
        }
        if let version = meta?.version, !version.isEmpty {
            parts.append("k3s \(version)")
        }
        title = parts.joined(separator: " · ")

        switch phase {
        case "running": symbol = "checkmark.circle.fill"
        case "starting": symbol = "clock"
        case "stopped": symbol = "pause.circle"
        case "disabled": symbol = "circle.dashed"
        default: symbol = "exclamationmark.triangle.fill"
        }

        if let value = item?.detail, !value.isEmpty {
            detail = value
        } else if let error, !error.isEmpty {
            detail = error
        } else {
            detail = nil
        }
    }
}

extension K8sMeta {
    var isInstalled: Bool {
        version != nil || phase == "running" || phase == "starting" || phase == "stopped"
    }

    var isRunning: Bool { phase == "running" }
    var isStopped: Bool { phase == "stopped" }
    var isDisabled: Bool { phase == "disabled" }
}

/// One loopback forward that this session started, remembered so the Services
/// page can show its local URL and offer an explicit Stop. It is never restored
/// at launch: the engine's tunnels are owned by the user, not by the UI.
struct K8sForward: Identifiable, Equatable, Sendable {
    let localPort: UInt16
    let remotePort: UInt16
    /// `svc/<name>` for the service this forward was started from.
    let target: String
    let namespace: String

    var id: UInt16 { localPort }
    var url: URL {
        URL(string: "http://127.0.0.1:\(localPort)") ?? URL(fileURLWithPath: "/")
    }
    var mapping: String {
        "127.0.0.1:\(localPort) → \(target):\(remotePort)"
    }
}

/// What the forward sheet was opened for.
struct K8sForwardRequest: Identifiable {
    let id = UUID()
    let namespace: String
    let service: String
    let remotePorts: [UInt16]

    var target: String { "svc/\(service)" }
}

/// A pod whose logs are open in the bounded log sheet.
struct PodLogTarget: Identifiable, Equatable {
    let namespace: String
    let pod: String

    var id: String { "\(namespace)/\(pod)" }
}

/// The Kiln kubeconfig path plus the engine's non-secret action text.
struct KubeconfigInfo: Identifiable {
    let id = UUID()
    let path: String
}

enum K8sPorts {
    /// Service port text looks like `80/TCP` or `80/TCP → 8080`. Only the
    /// leading service port is meaningful for a forward default.
    static func numbers(_ ports: [String]?) -> [UInt16] {
        var seen = Set<UInt16>()
        return (ports ?? []).compactMap { text in
            let digits = text.prefix { $0.isNumber }
            guard let port = UInt16(digits), port > 0, seen.insert(port).inserted else {
                return nil
            }
            return port
        }
    }

    static func firstFree(from start: UInt16, taken: Set<UInt16>) -> UInt16 {
        var port = max(start, 1024)
        while taken.contains(port), port < .max { port += 1 }
        return port
    }
}

enum K8sLogText {
    /// Filtered text, match count and displayed line count from one pass.
    struct Result: Equatable {
        let text: String
        let matches: Int
        let lines: Int
    }

    private static func matches(_ text: String, query: String) -> [Substring] {
        text
            .split(separator: "\n", omittingEmptySubsequences: false)
            .filter { $0.localizedCaseInsensitiveContains(query) }
    }

    private static func nonEmptyLineCount(_ text: String) -> Int {
        var count = 0
        var inLine = false
        for byte in text.utf8 {
            if byte == 0x0A {
                if inLine {
                    count += 1
                    inLine = false
                }
            } else {
                inLine = true
            }
        }
        return inLine ? count + 1 : count
    }

    /// Keep only lines that contain `query`, preserving their order. An empty
    /// query returns the bounded text unchanged.
    static func filtered(_ text: String, query: String) -> String {
        guard !query.isEmpty else { return text }
        return matches(text, query: query).joined(separator: "\n")
    }

    static func matchCount(_ text: String, query: String) -> Int {
        guard !query.isEmpty else { return 0 }
        return matches(text, query: query).count
    }

    /// The sheet's display text, match count and line count share one split
    /// and one search pass instead of repeating them for every label.
    static func result(_ text: String, query: String) -> Result {
        guard !query.isEmpty else {
            return Result(text: text, matches: 0, lines: nonEmptyLineCount(text))
        }
        let keep = matches(text, query: query)
        return Result(
            text: keep.joined(separator: "\n"),
            matches: keep.count,
            lines: keep.count
        )
    }
}
