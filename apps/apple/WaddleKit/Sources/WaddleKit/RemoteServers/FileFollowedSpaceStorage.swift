import Foundation

/// Saves the Spaces an account follows as one small JSON file, rewritten
/// atomically on every change. Losing it only stops automatic changes:
/// joins and bookmarks are the account's own and live on the server.
public struct FileFollowedSpaceStorage: FollowedSpaceStorage {
    public let url: URL

    public init(url: URL) {
        self.url = url
    }

    /// The account's record at
    /// `Application Support/Waddle/RemoteSpaces/accounts/<key>.json`, or nil
    /// when the platform has no Application Support directory.
    public static func applicationSupport(for account: AccountKey) -> FileFollowedSpaceStorage? {
        guard let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else {
            return nil
        }
        return FileFollowedSpaceStorage(url: Self.url(for: account, in: base))
    }

    static func url(for account: AccountKey, in applicationSupport: URL) -> URL {
        applicationSupport
            .appendingPathComponent("Waddle", isDirectory: true)
            .appendingPathComponent("RemoteSpaces", isDirectory: true)
            .appendingPathComponent("accounts", isDirectory: true)
            .appendingPathComponent(account.rawValue)
            .appendingPathExtension("json")
    }

    public func load() -> [FollowedRemoteSpace] {
        guard let data = try? Data(contentsOf: url),
            let file = try? JSONDecoder().decode(File.self, from: data)
        else { return [] }
        return file.spaces.compactMap(\.value)
    }

    public func save(_ spaces: [FollowedRemoteSpace]) {
        do {
            if spaces.isEmpty {
                if FileManager.default.fileExists(atPath: url.path) { try FileManager.default.removeItem(at: url) }
                return
            }
            let data = try JSONEncoder().encode(File(spaces: spaces.map(StoredSpace.init)))
            try FileManager.default.createDirectory(
                at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
            try data.write(to: url, options: .atomic)
        } catch {
            OutboxLog.error("Could not save the followed Spaces: \(error)")
        }
    }

    private struct File: Codable {
        var version = 1
        var spaces: [StoredSpace]
    }

    private struct StoredRoom: Codable {
        let jid: String
        let name: String?
    }

    private struct StoredSpace: Codable {
        let service: String
        let node: String
        let name: String?
        let subscriptionID: String?
        let rooms: [StoredRoom]
        let joinNew: Bool

        init(_ space: FollowedRemoteSpace) {
            service = space.address.service.description
            node = space.address.node
            name = space.name
            subscriptionID = space.subscriptionID
            rooms = space.rooms.map { StoredRoom(jid: $0.jid.description, name: $0.name) }
            joinNew = space.joinNew
        }

        var value: FollowedRemoteSpace? {
            guard let service = BareJID(parsing: service) else { return nil }
            return FollowedRemoteSpace(
                address: RemoteSpaceAddress(service: service, node: node), name: name, subscriptionID: subscriptionID,
                rooms: rooms.compactMap { room in
                    BareJID(parsing: room.jid).map { FollowedRemoteRoom(jid: $0, name: room.name) }
                },
                joinNew: joinNew)
        }
    }
}
