extension SessionCoordinator {
    /// Lists the room's declared bots into `roomBots`. A failed query keeps the last list.
    public func refreshRoomBots(in room: BareJID) async {
        guard connection == .online, !isStopped else { return }
        let epoch = connectionEpoch
        await roomBots.refresh(in: room, epoch: epoch, lookup: roomBotLookup(epoch: epoch))
    }

    /// A bot joins for one send. Its departure signals that the server recorded the bot,
    /// so an outstanding lookup begun before the departure may need a second query.
    func refreshRoomBotsIfUndeclared(by wirePresence: WirePresence) {
        let room = wirePresence.from.bare
        guard wirePresence.isBot,
              let bot = wirePresence.occupant?.realJID?.bare,
              !roomBots.isDeclared(bot, in: room) else { return }
        let epoch = connectionEpoch
        let earlier = wirePresence.kind == .unavailable ? roomBots.pendingRefresh(in: room, epoch: epoch) : nil
        Task { [weak self] in
            await earlier?.value
            guard let self, connectionEpoch == epoch, !roomBots.isDeclared(bot, in: room) else { return }
            await refreshRoomBots(in: room)
        }
    }

    func roomBotLookup(epoch: Int) -> RoomBotStore.Lookup {
        { [weak self] room in
            guard let self, connectionEpoch == epoch, connection == .online, !isStopped else { return nil }
            let listed = try? await port.listRoomBots(in: room)
            guard connectionEpoch == epoch, connection == .online, !isStopped else { return nil }
            return listed
        }
    }
}
