/// A room's call that outlived its stream needs its place in the room back:
/// without one nobody sees us in the call, and no host command reaches us.
/// Each step gets two tries, then the call ends (web
/// `readvertiseActiveMucCallPresence`).
extension SessionCoordinator {
    /// A fresh stream is in no room. The ready pipeline joins the call's
    /// room with the others; a room that refuses or does not answer is
    /// asked once more.
    func restoreRoomOfCall() {
        guard case .inGroup(let call) = calls.state else { return }
        keep(call) { [weak self] isLastTry in
            guard let self else { return true }
            if isLastTry, !self.presence.joinedRooms.contains(call.room) {
                // Listening before asking: the room may answer at once.
                let answer = self.presence.nextJoinAnswer(of: call.room)
                await self.join(call.room)
                return await self.presence.wait(for: answer, of: call.room) == .joined
            }
            return await self.presence.waitForRoomJoin(call.room)
        }
    }

    /// Back in the room of a call that went on without the stream: the room
    /// is told again that we are in it.
    func announceCallAgain(in room: BareJID) {
        guard case .inGroup(let call) = calls.state, call.room == room else { return }
        keep(call) { [weak self] _ in
            await self?.calls.readvertiseGroupCall(in: room) ?? true
        }
    }

    /// Ends `call` unless `restore` works within two tries. A stream lost
    /// meanwhile calls it off: the next one starts over.
    private func keep(_ call: GroupCall, restore: @escaping @MainActor (_ isLastTry: Bool) async -> Bool) {
        let epoch = connectionEpoch
        Task { [weak self] in
            for isLastTry in [false, true] {
                if await restore(isLastTry) { return }
                guard let self, self.connectionEpoch == epoch, !self.isTerminating else { return }
                if isLastTry {
                    await self.calls.hangUpActive(ifSid: call.sid, reason: .gone, cause: .mediaFailure)
                } else {
                    try? await self.calls.outageTiming.sleep(self.calls.outageTiming.roomRetry)
                    guard self.connectionEpoch == epoch, !self.isTerminating else { return }
                }
            }
        }
    }
}
