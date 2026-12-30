import Foundation
import WaddleKit

/// The scripted remote-server verbs of a `FakePort`.
@MainActor
final class FakeRemoteServers {
    enum Write: Equatable {
        case addChannel(BareJID, name: String?)
        case addSpace(RemoteSpaceAddress)
        case addEverything(String)
        case removeChannel(BareJID)
        case removeSpace(RemoteSpaceAddress)
        case removeServer(String)
    }

    /// What browsing a domain answers; one not scripted answers a refusal
    /// of `remote-server-not-found`.
    var listings: [String: Result<RemoteServerListing, any Error>] = [:]
    var browsed: [String] = []
    var writes: [Write] = []
    /// When set, every change is refused with it.
    var writeFailure: (any Error)?
    var addOutcome = RemoteAddOutcome(followed: [], joined: [], failed: [], otherServer: [])
    /// When set, adding one channel joins it without saving its bookmark.
    var bookmarksNotSaved = false
    var removalOutcome = RemoteRemovalOutcome(unfollowed: [], unsubscribeFailed: [], removed: [], failed: [])
    var followed: [FollowedRemoteSpace] = []
    var followedLookups = 0
    /// What a server calls itself, by domain; one not scripted names none.
    var serverNames: [String: String] = [:]
    var nameLookups: [String] = []
    /// The images each followed Space publishes, by Space key.
    var spaceImages: [String: RemoteSpaceImages] = [:]

    fileprivate func write(_ write: Write) throws {
        writes.append(write)
        if let writeFailure { throw writeFailure }
    }
}

extension FakePort {
    func browseServer(domain: String) async throws -> RemoteServerListing {
        remoteServers.browsed.append(domain)
        return try (remoteServers.listings[domain] ?? .failure(RemoteServerRefusal(condition: "remote-server-not-found"))).get()
    }

    func serverName(domain: String) async -> String? {
        remoteServers.nameLookups.append(domain)
        return remoteServers.serverNames[domain]
    }

    func spaceImages(for space: RemoteSpaceAddress) async -> RemoteSpaceImages? {
        remoteServers.spaceImages[space.key]
    }

    func addChannel(_ room: BareJID, name: String?) async throws -> RemoteAddOutcome {
        try remoteServers.write(.addChannel(room, name: name))
        return RemoteAddOutcome(
            followed: [], joined: remoteServers.bookmarksNotSaved ? [] : [room],
            joinedUnsaved: remoteServers.bookmarksNotSaved ? [room] : [], failed: [], otherServer: [])
    }

    func addSpace(_ space: RemoteSpaceAddress, name: String?) async throws -> RemoteAddOutcome {
        try remoteServers.write(.addSpace(space))
        return remoteServers.addOutcome
    }

    func addEverything(domain: String) async throws -> RemoteAddOutcome {
        try remoteServers.write(.addEverything(domain))
        return remoteServers.addOutcome
    }

    func removeChannel(_ room: BareJID) async throws {
        try remoteServers.write(.removeChannel(room))
    }

    func removeSpace(_ space: RemoteSpaceAddress) async throws -> RemoteRemovalOutcome {
        try remoteServers.write(.removeSpace(space))
        return remoteServers.removalOutcome
    }

    func removeServer(domain: String) async throws -> RemoteRemovalOutcome {
        try remoteServers.write(.removeServer(domain))
        return remoteServers.removalOutcome
    }

    func followedSpaces() async throws -> [FollowedRemoteSpace] {
        remoteServers.followedLookups += 1
        return remoteServers.followed
    }
}
