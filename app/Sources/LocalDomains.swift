import AppKit
import Foundation
import Security

/// Files behind Kiln's local domains: a local CA, one wildcard leaf and the
/// PKCS#12 bundle the TLS listener loads.
///
/// Nothing here runs until the user clicks Install. Keys live under
/// `~/.kiln/domains` (0700 directory, 0600 keys) and are generated with the
/// system `/usr/bin/openssl`, passed as separate arguments, never a shell word.
enum DomainCertificates {
    enum CertificateError: LocalizedError {
        case command(String, Int32, String)
        case inconsistent(String)

        var errorDescription: String? {
            switch self {
            case .command(let tool, let status, let message):
                "\(tool) failed (\(status)): \(message)"
            case .inconsistent(let name):
                "The \(name) files are incomplete. Uninstall and install again."
            }
        }
    }

    static let p12Password = "kiln-local"

    static var directory: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appending(path: ".kiln")
            .appending(path: "domains", directoryHint: .isDirectory)
    }

    static var caPEM: URL { directory.appending(path: "ca.pem") }
    static var caKey: URL { directory.appending(path: "ca.key") }
    static var leafPEM: URL { directory.appending(path: "leaf.pem") }
    static var leafKey: URL { directory.appending(path: "leaf.key") }
    static var p12: URL { directory.appending(path: "leaf.p12") }

    static var exists: Bool {
        FileManager.default.fileExists(atPath: caPEM.path)
    }

    /// Loads the leaf identity for the TLS listener. Reading the PKCS#12 file
    /// does not touch the keychain.
    static func loadIdentity() -> SecIdentity? {
        guard let data = try? Data(contentsOf: p12) else { return nil }
        var items: CFArray?
        let options = [kSecImportExportPassphrase as String: p12Password] as CFDictionary
        guard SecPKCS12Import(data as CFData, options, &items) == errSecSuccess,
              let list = items as? [[String: Any]], let first = list.first,
              let raw = first[kSecImportItemIdentity as String]
        else { return nil }
        return (raw as! SecIdentity)
    }

    /// Creates whatever is missing and always rewrites the PKCS#12 bundle.
    /// Called only from the explicit Install action.
    static func generateIfNeeded() throws {
        let manager = FileManager.default
        try manager.createDirectory(at: directory, withIntermediateDirectories: true)
        try manager.setAttributes([.posixPermissions: 0o700], ofItemAtPath: directory.path)

        let hasCAKey = manager.fileExists(atPath: caKey.path)
        let hasCAPEM = manager.fileExists(atPath: caPEM.path)
        guard hasCAKey == hasCAPEM else {
            throw CertificateError.inconsistent("certificate authority")
        }
        var madeCA = false
        if !hasCAKey {
            try generateCA()
            madeCA = true
        }

        let hasLeafKey = manager.fileExists(atPath: leafKey.path)
        let hasLeafPEM = manager.fileExists(atPath: leafPEM.path)
        guard hasLeafKey == hasLeafPEM else {
            throw CertificateError.inconsistent("leaf certificate")
        }
        if madeCA || !hasLeafKey {
            try generateLeaf()
        }
        try exportP12()

        for url in [caKey, leafKey, p12] {
            try manager.setAttributes([.posixPermissions: 0o600], ofItemAtPath: url.path)
        }
        try manager.setAttributes([.posixPermissions: 0o700], ofItemAtPath: directory.path)
    }

    /// Removes only Kiln's own directory, and only at the expected path.
    static func remove() {
        let home = FileManager.default.homeDirectoryForCurrentUser.standardizedFileURL.path
        let path = directory.standardizedFileURL.path
        guard path == home + "/.kiln/domains" else { return }
        try? FileManager.default.removeItem(at: directory)
    }

    private static func generateCA() throws {
        let config = directory.appending(path: "ca.cnf")
        let text = """
        [req]
        distinguished_name = dn
        prompt = no
        x509_extensions = v3_ca

        [dn]
        CN = Kiln Local CA

        [v3_ca]
        basicConstraints = critical,CA:TRUE,pathlen:0
        keyUsage = critical,keyCertSign,cRLSign
        subjectKeyIdentifier = hash
        """
        try Data(text.utf8).write(to: config, options: .atomic)
        defer { try? FileManager.default.removeItem(at: config) }
        // A key from `ecparam` imports on macOS; the encoding `req -newkey ec`
        // produces makes SecPKCS12Import abort, so the key is made separately.
        try run("/usr/bin/openssl", [
            "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", caKey.path,
        ])
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o600], ofItemAtPath: caKey.path
        )
        try run("/usr/bin/openssl", [
            "req", "-x509", "-new", "-key", caKey.path,
            "-days", "3650", "-out", caPEM.path,
            "-config", config.path, "-sha256",
        ])
    }

    private static func generateLeaf() throws {
        let config = directory.appending(path: "leaf.cnf")
        let csr = directory.appending(path: "leaf.csr")
        let text = """
        [req]
        distinguished_name = dn
        prompt = no

        [dn]
        CN = *.\(LocalDomainsInstaller.currentBase)

        [v3_leaf]
        basicConstraints = critical,CA:FALSE
        keyUsage = critical,digitalSignature
        extendedKeyUsage = serverAuth
        subjectAltName = @alt

        [alt]
        DNS.1 = *.\(LocalDomainsInstaller.currentBase)
        DNS.2 = \(LocalDomainsInstaller.currentBase)
        """
        try Data(text.utf8).write(to: config, options: .atomic)
        defer {
            try? FileManager.default.removeItem(at: config)
            try? FileManager.default.removeItem(at: csr)
        }
        try run("/usr/bin/openssl", [
            "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", leafKey.path,
        ])
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o600], ofItemAtPath: leafKey.path
        )
        try run("/usr/bin/openssl", [
            "req", "-new", "-key", leafKey.path, "-out", csr.path,
            "-config", config.path, "-sha256",
        ])
        try run("/usr/bin/openssl", [
            "x509", "-req", "-in", csr.path,
            "-CA", caPEM.path, "-CAkey", caKey.path, "-CAcreateserial",
            "-out", leafPEM.path, "-days", "365",
            "-extfile", config.path, "-extensions", "v3_leaf", "-sha256",
        ])
    }

    private static func exportP12() throws {
        try run("/usr/bin/openssl", [
            "pkcs12", "-export", "-out", p12.path,
            "-inkey", leafKey.path, "-in", leafPEM.path,
            "-certfile", caPEM.path,
            "-passout", "pass:" + p12Password,
        ])
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o600], ofItemAtPath: p12.path
        )
    }

    @discardableResult
    private static func run(_ tool: String, _ arguments: [String]) throws -> String {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: tool)
        process.arguments = arguments
        let output = Pipe()
        let errors = Pipe()
        process.standardOutput = output
        process.standardError = errors
        try process.run()
        let out = output.fileHandleForReading.readDataToEndOfFile()
        let err = errors.fileHandleForReading.readDataToEndOfFile()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            let message = String(decoding: err, as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            throw CertificateError.command(
                (tool as NSString).lastPathComponent,
                process.terminationStatus,
                message.isEmpty ? "no output" : String(message.prefix(300))
            )
        }
        return String(decoding: out, as: UTF8.self)
    }
}

