import Foundation

extension SessionCoordinator {
    public func openPlanning(address: String) async throws -> BareJID {
        let text = address.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let room = BareJID(parsing: text) else { throw PortError.invalidRequest }
        try await openPlanning(room)
        return room
    }

    public func openPlanning(_ room: BareJID) async throws {
        guard room.isPlanningRoom else { throw PortError.invalidRequest }
        let ticket = try planning.begin(room)
        try await loadPlanning(room, ticket: ticket, reopening: true)
    }

    public func refreshPlanning(_ room: BareJID) async throws {
        guard room.isPlanningRoom else { throw PortError.invalidRequest }
        guard let ticket = planning.beginRefresh(room) else { return }
        try await loadPlanning(room, ticket: ticket, reopening: false)
    }

    private func loadPlanning(_ room: BareJID, ticket: UUID, reopening: Bool) async throws {
        defer { planning.end(ticket, in: room) }
        planning.showLoading(in: room)
        var requestedJoin = false
        do {
            try await verifyPlanningService(of: room)
            try requirePlanningOperation(ticket, in: room)
            let items = try await verifiedPlanningItems(in: room)
            try requirePlanningOperation(ticket, in: room)
            planning.recordVerification(of: room)
            var bookmark = planning.bookmarks.first { $0.room == room }
            if reopening {
                if directory.hasLeft(room) || planning.isRevoked(room) || bookmark?.hasLeft == true {
                    bookmark = try await planningBookmarkRestoringMembership(in: room, ticket: ticket)
                } else {
                    bookmark = (try? await planningBookmarkRestoringMembership(in: room, ticket: ticket)) ?? bookmark
                }
                try requirePlanningOperation(ticket, in: room)
            }
            requestedJoin = !presence.joinedRooms.contains(room)
            try await joinPlanningRoom(room, ticket: ticket)
            try requirePlanningOperation(ticket, in: room)
            let members = (try? await port.listMembers(of: room)) ?? []
            try requirePlanningOperation(ticket, in: room)
            let affiliation = try planningAffiliation(in: room)
            calls.sealedGroupRooms.remove(room)
            planning.load(
                PlanningWorkspace(
                    phase: .ready, items: items,
                    members: members.filter { $0.affiliation.allowsPlanningAccess }.sorted { $0.jid < $1.jid },
                    affiliation: affiliation, notifyMode: bookmark?.mode
                ), in: room
            )
            if reopening, let bookmark { planning.storeBookmark(bookmark) }
            planning.dismissInvitation(to: room)
        } catch {
            throw handlingPlanningReadFailure(error, in: room, ticket: ticket, joinRequested: requestedJoin)
        }
    }

    func handlingPlanningReadFailure(
        _ error: any Error, in room: BareJID, ticket: UUID, joinRequested: Bool = false
    ) -> any Error {
        if planning.isCurrent(ticket, in: room) {
            switch error {
            case is PlanningReadError:
                planning.dismissInvitation(to: room)
                revokePlanningAccess(to: room)
            case is CancellationError where !joinRequested:
                if planning.workspaces[room]?.phase == .loading { planning.fail(room) }
                return error
            case PlanningVerificationError.missingOverview:
                planning.dismissInvitation(to: room)
                clearPlanningOccupancy(in: room, joinRequested: joinRequested)
            default:
                // A polling operation that was superseded by an action cannot clear its data.
                clearPlanningOccupancy(in: room, joinRequested: joinRequested)
            }
            planning.fail(room)
        }
        if error is PlanningReadError || error is PlanningVerificationError { return PortError.rejected }
        return error
    }

    public func acceptPlanningInvitation(_ invitation: PlanningInvitation) async throws -> BareJID {
        guard planning.invitations.contains(invitation) else { throw PortError.invalidRequest }
        try await openPlanning(invitation.room)
        return invitation.room
    }

    func receivePlanningInvitation(_ invitation: RoomInvitation) {
        guard invitation.room.isPlanningRoom, invitation.password == nil, invitation.continuation == nil else { return }
        let epoch = connectionEpoch
        let generation = history.generation(of: .room(invitation.room))
        Task { [weak self] in
            guard let self else { return }
            do {
                try await verifyPlanningService(of: invitation.room)
                _ = try await verifiedPlanningItems(in: invitation.room)
                guard !isStopped, epoch == connectionEpoch,
                      generation == history.generation(of: .room(invitation.room)),
                      roomInvitations.contains(invitation)
                else { return }
                planning.recordVerification(of: invitation.room)
                planning.record(PlanningInvitation(room: invitation.room, inviter: invitation.inviter, reason: invitation.reason))
            } catch {
                // The invitation remains available to generic room invitation handling.
            }
        }
    }

