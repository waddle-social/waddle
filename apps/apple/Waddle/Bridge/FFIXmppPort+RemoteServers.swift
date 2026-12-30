import Foundation
import WaddleKit

/// Other servers' rooms and Spaces, over the core's remote-space verbs.
extension FFIXmppPort {
    func browseServer(domain: String) async throws -> RemoteServerListing {
        FFIInbound.serverListing(try await remote { try await $0.browseServer(domain: domain) })
    }

    func serverName(domain: String) async -> String? {
        await client.serverDisplayName(domain: domain)
    }

    func spaceImages(for space: RemoteSpaceAddress) async -> RemoteSpaceImages? {
        guard let images = try? await client.spaceImages(service: space.service.description, node: space.node) else {
            return nil
        }
        let avatar = images.avatarUrl.flatMap(URL.init(string:))
        let banner = images.bannerUrl.flatMap(URL.init(string:))
        guard avatar != nil || banner != nil else { return nil }
        return RemoteSpaceImages(avatarURL: avatar, bannerURL: banner)
    }

    func addChannel(_ room: BareJID, name: String?) async throws -> RemoteAddOutcome {
        FFIInbound.addOutcome(try await remote { try await $0.addChannel(roomJid: room.description, name: name) })
    }

    func addSpace(_ space: RemoteSpaceAddress, name: String?) async throws -> RemoteAddOutcome {
        FFIInbound.addOutcome(
            try await remote { try await $0.addSpace(space: FFIOutbound.spaceAddress(space), name: name) })
    }

    func addEverything(domain: String) async throws -> RemoteAddOutcome {
        FFIInbound.addOutcome(try await remote { try await $0.addEverything(domain: domain) })
    }

    func removeChannel(_ room: BareJID) async throws {
        try await remote { try await $0.removeChannel(roomJid: room.description) }
    }

    func removeSpace(_ space: RemoteSpaceAddress) async throws -> RemoteRemovalOutcome {
        FFIInbound.removalOutcome(
            try await remote { try await $0.removeSpace(space: FFIOutbound.spaceAddress(space)) })
    }

    func removeServer(domain: String) async throws -> RemoteRemovalOutcome {
        FFIInbound.removalOutcome(try await remote { try await $0.removeServer(domain: domain) })
    }

    func followedSpaces() async throws -> [FollowedRemoteSpace] {
        try await remote { try await $0.followedSpaces() }.compactMap { FFIInbound.followedSpace($0) }
    }

    /// Runs a remote-space verb once the store and listener are in place.
    /// A stanza error the server explains reaches the caller as a
    /// `RemoteServerRefusal`, so it can say why; the rest are port errors.
    private func remote<Value>(_ verb: (WaddleClient) async throws -> Value) async throws -> Value {
        await remoteSpaceSetup.ensure()
        do {
            return try await verb(client)
        } catch let WaddleError.Stanza(condition, _) {
            throw RemoteServerRefusal(condition: condition)
        } catch {
            throw FFIOutbound.portError(error)
        }
    }
}

/// Gives the core its durable store of followed Spaces and its listener for
/// their room changes, before the first remote-space verb and before
/// connecting, since the core re-reads every followed Space when a session
/// becomes ready.
actor RemoteSpaceSetup {
    private let client: WaddleClient
    private let store: FFIFollowedSpaceStore?
    private var setup: Task<Void, Never>?

    init(client: WaddleClient, store: FFIFollowedSpaceStore?) {
        self.client = client
        self.store = store
    }

    func ensure() async {
        if setup == nil {
            let client = client
            let store = store
            setup = Task {
                if let store { await client.setFollowedSpaceStore(store: store) }
            }
        }
        await setup?.value
    }
}

/// The platform's durable record of followed Spaces, for the core.
final class FFIFollowedSpaceStore: WaddleFollowedSpaceStore {
    private let storage: any FollowedSpaceStorage

    init(storage: any FollowedSpaceStorage) {
        self.storage = storage
    }

    func load(account: BareJid) -> [WaddleFollowedSpace] {
        storage.load().map { FFIOutbound.followedSpace($0) }
    }

    func save(account: BareJid, spaces: [WaddleFollowedSpace]) {
        storage.save(spaces.compactMap { FFIInbound.followedSpace($0) })
    }
}

