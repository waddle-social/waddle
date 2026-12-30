import Foundation
import Observation

/// The Browse a server screen: look another server up by its domain, add
/// what it lists, and remove what was added.
@MainActor
@Observable
public final class RemoteServerBrowser {
    public enum Lookup: Equatable, Sendable {
        case idle
        /// What was typed is not a server's address.
        case invalid
        /// The account's own server, whose rooms are listed already.
        case home(String)
        case working(String)
        case ready(RemoteServerListing)
        case failed(domain: String, RemoteFailure)
    }

    public enum Progress: Equatable, Sendable {
        case idle
        case working
        /// What was done, in one line.
        case done(String)
        case failed(RemoteFailure)
    }

    /// One server the account has Spaces or rooms on.
    public struct AddedServer: Identifiable, Equatable, Sendable {
        public let domain: String
        public let spaces: [FollowedRemoteSpace]
        /// Rooms no followed Space lists.
        public let channels: [Channel]
        public let roomCount: Int

        public var id: String { domain }
    }

    /// What was typed in the server field.
    public var domain = ""
    public private(set) var lookup = Lookup.idle
    public private(set) var progress = Progress.idle

    private let session: SessionCoordinator
    private var lookups = 0

    public init(session: SessionCoordinator) {
        self.session = session
    }

    public var isAdding: Bool { progress == .working }

    // MARK: - Browsing

    /// Looks up the server that `domain` names. A lookup that was asked for
    /// again meanwhile is dropped.
    public func browse() async {
        lookups += 1
        let current = lookups
        progress = .idle
        switch RemoteServerName.parse(domain, home: session.account.jid.domain) {
        case .empty:
            lookup = .idle
        case .invalid:
            lookup = .invalid
        case let .home(name):
            lookup = .home(name)
        case let .domain(name):
            lookup = .working(name)
            do {
                let listing = try await session.browseRemoteServer(domain: name)
                guard current == lookups else { return }
                lookup = .ready(listing)
            } catch {
                guard current == lookups else { return }
                lookup = .failed(domain: name, RemoteFailure(error))
            }
        }
    }

    /// Looks the same server up again after a failure.
    public func retry() async {
        await browse()
    }

    // MARK: - What is added

    public func isAdded(_ room: BareJID) -> Bool {
        session.directory.channels.contains { $0.roomJID == room }
            || session.remoteServers.space(listing: room) != nil
    }

    public func isAdded(_ space: RemoteSpaceAddress) -> Bool {
        session.remoteServers.isFollowing(space)
    }

    /// The servers the account has added, by domain: each with the Spaces it
    /// follows and the rooms it has outside them.
    public var addedServers: [AddedServer] {
        let grouped = SidebarRoomGroups(session: session)
        let followed = session.remoteServers.followed
        let domains = Set(grouped.servers.map(\.domain)).union(followed.map(\.address.serverDomain))
        return domains.sorted().map { domain in
            let server = grouped.servers.first { $0.domain == domain }
            // Rooms under a Space the account does not follow (listed only) are still its own channels.
            let followedKeys = Set(followed.map(\.address.key))
            let channels = (server?.groups ?? [])
                .filter { $0.remote?.spaceKey.map { !followedKeys.contains($0) } ?? true }
                .flatMap(\.rooms).map(\.channel)
            return AddedServer(
                domain: domain,
                spaces: followed.filter { $0.address.serverDomain == domain },
                channels: channels,
                roomCount: server?.roomCount ?? 0)
        }
    }

    // MARK: - Adding

    public func addChannel(_ room: RemoteRoomListing) async {
        await perform {
            let outcome = try await session.addRemoteChannel(room.jid, name: room.name)
            if outcome.joinedUnsaved.isEmpty { return "Added \(room.title)." }
            return "Added \(room.title) here, but your server can't keep it private for your other devices, so they won't list it."
        }
    }

    public func addSpace(_ space: RemoteSpaceListing) async {
        await perform { try await session.addRemoteSpace(space.address, name: space.title).summary }
    }

    public func addEverything(on domain: String) async {
        await perform { try await session.addEverythingOnRemoteServer(domain).summary }
    }

    // MARK: - Removing

    public func removeChannel(_ room: BareJID) async {
        await perform {
            try await session.removeRemoteChannel(room)
            return "Removed."
        }
    }

    public func removeSpace(_ space: RemoteSpaceAddress) async {
        await perform { try await session.removeRemoteSpace(space).summary }
    }

    public func removeServer(_ domain: String) async {
        await perform { try await session.removeRemoteServer(domain).summary }
    }

    private func perform(_ work: () async throws -> String) async {
        guard !isAdding else { return }
        progress = .working
        do {
            progress = .done(try await work())
        } catch {
            progress = .failed(RemoteFailure(error))
        }
    }
}
