import WaddleKit

extension FakePort {
    func listRoomBots(in room: BareJID) async throws -> [RoomBot] {
        roomBotRequests.append(room)
        if failsRoomBots { throw PortError.failed }
        let listed = roomBots[room] ?? []
        await holdDirectoryVerb("listRoomBots")
        return listed
    }
}
