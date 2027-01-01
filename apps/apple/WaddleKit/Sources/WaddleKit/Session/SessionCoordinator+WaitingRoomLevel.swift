extension SessionCoordinator {
    /// Reads who waits before entering `room`'s call, for everyone who may
    /// see the room. If it cannot be read, nothing is assumed.
    public func readWaitingRoomLevel(of room: BareJID) async {
        guard connection == .online, !isStopped else { return }
        let epoch = connectionEpoch
        let asked = waitingRoomReads[room, default: 0] + 1
        waitingRoomReads[room] = asked
        let read = try? await port.fetchRoomWaitingRoomLevel(of: room)
        // A newer question is on its way, and this answer may be from before a change.
        guard !isStopped, epoch == connectionEpoch, asked == waitingRoomReads[room] else { return }
        waitingRoomLevels[room] = read
    }

    /// The room said its configuration changed (XEP-0045 §10.2.1).
    func readWaitingRoomLevelAgain(of room: BareJID) {
        guard waitingRoomReads[room] != nil else { return }
        Task { await readWaitingRoomLevel(of: room) }
    }
}
