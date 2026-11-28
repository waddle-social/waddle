import Foundation
import Security
import WaddleKit

/// Keeps session credentials in the Keychain, one item per account
/// (server origin and JID). The session id is an XMPP bearer token; it
/// never goes to UserDefaults.
enum CredentialStore {
    private static let service = "social.waddle.session"

    enum SessionIDRead: Equatable {
        case stored(String)
        case missing
        case unavailable
    }

    static func readSessionID(for account: AccountKey) -> SessionIDRead {
        read(itemAccount(account))
    }

    /// False when the Keychain did not keep it.
    @discardableResult
    static func save(_ sessionID: String, for account: Account) -> Bool {
        save(sessionID, as: itemAccount(account.key), label: "\(account.jid) on \(account.serverName)")
    }

    static func remove(for account: AccountKey) {
        SecItemDelete(baseQuery(itemAccount(account)) as CFDictionary)
    }

    // MARK: - Before accounts

    /// A build without accounts kept one item per server, not knowing the
    /// JID until the session was restored. Read once at launch, moved to
    /// the account it restores, then removed.
    static func readLegacySessionID(for server: URL) -> SessionIDRead {
        read(server.absoluteString)
    }

    static func removeLegacy(for server: URL) {
        SecItemDelete(baseQuery(server.absoluteString) as CFDictionary)
    }

    // MARK: - Keychain

    /// After a reboot, AfterFirstUnlock items exist but cannot be read yet.
    /// Only a missing item is evidence that the person is signed out.
    static func sessionIDRead(status: OSStatus, data: Data?) -> SessionIDRead {
        if status == errSecItemNotFound { return .missing }
        guard status == errSecSuccess, let data,
              let value = String(data: data, encoding: .utf8), !value.isEmpty
        else { return .unavailable }
        return .stored(value)
    }

    /// Account items are `account:<key>`; a legacy item's attribute is a
    /// server URL, so the two never collide.
    private static func itemAccount(_ account: AccountKey) -> String {
        "account:\(account.rawValue)"
    }

    private static func read(_ itemAccount: String) -> SessionIDRead {
        var query = baseQuery(itemAccount)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        return sessionIDRead(status: status, data: result as? Data)
    }

    private static func save(_ sessionID: String, as itemAccount: String, label: String) -> Bool {
        let data = Data(sessionID.utf8)
        let query = baseQuery(itemAccount)
        let update: [String: Any] = [kSecValueData as String: data]
        let status = SecItemUpdate(query as CFDictionary, update as CFDictionary)
        guard status == errSecItemNotFound else { return status == errSecSuccess }
        var insert = query
        insert[kSecValueData as String] = data
        insert[kSecAttrLabel as String] = label
        insert[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
        return SecItemAdd(insert as CFDictionary, nil) == errSecSuccess
    }

    private static func baseQuery(_ itemAccount: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: itemAccount,
        ]
    }
}
