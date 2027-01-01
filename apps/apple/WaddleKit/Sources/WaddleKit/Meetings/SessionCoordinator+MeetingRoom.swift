extension SessionCoordinator {
    /// Joins the room an event names, so that a refusal can be told before
    /// anything is shown; nil once the account is in it. With
    /// `joiningCall`, its call must be free to join too.
    ///
    /// An event can name any room, and a join tells that room who is
    /// asking. A room the account does not have is therefore joined only
    /// on this server, and only once the server shows it: joining one that
    /// does not exist would make it.
    func enterMeetingRoom(_ room: BareJID, joiningCall: Bool) async -> MeetingProblem? {
        if joiningCall, isInAnotherCall(than: room) { return .inAnotherCall }
        guard !isStopped, connection == .online else { return .failed }
        if directory.channel(for: room) == nil {
            // The account may have been added to it a moment ago.
            guard await refreshDirectory(joiningOnlyNewRooms: true) != nil else { return .failed }
        }
        if let channel = directory.channel(for: room) {
            if channel.isGroupDM { return .groupChat }
            if directory.hasLeft(room) { return .leftRoom }
        } else if let problem = await problemWithUnlistedRoom(room) {
            return problem
        }
        if isFenced(room) { return .roomIsGone }
        if let problem = await problemJoining(room) { return problem }

        guard joiningCall, !calls.state.isInGroupCall(in: room) else { return nil }
        await discoverGroupCallService(in: room)
        if isInAnotherCall(than: room) { return .inAnotherCall }
        if calls.roomsWithoutCallService.contains(room) { return .noCalls }
        return calls.state.isInGroupCall(in: room) || calls.wait.isWaiting(for: room) || canJoinGroupCall(in: room) ? nil : .failed
    }

    /// Asks whether the room's server has calls, without joining the room.
    /// Only for rooms the account may go into, as an event can name any.
    func lookUpMeetingCalls(in room: BareJID) async {
        guard await mayAskMeetingRoom(room) else { return }
        await discoverGroupCallService(in: room)
    }

    /// Nil when the room could not be asked.
    func isMeetingRoomArchived(_ room: BareJID) async -> Bool? {
        guard await mayAskMeetingRoom(room) else { return nil }
        return try? await port.isRoomArchived(room)
    }

    private func mayAskMeetingRoom(_ room: BareJID) async -> Bool {
        guard connection == .online, !isStopped else { return false }
        if directory.channel(for: room) != nil { return true }
        guard room.localpart != nil else { return false }
        return (try? await port.roomService())?.domain == room.domain
    }

    private func isInAnotherCall(than room: BareJID) -> Bool {
        (calls.state.isLive || calls.isLineBusy) && !calls.state.isInGroupCall(in: room)
    }

    private func problemWithUnlistedRoom(_ room: BareJID) async -> MeetingProblem? {
        do {
            guard try await port.roomService().domain == room.domain else { return .onAnotherServer }
            // The service's own address is no room. A group chat the account
            // is in is listed: the server names them so, and the web goes by
            // the same.
            guard let name = room.localpart, !name.hasPrefix("group-dm-") else { return .notFoundOrNotInvited }
            return try await port.showsRoom(room) ? nil : .notFoundOrNotInvited
        } catch {
            return .failed
        }
    }

    private func problemJoining(_ room: BareJID) async -> MeetingProblem? {
        guard !presence.joinedRooms.contains(room) else { return nil }
        let wasOnDemand = onDemandRooms.contains(room)
        let waiter = presence.nextJoinAnswer(of: room)
        await ensureJoined(room)
        let answer = await presence.wait(for: waiter, of: room)
        if answer == .joined { return nil }
        // Not asked again on every reconnect for a room that said no.
        if !wasOnDemand { onDemandRooms.remove(room) }
        guard case let .refused(condition?)? = answer else { return .failed }
        return switch condition {
        case "registration-required": .notInvited
        case "not-authorized": .needsPassword
        case "item-not-found": .notFoundOrNotInvited
        default: .refused
        }
    }
}
