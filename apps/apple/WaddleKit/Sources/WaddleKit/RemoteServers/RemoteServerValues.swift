import Foundation

/// A Space on another server: where its Spaces service is, and its PubSub node.
public struct RemoteSpaceAddress: Hashable, Sendable {
    public let service: BareJID
    public let node: String

    public init(service: BareJID, node: String) {
        self.service = service
        self.node = node
    }

    /// A stable key for the Space, as `joinedSpaceKey` is on the web.
    public var key: String { "\(service.description):\(node)" }

    /// The server the Space belongs to.
    public var serverDomain: String { RemoteServerName.domain(forHost: service.domain) }
}

/// A room a server or a Space lists.
public struct RemoteRoomListing: Hashable, Sendable, Identifiable {
    public let jid: BareJID
    public let name: String?
    /// The browsed server itself hosts the room, so adding the Space or the
    /// server joins it. False for a room a Space lists on another server:
    /// shown, never joined in bulk.
    public let joinable: Bool

    public init(jid: BareJID, name: String?, joinable: Bool) {
        self.jid = jid
        self.name = name
        self.joinable = joinable
    }

    public var id: BareJID { jid }
    public var title: String { name.flatMap { $0.isEmpty ? nil : $0 } ?? jid.description }
}

/// A Space on a browsed server, with the rooms it lists.
public struct RemoteSpaceListing: Hashable, Sendable, Identifiable {
    public let address: RemoteSpaceAddress
    public let title: String?
    public let summary: String?
    /// Nil when the Space's rooms could not be read.
    public let rooms: [RemoteRoomListing]?

    public init(address: RemoteSpaceAddress, title: String?, summary: String?, rooms: [RemoteRoomListing]?) {
        self.address = address
        self.title = title
        self.summary = summary
        self.rooms = rooms
    }

    public var id: String { address.key }
    public var displayName: String { title.flatMap { $0.isEmpty ? nil : $0 } ?? address.node }
}

/// What browsing another server found.
public struct RemoteServerListing: Hashable, Sendable {
    public let domain: String
    public let spaces: [RemoteSpaceListing]
    /// Public rooms that no listed Space holds.
    public let looseRooms: [RemoteRoomListing]

    public init(domain: String, spaces: [RemoteSpaceListing], looseRooms: [RemoteRoomListing]) {
        self.domain = domain
        self.spaces = spaces
        self.looseRooms = looseRooms
    }

    public var hasNothingToAdd: Bool { spaces.isEmpty && looseRooms.isEmpty }
}

/// What adding a channel, Space or server did.
public struct RemoteAddOutcome: Hashable, Sendable {
    public let followed: [RemoteSpaceAddress]
    public let joined: [BareJID]
    public let failed: [BareJID]
    /// Rooms listed on another server, left alone.
    public let otherServer: [BareJID]

    public init(followed: [RemoteSpaceAddress], joined: [BareJID], failed: [BareJID], otherServer: [BareJID]) {
        self.followed = followed
        self.joined = joined
        self.failed = failed
        self.otherServer = otherServer
    }

    /// One line for the status under the button.
    public var summary: String {
        var parts = ["Added. \(joined.count) room\(joined.count == 1 ? "" : "s") joined"]
        if !failed.isEmpty { parts.append("\(failed.count) could not be joined") }
        if !otherServer.isEmpty { parts.append("\(otherServer.count) on another server left alone") }
        return parts.joined(separator: ", ") + ". Each room's own server decides who may join."
    }
}

/// What removing a channel, Space or server did.
public struct RemoteRemovalOutcome: Hashable, Sendable {
    public let unfollowed: [RemoteSpaceAddress]
    public let unsubscribeFailed: [RemoteSpaceAddress]
    public let removed: [BareJID]
    public let failed: [BareJID]

    public init(
        unfollowed: [RemoteSpaceAddress], unsubscribeFailed: [RemoteSpaceAddress], removed: [BareJID], failed: [BareJID]
    ) {
        self.unfollowed = unfollowed
        self.unsubscribeFailed = unsubscribeFailed
        self.removed = removed
        self.failed = failed
    }

    public var summary: String {
        let left = "Removed. \(removed.count) room\(removed.count == 1 ? "" : "s") left"
        return failed.isEmpty ? left + "." : left + ", \(failed.count) bookmark\(failed.count == 1 ? "" : "s") could not be deleted."
    }
}