/// Republishes the room changes of followed Spaces as typed events.
final class FFIRemoteSpaceListener: WaddleRemoteSpaceListener {
    private let continuation: AsyncStream<XmppEvent>.Continuation

    init(continuation: AsyncStream<XmppEvent>.Continuation) {
        self.continuation = continuation
    }

    func onRemoteSpaceEvent(event: WaddleRemoteSpaceEvent) {
        guard let translated = FFIInbound.remoteSpaceEvent(event) else { return }
        continuation.yield(.remoteSpace(translated))
    }
}

extension FFIInbound {
    static func spaceAddress(_ address: WaddleSpaceAddress) -> RemoteSpaceAddress? {
        bareJID(address.service).map { RemoteSpaceAddress(service: $0, node: address.node) }
    }

    private static func remoteRoom(_ room: WaddleRemoteRoom) -> RemoteRoomListing? {
        bareJID(room.jid).map { RemoteRoomListing(jid: $0, name: room.name, joinable: room.joinable) }
    }

    static func serverListing(_ listing: WaddleServerListing) -> RemoteServerListing {
        RemoteServerListing(
            domain: listing.domain,
            spaces: listing.spaces.compactMap { space in
                guard let address = spaceAddress(space.address) else { return nil }
                return RemoteSpaceListing(
                    address: address, title: space.title, summary: space.description,
                    rooms: space.rooms?.compactMap { remoteRoom($0) })
            },
            looseRooms: listing.looseRooms.compactMap { remoteRoom($0) })
    }

    static func addOutcome(_ outcome: WaddleAddOutcome) -> RemoteAddOutcome {
        RemoteAddOutcome(
            followed: outcome.followed.compactMap { spaceAddress($0) }, joined: outcome.joined.compactMap { bareJID($0) },
            joinedUnsaved: outcome.joinedUnsaved.compactMap { bareJID($0) },
            failed: outcome.failed.compactMap { bareJID($0) }, otherServer: outcome.otherServer.compactMap { bareJID($0) })
    }

    static func removalOutcome(_ outcome: WaddleRemovalOutcome) -> RemoteRemovalOutcome {
        RemoteRemovalOutcome(
            unfollowed: outcome.unfollowed.compactMap { spaceAddress($0) },
            unsubscribeFailed: outcome.unsubscribeFailed.compactMap { spaceAddress($0) },
            removed: outcome.removed.compactMap { bareJID($0) }, failed: outcome.failed.compactMap { bareJID($0) })
    }

    static func followedSpace(_ space: WaddleFollowedSpace) -> FollowedRemoteSpace? {
        guard let address = spaceAddress(space.address) else { return nil }
        return FollowedRemoteSpace(
            address: address, name: space.name, subscriptionID: space.subscriptionId,
            rooms: space.rooms.compactMap { room in bareJID(room.jid).map { FollowedRemoteRoom(jid: $0, name: room.name) } },
            joinNew: space.joinNew)
    }

    static func remoteSpaceEvent(_ event: WaddleRemoteSpaceEvent) -> RemoteSpaceEvent? {
        switch event {
        case let .roomAdded(space, room, name, joined):
            guard let address = spaceAddress(space), let room = bareJID(room) else { return nil }
            return .roomAdded(space: address, room: room, name: name, joined: joined)
        case let .roomRemoved(space, room):
            guard let address = spaceAddress(space), let room = bareJID(room) else { return nil }
            return .roomRemoved(space: address, room: room)
        case let .roomRenamed(space, room, name):
            guard let address = spaceAddress(space), let room = bareJID(room) else { return nil }
            return .roomRenamed(space: address, room: room, name: name)
        }
    }
}

extension FFIOutbound {
    static func spaceAddress(_ address: RemoteSpaceAddress) -> WaddleSpaceAddress {
        WaddleSpaceAddress(service: address.service.description, node: address.node)
    }

    static func followedSpace(_ space: FollowedRemoteSpace) -> WaddleFollowedSpace {
        WaddleFollowedSpace(
            address: spaceAddress(space.address), name: space.name, subscriptionId: space.subscriptionID,
            rooms: space.rooms.map { WaddleFollowedRoom(jid: $0.jid.description, name: $0.name) },
            joinNew: space.joinNew)
    }
}
