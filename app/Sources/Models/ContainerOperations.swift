import Foundation

/// Pure validation shared by the container operation sheets. The engine
/// re-checks every value; these helpers only decide when the UI may submit
/// and explain what is wrong before a round trip.
enum ContainerOperations {
    static let maxNameLength = 128
    static let maxImageReferenceLength = 256
    static let maxPasswordBytes = 4096
    static let cpuRange = 1...64
    static let memoryRange = 16...65536
    static let stopTimeoutRange = 0...300
    static let defaultStopTimeout = 10
    static let killSignals = ["KILL", "TERM", "INT", "HUP", "QUIT", "USR1", "USR2", "STOP", "CONT"]

    private static func isAlphanumeric(_ character: Character) -> Bool {
        character.isASCII && (character.isLetter || character.isNumber)
    }

    static func containerNameProblem(
        _ value: String,
        label: String = "Container name"
    ) -> String? {
        guard !value.isEmpty else { return "Enter a \(label.lowercased())." }
        guard value.count <= maxNameLength else {
            return "\(label) must be at most \(maxNameLength) characters."
        }
        guard let first = value.first, isAlphanumeric(first) else {
            return "\(label) must start with a letter or digit."
        }
        guard value.allSatisfy({ isAlphanumeric($0) || "_.-".contains($0) }) else {
            return "\(label) may contain only letters, digits, '.', '_' and '-'."
        }
        return nil
    }

    static func renameProblem(current: String, newName: String) -> String? {
        if let problem = containerNameProblem(newName, label: "New name") {
            return problem
        }
        if newName == current {
            return "Enter a different name."
        }
        return nil
    }

    static func resourceLimitsProblem(cpus: Int, memoryMiB: Int) -> String? {
        guard cpuRange.contains(cpus) else {
            return "CPU limit must be between \(cpuRange.lowerBound) and \(cpuRange.upperBound)."
        }
        guard memoryRange.contains(memoryMiB) else {
            return "Memory limit must be between \(memoryRange.lowerBound) and \(memoryRange.upperBound) MiB."
        }
        return nil
    }

    static func imageReferenceProblem(_ value: String) -> String? {
        guard !value.isEmpty else { return "Enter an image reference." }
        guard value.count <= maxImageReferenceLength else {
            return "Image reference must be at most \(maxImageReferenceLength) characters."
        }
        guard !value.hasPrefix("-") else {
            return "Image reference must not start with '-'."
        }
        guard !value.contains(where: { $0.isWhitespace || $0 == "\0" }) else {
            return "Image reference must not contain spaces or control characters."
        }
        return nil
    }

    static func registryServerProblem(_ value: String) -> String? {
        guard !value.isEmpty else { return "Enter a registry server." }
        guard value.count <= 253 else {
            return "Registry server must be at most 253 characters."
        }
        guard !value.hasPrefix("-") else {
            return "Registry server must not start with '-'."
        }
        guard !value.contains(where: { $0.isWhitespace || $0 == "\0" }) else {
            return "Registry server must not contain whitespace."
        }
        guard !value.contains(where: { "/\\@".contains($0) }) else {
            return "Enter a registry host such as docker.io or registry.example.com:5000."
        }
        return nil
    }

    static func registryUsernameProblem(_ value: String) -> String? {
        guard !value.isEmpty else { return "Enter a registry username." }
        guard value.count <= 256 else {
            return "Registry username must be at most 256 characters."
        }
        guard !value.hasPrefix("-") else {
            return "Registry username must not start with '-'."
        }
        guard !value.contains(where: { $0.isWhitespace || $0 == "\0" }) else {
            return "Registry username must not contain whitespace."
        }
        return nil
    }

    static func registryPasswordProblem(_ value: String) -> String? {
        guard !value.isEmpty else { return "Enter a password or access token." }
        guard value.utf8.count <= maxPasswordBytes else {
            return "Password must be at most \(maxPasswordBytes) bytes."
        }
        guard !value.contains(where: { $0 == "\n" || $0 == "\r" || $0 == "\0" }) else {
            return "Password must not contain line breaks or control characters."
        }
        return nil
    }

