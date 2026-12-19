extension SessionCoordinator {
    /// Joins the room an event names, so that a refusal can be told before
    /// anything is shown; nil once the account is in it. With
    /// `joiningCall`, its call must be free to join too.
    ///
    /// An event can name any room, and a join tells that room who is
    /// asking. A room the account does not have is therefore joined only
    /// on this server, and only once it is known to exist: joining one
    /// that does not would make it.
    func enterMeetingRoom(_ room: BareJID, joiningCall: Bool) async -> MeetingProblem? {
        if joiningCall, isInAnotherCall(than: room) { return .inAnotherCall }
        guard !isStopped, connection == .online else { return .failed }
        if directory.channel(for: room) == nil {
            // The account may have been added to it a moment ago.
            guard await refreshDirectory(joiningOnlyNewRooms: true) != nil else { return .failed }
        }
        if let channel = directory.channel(for: room) {
            if channel.isGroupDM { return .notListed }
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
        return calls.state.isInGroupCall(in: room) || canJoinGroupCall(in: room) ? nil : .failed
    }

    /// Asks whether the room's server has calls, without joining the room.
    /// Only for rooms the account may go into, as an event can name any.
    func lookUpMeetingCalls(in room: BareJID) {
        guard connection == .online, !isStopped, directory.channel(for: room) != nil || isOnOwnRoomService(room) else { return }
        calls.prefetchGroupCallMixer(for: room)
    }

    private func isOnOwnRoomService(_ room: BareJID) -> Bool {
        // The synthetic standalone space names this server's room service.
        let service = directory.spaces.first { $0.id == Space.standaloneID }?.serviceJID?.domain
        return room.domain == service ?? "muc.\(account.jid.domain)"
    }

    private func isInAnotherCall(than room: BareJID) -> Bool {
        (calls.state.isLive || calls.isLineBusy) && !calls.state.isInGroupCall(in: room)
    }

    private func problemWithUnlistedRoom(_ room: BareJID) async -> MeetingProblem? {
        guard isOnOwnRoomService(room), room.localpart?.hasPrefix("group-dm-") == false else { return .notListed }
        do {
            // Any question the room itself answers would do (XEP-0030).
            _ = try await port.fetchRoomPinPermission(of: room)
            return nil
        } catch PortError.rejected {
            return .roomIsGone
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
        case "item-not-found": .roomIsGone
        default: .refused
        }
    }
}