/// A room a followed Space lists.
public struct FollowedRemoteRoom: Hashable, Sendable {
    public let jid: BareJID
    public let name: String?

    public init(jid: BareJID, name: String?) {
        self.jid = jid
        self.name = name
    }
}

/// A Space on another server that the account follows.
public struct FollowedRemoteSpace: Hashable, Sendable, Identifiable {
    public let address: RemoteSpaceAddress
    public let name: String?
    public let subscriptionID: String?
    /// The rooms the Space listed when last applied.
    public var rooms: [FollowedRemoteRoom]
    /// Rooms the Space adds later are joined too.
    public let joinNew: Bool

    public init(
        address: RemoteSpaceAddress, name: String?, subscriptionID: String? = nil, rooms: [FollowedRemoteRoom] = [],
        joinNew: Bool = true
    ) {
        self.address = address
        self.name = name
        self.subscriptionID = subscriptionID
        self.rooms = rooms
        self.joinNew = joinNew
    }

    public var id: String { address.key }
    public var displayName: String { name.flatMap { $0.isEmpty ? nil : $0 } ?? address.node }

    /// What the Space is called in navigation lists. A name that is missing or
    /// only repeats the node key ("general") names nothing, so the Space takes
    /// its server's name.
    public func listName(onServer server: String) -> String {
        let named = name?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        if !named.isEmpty, named != address.node.trimmingCharacters(in: .whitespacesAndNewlines) { return named }
        let humanized = Self.humanizedServerName(server)
        return humanized.isEmpty ? address.node : humanized
    }

    /// A server's domain as a name: its labels without the top-level domain,
    /// title-cased (`rawkode.chat` is `Rawkode`, `my-club.example.org` is `My Club Example`).
    public static func humanizedServerName(_ domain: String) -> String {
        let labels = domain.lowercased().split(separator: ".").map(String.init)
        let kept = labels.count > 1 ? Array(labels.dropLast()) : labels
        return kept
            .flatMap { $0.split(whereSeparator: { $0 == "-" || $0 == "_" }) }
            .map { $0.prefix(1).uppercased() + $0.dropFirst() }
            .joined(separator: " ")
    }
}

/// A change a followed Space made to its rooms.
public enum RemoteSpaceEvent: Hashable, Sendable {
    case roomAdded(space: RemoteSpaceAddress, room: BareJID, name: String?, joined: Bool)
    case roomRemoved(space: RemoteSpaceAddress, room: BareJID)
    case roomRenamed(space: RemoteSpaceAddress, room: BareJID, name: String?)
}

/// A server's name as people type it, and the server a service host belongs to.
public enum RemoteServerName {
    private static let serviceLabels: Set<String> = ["muc", "conference", "conf", "rooms", "spaces", "pubsub"]

    /// `muc.example.org` and `spaces.example.org` are both `example.org`.
    /// Only the conventional service labels are removed, so
    /// `chat.example.org` stays itself.
    public static func domain(forHost host: String) -> String {
        let canonical = host.lowercased()
        let labels = canonical.split(separator: ".", omittingEmptySubsequences: false)
        if labels.count >= 3, serviceLabels.contains(String(labels[0])) {
            return labels.dropFirst().joined(separator: ".")
        }
        return canonical
    }

    /// What typing a server's address can come to.
    public enum Parsed: Equatable, Sendable {
        case empty
        case invalid
        /// The account's own server.
        case home(String)
        case domain(String)
    }

    /// Reads what a person typed: a domain, with a scheme, a trailing slash
    /// or a leading `@` tolerated.
    public static func parse(_ input: String, home: String) -> Parsed {
        var text = input.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        for prefix in ["https://", "http://", "xmpp:", "@"] where text.hasPrefix(prefix) {
            text = String(text.dropFirst(prefix.count))
        }
        while text.hasSuffix("/") || text.hasSuffix(".") { text.removeLast() }
        guard !text.isEmpty else { return .empty }
        let allowed = Set("abcdefghijklmnopqrstuvwxyz0123456789.-")
        guard text.allSatisfy(allowed.contains), text.contains("."), !text.contains(".."), !text.hasPrefix("-"),
            !text.hasPrefix(".")
        else { return .invalid }
        if domain(forHost: text) == domain(forHost: home) { return .home(text) }
        return .domain(text)
    }
}
