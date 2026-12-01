import Foundation

/// What the remote marker says about a person on another server: shown
/// after their name wherever authors render, so a name looked up over
/// federation is never mistaken for one of this server's accounts.
public struct RemoteMarker: Hashable, Sendable {
    /// The accessible name of the marker.
    public static let accessibilityLabel = "Remote user"

    /// The person's full bare address.
    public let jid: BareJID
    /// Their home server.
    public let domain: String

    /// Hover and click text: the full address and the home server.
    public var detail: String {
        "\(jid)\nHome server: \(domain)"
    }

    /// What VoiceOver reads after the label.
    public var accessibilityValue: String {
        "\(jid), home server \(domain)"
    }
}

/// Who counts as remote: a person's bare JID whose domain differs from the
/// account's own. Never a local person, an anonymous occupant (no real
/// JID), or a room address.
public enum RemoteUser {
    /// The marker for `jid`, nil for a local person, no address, an
    /// address without a localpart (a server or service) or a room.
    /// `isRoom` says whether the address is a room.
    public static func marker(
        for jid: BareJID?,
        accountDomain: String?,
        isRoom: (BareJID) -> Bool = { _ in false }
    ) -> RemoteMarker? {
        guard let jid, jid.localpart != nil, let accountDomain else { return nil }
        guard jid.domain != accountDomain.lowercased(), !isRoom(jid) else { return nil }
        return RemoteMarker(jid: jid, domain: jid.domain)
    }

    /// Whether `jid` is a person on another server.
    public static func isRemote(
        _ jid: BareJID?, accountDomain: String?, isRoom: (BareJID) -> Bool = { _ in false }
    ) -> Bool {
        marker(for: jid, accountDomain: accountDomain, isRoom: isRoom) != nil
    }
}
