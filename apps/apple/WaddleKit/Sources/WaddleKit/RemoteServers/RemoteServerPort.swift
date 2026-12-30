import Foundation

/// Other servers' rooms and Spaces: look a server up, add what it lists,
/// remove it again. A refusal the server explains is a `RemoteServerRefusal`;
/// any other failure is a `PortError`.
public protocol RemoteServerPort: AnyObject, Sendable {
    func browseServer(domain: String) async throws -> RemoteServerListing
    /// Joins one room and bookmarks it with autojoin.
    func addChannel(_ room: BareJID, name: String?) async throws -> RemoteAddOutcome
    /// Follows the Space and joins the rooms its server hosts.
    func addSpace(_ space: RemoteSpaceAddress, name: String?) async throws -> RemoteAddOutcome
    /// Follows every public Space of the server and joins its rooms.
    func addEverything(domain: String) async throws -> RemoteAddOutcome
    /// Leaves the room and deletes its bookmark.
    func removeChannel(_ room: BareJID) async throws
    func removeSpace(_ space: RemoteSpaceAddress) async throws -> RemoteRemovalOutcome
    func removeServer(domain: String) async throws -> RemoteRemovalOutcome
    /// The Spaces the account follows, as persisted.
    func followedSpaces() async throws -> [FollowedRemoteSpace]
    /// The name a server gives itself in its disco#info identity; nil when
    /// it names none or cannot be asked.
    func serverName(domain: String) async -> String?
    /// The avatar and banner a followed Space publishes on its own server;
    /// nil when it has none or cannot be asked.
    func spaceImages(for space: RemoteSpaceAddress) async -> RemoteSpaceImages?
}

/// Durable storage of the Spaces an account follows. Called by the core on
/// its own threads, so it must be quick and safe to call from any.
public protocol FollowedSpaceStorage: Sendable {
    func load() -> [FollowedRemoteSpace]
    func save(_ spaces: [FollowedRemoteSpace])
}
