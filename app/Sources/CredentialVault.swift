import Foundation
import Security

/// macOS Keychain-backed store for container registry credentials.
///
/// Passwords are stored as generic password items under the `com.kiln.registry`
/// service and are never written to disk in plaintext or logged by Kiln.
enum CredentialVault {
    struct Entry: Equatable, Identifiable {
        var id: String { registry }
        let registry: String
        let username: String
    }

    private static let service = "com.kiln.registry"

    /// Stores or updates a registry login in the user's login keychain.
    @discardableResult
    static func save(registry: String, username: String, password: String) -> Bool {
        let host = registry.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !host.isEmpty, !username.isEmpty, let secret = password.data(using: .utf8) else {
            return false
        }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: host,
        ]
        let attributes: [String: Any] = [
            kSecAttrLabel as String: "Kiln Registry (\(host))",
            kSecAttrGeneric as String: Data(username.utf8),
            kSecValueData as String: secret,
        ]
        let status = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound {
            var item = query
            for (k, v) in attributes { item[k] = v }
            return SecItemAdd(item as CFDictionary, nil) == errSecSuccess
        }
        return status == errSecSuccess
    }

    /// Reads the stored username and password for a registry, if present.
    static func load(registry: String) -> (username: String, password: String)? {
        let host = registry.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !host.isEmpty else { return nil }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: host,
            kSecReturnAttributes as String: true,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let dict = result as? [String: Any],
              let passwordData = dict[kSecValueData as String] as? Data,
              let password = String(data: passwordData, encoding: .utf8)
        else { return nil }
        let username = (dict[kSecAttrGeneric as String] as? Data)
            .flatMap { String(data: $0, encoding: .utf8) } ?? ""
        return (username: username, password: password)
    }

    /// Deletes the saved credentials for a registry.
    @discardableResult
    static func delete(registry: String) -> Bool {
        let host = registry.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !host.isEmpty else { return false }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: host,
        ]
        let status = SecItemDelete(query as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }

    /// Lists saved registries and their usernames without reading passwords.
    static func listEntries() -> [Entry] {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecReturnAttributes as String: true,
            kSecMatchLimit as String: kSecMatchLimitAll,
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let rows = result as? [[String: Any]]
        else { return [] }
        return rows.compactMap { dict in
            guard let host = dict[kSecAttrAccount as String] as? String else { return nil }
            let username = (dict[kSecAttrGeneric as String] as? Data)
                .flatMap { String(data: $0, encoding: .utf8) } ?? ""
            return Entry(registry: host, username: username)
        }.sorted { $0.registry < $1.registry }
    }
}
