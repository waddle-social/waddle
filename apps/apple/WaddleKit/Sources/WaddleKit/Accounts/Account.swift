import Crypto
import Foundation

/// The stable handle of one signed-in identity: the first 16 hex digits of
/// `sha256(origin + "\n" + bareJID)`, the key every Waddle client derives
/// (Android `accountKey`). Credentials, outboxes and notification routes
/// are keyed by it, never by a JID alone: two servers can serve the same
/// JID text.
public struct AccountKey: Hashable, Sendable, Codable, CustomStringConvertible {
    public let rawValue: String

    public init(origin: URL, jid: BareJID) {
        let digest = SHA256.hash(data: Data("\(origin.absoluteString)\n\(jid.description)".utf8))
        rawValue = String(digest.map { String(format: "%02x", $0) }.joined().prefix(16))
    }

    /// A key read back from storage or a notification: 16 lowercase hex digits.
    public init?(rawValue: String) {
        guard rawValue.count == 16, rawValue.allSatisfy({ $0.isHexDigit && !$0.isUppercase }) else { return nil }
        self.rawValue = rawValue
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.singleValueContainer()
        guard let key = AccountKey(rawValue: try container.decode(String.self)) else {
            throw DecodingError.dataCorruptedError(in: container, debugDescription: "Invalid account key")
        }
        self = key
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.singleValueContainer()
        try container.encode(rawValue)
    }

    public var description: String { rawValue }
}

/// One account on this device: a server origin and the bare JID it signed
/// in as. Non-secret metadata only; the session credential lives in the
/// Keychain under the account's key.
public struct Account: Hashable, Sendable, Codable, Identifiable {
    /// Derived from `origin` and `jid`, never stored, so it cannot drift.
    public let key: AccountKey
    /// `https://host[:port]` (plain `http` only for a loopback server).
    public let origin: URL
    public let jid: BareJID
    public let addedAt: Date
    /// The server rejected the stored session: keep the account and its
    /// unsent messages, and ask the person to sign in again.
    public var needsSignIn: Bool

    public var id: AccountKey { key }

    /// What the account is called in a list: its tenant, the JID's domain.
    /// Never the server's host, which every tenant of one deployment shares.
    public var tenant: String { jid.domain }

    /// The server's host (and port), for telling accounts apart.
    public var serverName: String {
        guard let host = origin.host else { return origin.absoluteString }
        return origin.port.map { "\(host):\($0)" } ?? host
    }

    public init(origin: URL, jid: BareJID, addedAt: Date = .now, needsSignIn: Bool = false) {
        self.key = AccountKey(origin: origin, jid: jid)
        self.origin = origin
        self.jid = jid
        self.addedAt = addedAt
        self.needsSignIn = needsSignIn
    }

    private enum CodingKeys: String, CodingKey {
        case origin, jid, addedAt, needsSignIn
    }

    public init(from decoder: any Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        let raw = try container.decode(String.self, forKey: .origin)
        guard let origin = URL(string: raw), origin.host != nil else {
            throw DecodingError.dataCorruptedError(forKey: .origin, in: container, debugDescription: "Invalid origin")
        }
        self.init(
            origin: origin,
            jid: try container.decode(BareJID.self, forKey: .jid),
            addedAt: try container.decode(Date.self, forKey: .addedAt),
            needsSignIn: try container.decodeIfPresent(Bool.self, forKey: .needsSignIn) ?? false
        )
    }

    public func encode(to encoder: any Encoder) throws {
        var container = encoder.container(keyedBy: CodingKeys.self)
        try container.encode(origin.absoluteString, forKey: .origin)
        try container.encode(jid, forKey: .jid)
        try container.encode(addedAt, forKey: .addedAt)
        try container.encode(needsSignIn, forKey: .needsSignIn)
    }
}

/// Who a notification, push or call names, as precisely as it says.
public enum AccountTarget: Hashable, Sendable {
    /// A local notification this install posted, carrying the account key.
    case key(AccountKey)
    /// A push, whose node resolves to the registration's server and account.
    case origin(URL, BareJID)
    /// Only a JID (a notification posted before accounts had keys): it
    /// names an account only when exactly one account has that JID.
    case jid(BareJID)
}
