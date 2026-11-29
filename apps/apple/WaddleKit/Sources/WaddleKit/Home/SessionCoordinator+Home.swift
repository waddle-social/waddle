extension SessionCoordinator {
    /// The joined rooms whose declarations can be loaded for Home.
    public var homeBotRooms: [BareJID] {
        guard connection == .online else { return [] }
        let joined = presence.joinedRooms
        return directory.channels.map(\.roomJID).filter { joined.contains($0) }
    }

    /// Home can list bots before anyone opens their room. Only ask for
    /// joined rooms whose declarations are still unknown on this stream.
    public func loadHomeRoomBots() async {
        for room in homeBotRooms {
            guard connection == .online, !Task.isCancelled else { return }
            if presence.joinedRooms.contains(room), roomBots.bots[room] == nil {
                await refreshRoomBots(in: room)
            }
        }
    }
}