/// Owns the explicit Install/Uninstall actions for `kiln.local`.
///
/// The file in /etc and the CA trust setting are changed only by a user click,
/// through one administrator prompt. Status reads are read-only. Nothing is
/// installed at launch.
@MainActor
final class LocalDomainsInstaller: ObservableObject {
    enum Outcome: Equatable {
        case idle
        case working(String)
        case finished(String)
        case failed(String)

        var text: String {
            switch self {
            case .idle: ""
            case .working(let text): text
            case .finished(let text): text
            case .failed(let text): text
            }
        }
    }

    struct Status: Equatable {
        var resolverInstalled = false
        var caCreated = false
        var caTrusted = false
        var certificateReady = false
    }

    static let shared = LocalDomainsInstaller()
    nonisolated static var currentBase: String {
        DomainHost.normalizeBase(
            UserDefaults.standard.string(forKey: "kiln.domainsProxy.baseDomain") ?? ""
        ) ?? DomainHost.defaultBase
    }

    static var resolverPath: String { "/etc/resolver/\(currentBase)" }
    static let resolverContents = """
    nameserver 127.0.0.1
    port 15353
    search_order 1
    timeout 1

    """

    @Published private(set) var outcome: Outcome = .idle
    @Published private(set) var status = Status()

    private init() {}