    func verifyPlanningService(of room: BareJID) async throws {
        let service = try await whileOnline { try await port.planningRoomService() }
        guard room.isPlanningRoom, service.localpart == nil, service.domain == room.domain else {
            throw PortError.invalidRequest
        }
    }

    func verifiedPlanningItems(in room: BareJID) async throws -> [PlanningItem] {
        let items = try await whileOnline { try await port.fetchPlanningItems(in: room) }
        guard items.contains(where: { $0.id == "event" && $0.kind == .event }) else {
            throw PlanningVerificationError.missingOverview
        }
        return items
    }

    func joinPlanningRoom(_ room: BareJID, ticket: UUID) async throws {
        guard !isStopped, connection == .online, !isConnectResetting else { throw PortError.notConnected }
        guard !isFenced(room), !directory.hasLeft(room) else { throw PortError.rejected }
        let epoch = connectionEpoch
        let joined = await presence.waitForRoomJoin(room) { await self.join(room, planningTicket: ticket) }
        guard epoch == connectionEpoch, !isStopped else { throw PortError.notConnected }
        guard !Task.isCancelled else { throw CancellationError() }
        guard joined else { throw PortError.rejected }
        try requirePlanningOperation(ticket, in: room)
        _ = try planningAffiliation(in: room)
    }

    func planningAffiliation(in room: BareJID) throws -> RoomAffiliation {
        guard !isStopped, connection == .online, !isConnectResetting else { throw PortError.notConnected }
        guard !isFenced(room), !directory.hasLeft(room),
              presence.joinedRooms.contains(room),
              let affiliation = selfOccupant(in: room)?.affiliation, affiliation.allowsPlanningAccess
        else { throw PortError.rejected }
        return affiliation
    }

    func requirePlanningOperation(_ ticket: UUID, in room: BareJID) throws {
        guard !isStopped, connection == .online, !isConnectResetting else { throw PortError.notConnected }
        guard !Task.isCancelled else { throw CancellationError() }
        guard planning.isCurrent(ticket, in: room) else { throw PortError.rejected }
    }

    func applyPlanningPresence(_ stanza: WirePresence, update: PresenceStore.Update) {
        let room = stanza.from.bare
        guard !isStopped, planning.hasVerified(room) else { return }
        switch update {
        case .destroyed:
            revokePlanningAccess(to: room)
        case let .joinFailed(_, condition):
            if let condition, ["forbidden", "registration-required", "item-not-found"].contains(condition) {
                revokePlanningAccess(to: room)
            }
        case .left:
            let statuses = stanza.occupant?.statusCodes ?? []
            if !statuses.isDisjoint(with: [301, 321, 322]) {
                revokePlanningAccess(to: room)
            } else if !statuses.isDisjoint(with: [307, 332, 333]) || planning.workspaces[room]?.phase == .ready {
                clearPlanningOccupancy(in: room)
            }
        case .joined, .occupant:
            guard let occupant = stanza.occupant, occupant.isSelf, stanza.kind == .available,
                  let affiliation = occupant.affiliation else { return }
            if affiliation.allowsPlanningAccess {
                planning.setAffiliation(affiliation, in: room)
            } else {
                revokePlanningAccess(to: room)
            }
        case .contact, .ignored:
            break
        }
    }

    func clearPlanningOccupancy(
        in room: BareJID, joinRequested: Bool = false, suspendChat: Bool = true, sendLeave: Bool = true
    ) {
        guard planning.hasVerified(room) else { return }
        let nick = presence.selfNicks[room] ?? (joinRequested ? account.nick : nil)
        planning.clearOccupancy(in: room, suspendChat: suspendChat)
        presence.markLeft(room)
        onDemandRooms.remove(room)
        if suspendChat {
            endHuddleInUnavailableRoom(room)
            directory.remove(room)
            directoryMutations.append(.remove(room))
        }
        forgetRoomContents(room)
        guard sendLeave, let nick, !isStopped, connection == .online else { return }
        let epoch = connectionEpoch
        let generation = history.generation(of: .room(room))
        Task {
            guard epoch == connectionEpoch, generation == history.generation(of: .room(room)),
                  !presence.joinedRooms.contains(room)
            else { return }
            await port.leaveRoom(room, nick: nick)
        }
    }

    func revokePlanningAccess(to room: BareJID) {
        guard planning.hasVerified(room) else { return }
        if !planning.isRevoked(room) {
            clearPlanningOccupancy(in: room)
            roomInvitations.removeAll { $0.room == room }
            planning.revoke(room)
        }
        reconcileRevokedPlanningBookmark(in: room)
    }
}

enum PlanningVerificationError: Error {
    case missingOverview
}
