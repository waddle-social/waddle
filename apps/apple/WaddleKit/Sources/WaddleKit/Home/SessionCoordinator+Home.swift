extension SessionCoordinator {
    public struct HomeBotDiscovery: Equatable {
        fileprivate let epoch: Int
        fileprivate let rooms: [BareJID]
    }

    /// Restarts Home discovery for a new stream or a different set of joined rooms.
    public var homeBotDiscovery: HomeBotDiscovery {
        HomeBotDiscovery(epoch: connectionEpoch, rooms: homeBotRooms)
    }

    private var homeBotRooms: [BareJID] {
        guard connection == .online else { return [] }
        let joined = presence.joinedRooms
        return directory.channels.map(\.roomJID).filter { joined.contains($0) }
    }

    /// Home can list bots before anyone opens their room. Only ask for
    /// joined rooms whose declarations are still unknown on this stream.
    public func loadHomeRoomBots() async {
        let epoch = connectionEpoch
        await roomBots.discoverForHome(homeBotRooms, epoch: epoch, canLoad: { room in
            connectionEpoch == epoch && connection == .online && !isStopped && presence.joinedRooms.contains(room)
        }, lookup: roomBotLookup(epoch: epoch))
    }
}