    var isWorking: Bool {
        if case .working = outcome { return true }
        return false
    }

    private var loginKeychain: String {
        FileManager.default.homeDirectoryForCurrentUser
            .appending(path: "Library/Keychains/login.keychain-db").path
    }

    /// Recomputes every state from disk and the keychain. Read-only, called on
    /// appear and after an action, never on a timer.
    func refresh() {
        var next = Status()
        next.resolverInstalled = Self.resolverContentsOnDisk() == Self.resolverContents
        next.caCreated = DomainCertificates.exists
        next.certificateReady = DomainCertificates.loadIdentity() != nil
        next.caTrusted = Self.caIsTrusted()
        status = next
    }

    // MARK: - Install

    func install() {
        guard !isWorking else { return }
        outcome = .working("Creating the local certificate…")
        do {
            try DomainCertificates.generateIfNeeded()
        } catch {
            outcome = .failed("Could not create the local certificate: \(error.localizedDescription)")
            refresh()
            return
        }
        outcome = .working("Waiting for administrator approval…")

        let keychain = Self.shellQuote(loginKeychain)
        let ca = Self.shellQuote(DomainCertificates.caPEM.path)
        let script = """
        resolver=failed
        trust=failed
        if [ ! -L /etc/resolver ] && [ ! -L /etc/resolver/kiln.local ] && { [ ! -e /etc/resolver/kiln.local ] || { /usr/bin/grep -qx 'nameserver 127.0.0.1' /etc/resolver/kiln.local && /usr/bin/grep -qx 'port 15353' /etc/resolver/kiln.local; }; }; then
          /bin/mkdir -p /etc/resolver && /usr/bin/printf '%s\\n' 'nameserver 127.0.0.1' 'port 15353' 'search_order 1' 'timeout 1' > /etc/resolver/kiln.local.kiln && /usr/sbin/chown root:wheel /etc/resolver/kiln.local.kiln && /bin/chmod 0644 /etc/resolver/kiln.local.kiln && /bin/mv /etc/resolver/kiln.local.kiln /etc/resolver/kiln.local && resolver=ok
        fi
        if /usr/bin/security add-trusted-cert -r trustRoot -k \(keychain) \(ca); then trust=ok; fi
        /usr/sbin/dscacheutil -flushcache >/dev/null 2>&1 || true
        /usr/bin/killall -HUP mDNSResponder >/dev/null 2>&1 || true
        /usr/bin/printf 'resolver=%s trust=%s\\n' "$resolver" "$trust"
        """

        let result = runAsAdministrator(script)
        guard result.ok else {
            outcome = .failed(result.output)
            refresh()
            return
        }
        let resolverOK = result.output.contains("resolver=ok")
        let trustOK = result.output.contains("trust=ok")
        refresh()
        switch (resolverOK, trustOK) {
        case (true, true):
            outcome = .finished("kiln.local is installed and the local CA is trusted for this user.")
        case (true, false):
            outcome = .failed("The resolver file was installed, but trusting the CA in the login keychain failed. Nothing else was changed.")
        case (false, true):
            outcome = .failed("The CA was trusted, but /etc/resolver/kiln.local was not written. Another tool may own that file.")
        case (false, false):
            outcome = .failed("Nothing was changed. The administrator command did not complete.")
        }
    }

    // MARK: - Uninstall

