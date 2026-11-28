import Foundation
import WaddleKit

/// The server the sign-in screen offers, the accounts on this device, and
/// this install's XMPP resource.
enum ServerSettings {
    static let defaultServer = URL(string: "https://xmpp.waddle.social")!

    private static let serverKey = "waddle.apple.server"
    private static let resourceKey = "waddle.apple.resource"
    private static let accountsKey = "waddle.apple.accounts"

    /// The server the sign-in screen starts on: the last one signed in to
    /// or picked there. Each account keeps its own server.
    static var current: URL {
        UserDefaults.standard.string(forKey: serverKey).flatMap(normalized(from:)) ?? defaultServer
    }

    /// Non-secret metadata; each account's credential is in the Keychain.
    static var accounts: AccountRegistry {
        AccountRegistry(data: UserDefaults.standard.data(forKey: accountsKey))
    }

    static func save(_ accounts: AccountRegistry) {
        UserDefaults.standard.set(accounts.encoded(), forKey: accountsKey)
    }

    static func save(_ server: URL) {
        UserDefaults.standard.set(server.absoluteString, forKey: serverKey)
    }

    /// `https://host[:port]` from user input, or nil when it isn't a URL.
    /// Plain `http` is accepted only for a loopback development server:
    /// sign-in and the session credential never cross the network in
    /// cleartext.
    static func normalized(from input: String) -> URL? {
        let trimmed = input.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        let candidate = trimmed.contains("://") ? trimmed : "https://\(trimmed)"
        guard var components = URLComponents(string: candidate),
              let scheme = components.scheme?.lowercased(),
              let host = components.host, !host.isEmpty,
              scheme == "https" || (scheme == "http" && isLoopback(host))
        else { return nil }
        components.path = ""
        components.query = nil
        components.fragment = nil
        return components.url
    }

    /// `localhost`, `::1`, or a literal IPv4 address in 127.0.0.0/8. A DNS
    /// name that merely starts with "127." is not loopback.
    private static func isLoopback(_ host: String) -> Bool {
        let bare = host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        if bare == "localhost" || bare == "::1" {
            return true
        }
        let octets = bare.split(separator: ".", omittingEmptySubsequences: false)
        guard octets.count == 4,
              octets.allSatisfy({ !$0.isEmpty && $0.allSatisfy(\.isASCII) && $0.allSatisfy(\.isNumber) && UInt8($0) != nil })
        else { return false }
        return octets.first == "127"
    }

    /// A random resource per install. Full JIDs are visible to contacts and
    /// room occupants, so nothing credential-derived may appear here.
    static var resource: String {
        if let stored = UserDefaults.standard.string(forKey: resourceKey) {
            return stored
        }
        let created = "waddle-\(platformTag)-\(UUID().uuidString.prefix(8).lowercased())"
        UserDefaults.standard.set(created, forKey: resourceKey)
        return created
    }

    private static var platformTag: String {
        #if os(macOS)
        return "mac"
        #else
        return "ios"
        #endif
    }
}
