import Foundation
import Observation

/// The Spaces on other servers that the account follows, kept current as
/// they add, rename and remove rooms.
@MainActor
@Observable
public final class RemoteServersStore {
    public private(set) var followed: [FollowedRemoteSpace] = []
    /// What each server calls itself, by domain, once asked.
    public private(set) var names: [String: String] = [:]
    /// The images each followed Space publishes, by Space key. Held in
    /// memory only: they are read again each session.
    public private(set) var images: [String: RemoteSpaceImages] = [:]
    /// The Spaces each server lists its rooms under, by domain, read to place
    /// rooms joined one by one. Display only: none is followed.
    public private(set) var listed: [String: [FollowedRemoteSpace]] = [:]

    public init() {}

    func replace(with spaces: [FollowedRemoteSpace]) {
        followed = spaces
    }

    func setName(_ name: String, for domain: String) {
        names[domain] = name
    }

    func setListed(_ spaces: [FollowedRemoteSpace], for domain: String) {
        listed[domain] = spaces
    }

    /// The followed Spaces, then the listed ones no followed Space duplicates:
    /// what groups the sidebar's rooms.
    public var grouping: [FollowedRemoteSpace] {
        let followedAddresses = Set(followed.map(\.address))
        return followed + listed.values.joined().filter { !followedAddresses.contains($0.address) }
    }

    func setImages(_ images: RemoteSpaceImages, for space: RemoteSpaceAddress) {
        self.images[space.key] = images
    }

    func clear() {
        followed = []
        names = [:]
        images = [:]
        listed = [:]
    }

    /// The followed Space that lists `room`, the first when several do.
    public func space(listing room: BareJID) -> FollowedRemoteSpace? {
        followed.first { space in space.rooms.contains { $0.jid == room } }
    }

    public func isFollowing(_ address: RemoteSpaceAddress) -> Bool {
        followed.contains { $0.address == address }
    }

    func apply(_ event: RemoteSpaceEvent) {
        switch event {
        case let .roomAdded(space, room, name, _):
            update(space) { followedSpace in
                guard !followedSpace.rooms.contains(where: { $0.jid == room }) else { return }
                followedSpace.rooms.append(FollowedRemoteRoom(jid: room, name: name))
            }
        case let .roomRemoved(space, room):
            update(space) { followedSpace in
                followedSpace.rooms.removeAll { $0.jid == room }
            }
        case let .roomRenamed(space, room, name):
            update(space) { followedSpace in
                guard let index = followedSpace.rooms.firstIndex(where: { $0.jid == room }) else { return }
                followedSpace.rooms[index] = FollowedRemoteRoom(jid: room, name: name)
            }
        }
    }

    private func update(_ address: RemoteSpaceAddress, _ change: (inout FollowedRemoteSpace) -> Void) {
        guard let index = followed.firstIndex(where: { $0.address == address }) else { return }
        change(&followed[index])
    }
}