    /// A full image reference for a row from either inventory. Apple reports
    /// the complete name in `name`; Docker splits repository and tag across
    /// `name` and `source`, so the two are joined here. Dangling images fall
    /// back to their id, which both tag and push commands accept.
    static func imageRowReference(
        name: String,
        source: String,
        key: String,
        runtime: Runtime
    ) -> String {
        let trimmedName = name.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSource = source.trimmingCharacters(in: .whitespacesAndNewlines)
        if runtime == .apple {
            return trimmedName.isEmpty ? key : trimmedName
        }
        guard !trimmedName.isEmpty, trimmedName != "<none>" else { return key }
        guard !trimmedSource.isEmpty, trimmedSource != "<none>" else { return trimmedName }
        return "\(trimmedName):\(trimmedSource)"
    }

    static func imageTagProblem(source: String, target: String) -> String? {
        if let problem = imageReferenceProblem(source) {
            return "Source image reference is invalid: \(problem)"
        }
        if let problem = imageReferenceProblem(target) {
            return problem
        }
        if source == target {
            return "Enter a different target reference."
        }
        return nil
    }

    static func stopTimeoutProblem(_ seconds: Int) -> String? {
        guard stopTimeoutRange.contains(seconds) else {
            return "Stop timeout must be between \(stopTimeoutRange.lowerBound) and \(stopTimeoutRange.upperBound) seconds."
        }
        return nil
    }

    /// Match the engine's signal allowlist and return the bare name both
    /// runtimes accept; accepts an optional leading `SIG`.
    static func normalizedKillSignal(_ value: String) -> String? {
        let upper = value.trimmingCharacters(in: .whitespacesAndNewlines).uppercased()
        let name = upper.hasPrefix("SIG") ? String(upper.dropFirst(3)) : upper
        return killSignals.contains(name) ? name : nil
    }

    /// A lowercase repository name derived from the container name, suitable
    /// as the default target for `docker commit`.
    static func defaultCommitReference(containerName: String) -> String {
        let allowed = Set("abcdefghijklmnopqrstuvwxyz0123456789._-")
        var slug = ""
        for character in containerName.lowercased() {
            let mapped: Character = allowed.contains(character) ? character : "-"
            if mapped == "-" && slug.last == "-" { continue }
            slug.append(mapped)
        }
        while let first = slug.first, "-._".contains(first) {
            slug.removeFirst()
        }
        while let last = slug.last, "-._".contains(last) {
            slug.removeLast()
        }
        if slug.count > 48 {
            slug = String(slug.prefix(48))
            while let last = slug.last, "-._".contains(last) {
                slug.removeLast()
            }
        }
        return "kiln/\(slug.isEmpty ? "container" : slug):latest"
    }
}

extension Resource {
    /// Engine resource kind for inspect and prune commands. Kubernetes and
    /// machine rows have their own views and return nil.
    var engineResourceKind: String? {
        switch self {
        case .containers: "container"
        case .images: "image"
        case .networks: "network"
        case .volumes: "volume"
        default: nil
        }
    }
}

/// A per-kind destructive cleanup offered in Storage for both runtimes. The
/// raw value is the engine's resource kind.
enum ResourcePruneKind: String, CaseIterable, Identifiable {
    case container
    case image
    case network
    case volume

    var id: String { rawValue }

    var title: String {
        switch self {
        case .container: "Stopped Containers"
        case .image: "Unused Images"
        case .network: "Unused Networks"
        case .volume: "Unused Volumes"
        }
    }

    var confirmationTitle: String {
        switch self {
        case .container: "Remove all stopped containers?"
        case .image: "Remove all unused images?"
        case .network: "Remove all unused networks?"
        case .volume: "Remove all unused volumes?"
        }
    }

    var message: String {
        switch self {
        case .container:
            "This permanently removes every stopped container. Running and paused containers are kept; images and volumes are not touched."
        case .image:
            "This permanently removes every image not used by a container, including tagged images. Running containers are not affected."
        case .network:
            "This removes networks that have no containers attached. Built-in networks are kept by the runtime."
        case .volume:
            "This permanently deletes every volume not referenced by a container, including its stored data. This cannot be undone."
        }
    }

    var buttonTitle: String {
        switch self {
        case .container: "Prune Containers"
        case .image: "Prune Images"
        case .network: "Prune Networks"
        case .volume: "Prune Volumes"
        }
    }
}
