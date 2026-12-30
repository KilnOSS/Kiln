import Foundation

/// Outcome of asking GitHub for the newest Kiln release.
enum UpdateStatus: Equatable, Sendable {
    case upToDate
    case updateAvailable(version: String, url: URL, notes: String? = nil)
    case failed(message: String)
}

/// A small, dependency-free semantic version. Accepts a leading `v`, a numeric
/// core (`1`, `1.2`, `1.2.3`) and an optional `-prerelease` suffix. Build
/// metadata (`+...`) is parsed but ignored, as SemVer specifies.
///
/// Kept separate from the network code so the ordering rules can be tested
/// without a URLSession.
struct SemanticVersion: Comparable, Sendable, CustomStringConvertible {
    let components: [Int]
    let prerelease: [String]

    init?(_ raw: String) {
        var text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if text.first == "v" || text.first == "V" { text.removeFirst() }
        if let plus = text.firstIndex(of: "+") { text = String(text[..<plus]) }

        var prerelease: [String] = []
        if let dash = text.firstIndex(of: "-") {
            prerelease = text[text.index(after: dash)...]
                .split(separator: ".", omittingEmptySubsequences: false)
                .map(String.init)
            text = String(text[..<dash])
        }

        let parts = text.split(separator: ".", omittingEmptySubsequences: false)
        var components: [Int] = []
        components.reserveCapacity(parts.count)
        for part in parts {
            guard let number = Int(part), number >= 0 else { return nil }
            components.append(number)
        }
        guard !components.isEmpty else { return nil }
        self.components = components
        self.prerelease = prerelease
    }

    var description: String {
        let core = components.map(String.init).joined(separator: ".")
        return prerelease.isEmpty ? core : core + "-" + prerelease.joined(separator: ".")
    }

    /// Missing components compare as zero, so `1.2` equals `1.2.0`.
    static func < (lhs: SemanticVersion, rhs: SemanticVersion) -> Bool {
        for index in 0..<max(lhs.components.count, rhs.components.count) {
            let left = index < lhs.components.count ? lhs.components[index] : 0
            let right = index < rhs.components.count ? rhs.components[index] : 0
            if left != right { return left < right }
        }
        // A pre-release sorts before the release it leads up to.
        switch (lhs.prerelease.isEmpty, rhs.prerelease.isEmpty) {
        case (true, true): return false
        case (true, false): return false
        case (false, true): return true
        case (false, false): break
        }
        for (left, right) in zip(lhs.prerelease, rhs.prerelease) where left != right {
            switch (Int(left), Int(right)) {
            case let (leftNumber?, rightNumber?): return leftNumber < rightNumber
            // Numeric identifiers always have lower precedence than text.
            case (_?, nil): return true
            case (nil, _?): return false
            default: return left < right
            }
        }
        return lhs.prerelease.count < rhs.prerelease.count
    }

    static func == (lhs: SemanticVersion, rhs: SemanticVersion) -> Bool {
        !(lhs < rhs) && !(rhs < lhs)
    }
}

enum UpdateChecker {
    static let releasesURL = URL(string: "https://api.github.com/repos/KilnOSS/Kiln/releases/latest")!

    private struct Release: Decodable {
        let tagName: String
        let htmlURL: URL
        let prerelease: Bool
        let body: String?

        enum CodingKeys: String, CodingKey {
            case tagName = "tag_name"
            case htmlURL = "html_url"
            case prerelease
            case body
        }
    }

    /// The running bundle's marketing version, with a safe fallback for tests
    /// and command-line builds that have no Info.plist.
    static var currentVersion: String {
        Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "0.0.0"
    }

    /// One request per call, with no timer and no polling. The caller decides
    /// when to ask: the app may call this once at launch when automatic checks
    /// are enabled, and Settings calls it on demand.
    static func check(currentVersion: String = currentVersion,
                      session: URLSession = .shared) async -> UpdateStatus {
        var request = URLRequest(url: releasesURL)
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        // Short enough to feel responsive, long enough for a slow connection.
        request.timeoutInterval = 10

        do {
            let (data, response) = try await session.data(for: request)
            guard let http = response as? HTTPURLResponse else {
                return .failed(message: "GitHub returned an unexpected response. Try again later.")
            }
            guard http.statusCode == 200 else {
                return .failed(message: "GitHub returned HTTP \(http.statusCode). Try again later.")
            }

            let release = try JSONDecoder().decode(Release.self, from: data)
            guard let latest = SemanticVersion(release.tagName),
                  let running = SemanticVersion(currentVersion) else {
                return .failed(message: "Could not read the published version numbers.")
            }
            guard latest > running else { return .upToDate }
            // `releases/latest` excludes pre-releases, but label one honestly
            // if the API ever returns it.
            let version = release.prerelease ? "\(release.tagName) (pre-release)" : release.tagName
            let trimmedNotes = release.body?
                .trimmingCharacters(in: .whitespacesAndNewlines)
                .prefix(600)
                .description
            return .updateAvailable(
                version: version,
                url: release.htmlURL,
                notes: (trimmedNotes?.isEmpty == false) ? trimmedNotes : nil
            )
        } catch let error as URLError {
            return .failed(message: "Could not reach GitHub (\(error.localizedDescription)). Check your network connection and try again.")
        } catch {
            return .failed(message: "The update check failed: \(error.localizedDescription)")
        }
    }
}

extension UpdateStatus {
    var title: String {
        switch self {
        case .upToDate: return "Kiln is up to date"
        case .updateAvailable: return "Update available"
        case .failed: return "Update check failed"
        }
    }

    var message: String {
        switch self {
        case .upToDate:
            return "Kiln \(UpdateChecker.currentVersion) is the latest version."
        case let .updateAvailable(version, _, notes):
            let base = "Kiln \(version) is available. You are running \(UpdateChecker.currentVersion)."
            if let notes {
                return "\(base)\n\n\(notes)"
            }
            return base
        case let .failed(message):
            return message
        }
    }

    var downloadURL: URL? {
        if case let .updateAvailable(_, url, _) = self { return url }
        return nil
    }
}