    func uninstall() {
        guard !isWorking else { return }
        outcome = .working("Waiting for administrator approval…")
        let keychain = Self.shellQuote(loginKeychain)
        let ca = Self.shellQuote(DomainCertificates.caPEM.path)
        let script = """
        resolver=absent
        trust=absent
        if [ -e /etc/resolver/kiln.local ]; then
          if [ ! -L /etc/resolver/kiln.local ] && /usr/bin/grep -qx 'nameserver 127.0.0.1' /etc/resolver/kiln.local && /usr/bin/grep -qx 'port 15353' /etc/resolver/kiln.local; then
            /bin/rm -f /etc/resolver/kiln.local && resolver=removed
          else
            resolver=kept-foreign
          fi
        fi
        if [ -f \(ca) ]; then
          if /usr/bin/security remove-trusted-cert -k \(keychain) \(ca) >/dev/null 2>&1; then trust=removed; else trust=kept; fi
        fi
        /usr/sbin/dscacheutil -flushcache >/dev/null 2>&1 || true
        /usr/bin/killall -HUP mDNSResponder >/dev/null 2>&1 || true
        /usr/bin/printf 'resolver=%s trust=%s\\n' "$resolver" "$trust"
        """

        let result = runAsAdministrator(script)
        guard result.ok else {
            outcome = .failed(result.output)
            refresh()
            return
        }
        let resolverGone = result.output.contains("resolver=removed")
            || result.output.contains("resolver=absent")
        let trustGone = result.output.contains("trust=removed")
            || result.output.contains("trust=absent")
        if result.output.contains("resolver=kept-foreign") {
            outcome = .failed("/etc/resolver/kiln.local belongs to another tool, so it was left untouched.")
        } else if resolverGone && trustGone {
            DomainCertificates.remove()
            outcome = .finished("kiln.local was removed. This Mac resolves it normally again.")
        } else {
            outcome = .failed("The CA could not be removed from the login keychain, so the certificate files were kept for a retry.")
        }
        refresh()
    }

    // MARK: - Read-only checks

    private static func resolverContentsOnDisk() -> String? {
        guard let data = FileManager.default.contents(atPath: resolverPath) else { return nil }
        return String(decoding: data, as: UTF8.self)
    }

    /// Compares Kiln's CA against the certificates that carry user trust
    /// settings. A certificate merely present in the keychain is not trusted,
    /// so presence alone is not enough.
    private static func caIsTrusted() -> Bool {
        guard let pem = try? String(contentsOf: DomainCertificates.caPEM, encoding: .utf8),
              let der = der(fromPEM: pem),
              let certificate = SecCertificateCreateWithData(nil, der as CFData)
        else { return false }
        var certificates: CFArray?
        guard SecTrustSettingsCopyCertificates(.user, &certificates) == errSecSuccess,
              let certificates
        else { return false }
        let target = SecCertificateCopyData(certificate) as Data
        guard let list = certificates as? [SecCertificate] else { return false }
        return list.contains { SecCertificateCopyData($0) as Data == target }
    }

    private static func der(fromPEM pem: String) -> Data? {
        let body = pem.split(separator: "\n")
            .filter { !$0.hasPrefix("-----") }
            .joined()
        return Data(base64Encoded: body)
    }


    /// Quotes one value for a POSIX shell. Paths come from the user's home
    /// directory, but they are still quoted instead of trusted.
    private static func shellQuote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    /// Runs one fixed shell program after the system's administrator prompt.
    /// The program is built here from constants and quoted paths only; no
    /// free-form text is ever passed in.
    private func runAsAdministrator(_ shell: String) -> (ok: Bool, output: String) {
        let escaped = shell
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        guard let script = NSAppleScript(
            source: "do shell script \"\(escaped)\" with administrator privileges"
        ) else {
            return (false, "Could not build the administrator request.")
        }
        var error: NSDictionary?
        let result = script.executeAndReturnError(&error)
        if let error {
            let number = (error["NSAppleScriptErrorNumber"] as? Int) ?? 0
            if number == -128 { return (false, "Cancelled.") }
            let message = (error["NSAppleScriptErrorMessage"] as? String)
                ?? "The administrator command failed."
            return (false, message)
        }
        return (true, result.stringValue ?? "")
    }
}
