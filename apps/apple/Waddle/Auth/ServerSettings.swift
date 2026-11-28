import Foundation
import WaddleKit

/// The server the sign-in screen offers, the accounts on this device, and
/// this install's XMPP resource.
enum ServerSettings {
    /// The XMPP domain signed in to until the person picks another. It is
    /// resolved to its server through `HomeServerDiscovery` (XEP-0156).
    static let defaultDomain = "waddle.social"

    private static let serverKey = "waddle.apple.server"
    private static let resourceKey = "waddle.apple.resource"
    private static let accountsKey = "waddle.apple.accounts"

    /// The server the sign-in screen starts on, once one has been saved:
    /// the last one signed in to or picked there. Each account keeps its
    /// own server.
    static var stored: URL? {
        UserDefaults.standard.string(forKey: serverKey).flatMap(URL.init(string:))
    }

    /// The saved server, or the default domain's own origin (the discovery
    /// fallback) until the default has been resolved.
    static var current: URL {
        stored ?? URL(string: "https://\(defaultDomain)")!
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


/// Resolves what the person types on the sign-in screen (a domain such as
/// `rawkode.chat`, an address such as `alice@rawkode.chat`, or a server
/// URL) to the origin of their Waddle server.
///
/// The rules are the shared Rust client's XEP-0156 lookup, the same the web,
/// Android and Linux apps use: the domain's host-meta names the server's
/// WebSocket endpoint, whose origin serves the HTTP API, and without
/// host-meta the domain itself is the server. Only the two GETs happen here.
enum HomeServerDiscovery {
    static func resolve(_ input: String, session: URLSession = .shared) async throws -> URL {
        let lookup: WaddleHomeServerLookup
        do {
            lookup = try WaddleHomeServerLookup(input: input)
        } catch let error as WaddleHomeServerInputError {
            throw error == .InsecureScheme ? AuthClientError.insecureServerURL : AuthClientError.invalidServerURL
        }
        let jsonAddress = lookup.hostMetaJsonUrl()
        let xrdAddress = lookup.hostMetaXrdUrl()
        async let json = body(of: jsonAddress, session: session)
        async let xrd = body(of: xrdAddress, session: session)
        let discovered = lookup.resolve(hostMetaJson: await json, hostMetaXrd: await xrd)
        guard let origin = URL(string: discovered.origin) else { throw AuthClientError.invalidServerURL }
        return origin
    }

    /// The body of a successful GET, or nil for any failure.
    private static func body(of address: String, session: URLSession) async -> String? {
        guard let url = URL(string: address) else { return nil }
        var request = URLRequest(url: url, timeoutInterval: 10)
        request.httpShouldHandleCookies = false
        guard let result = try? await session.data(for: request),
              let status = (result.1 as? HTTPURLResponse)?.statusCode,
              (200..<300).contains(status)
        else { return nil }
        return String(data: result.0, encoding: .utf8)
    }
}
