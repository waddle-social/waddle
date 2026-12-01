import Foundation

/// Which rooms sit on another server than the account's own.
struct RemotePlacement {
    private let homeServers: Set<String>
    private let isKnown: Bool

    @MainActor
    init(home: BareJID, directory: DirectoryStore) {
        var hosts = [home.domain]
        hosts += directory.spaces.compactMap { $0.serviceJID?.domain }
        homeServers = Set(hosts.flatMap { [$0, RemoteServerName.domain(forHost: $0)] })
        // Until the directory is read, no room is known to be elsewhere.
        isKnown = directory.hasLoadedTopology
    }

    /// The domain of the server hosting `channel` when it is not the account's
    /// own, nil for a room at home and for a group chat.
    func server(of channel: Channel) -> String? {
        guard isKnown, !channel.isGroupDM else { return nil }
        let host = channel.roomJID.domain
        let server = RemoteServerName.domain(forHost: host)
        return homeServers.contains(host) || homeServers.contains(server) ? nil : server
    }
}
