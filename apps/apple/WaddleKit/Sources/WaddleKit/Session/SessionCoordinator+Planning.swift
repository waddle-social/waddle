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
            var items = try await verifiedPlanningItems(in: room)
            try requirePlanningOperation(ticket, in: room)
            let wasRevoked = planning.isRevoked(room)
            planning.restoreAccess(to: room)
            var bookmark = planning.bookmarks.first { $0.room == room }
            if reopening {
                if directory.hasLeft(room) || wasRevoked || bookmark?.hasLeft == true {
                    bookmark = try await planningBookmarkRestoringMembership(in: room, ticket: ticket)
                } else {
                    bookmark = (try? await planningBookmarkRestoringMembership(in: room, ticket: ticket)) ?? bookmark
                }
                try requirePlanningOperation(ticket, in: room)
            }
            requestedJoin = !presence.joinedRooms.contains(room)
            try await joinPlanningRoom(room, ticket: ticket)
            try requirePlanningOperation(ticket, in: room)
            if requestedJoin {
                items = try await verifiedPlanningItems(in: room)
                try requirePlanningOperation(ticket, in: room)
            }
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
                break // The gated read already handled any current denial.
            case PortError.notConnected:
                break // The chat follows the normal stream reconnect path.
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
        let isCandidate = invitation.room.isPlanningRoom && invitation.password == nil && invitation.continuation == nil
        planning.stageInvitation(to: invitation.room, eligible: isCandidate)
        guard isCandidate else { return }
        Task { [weak self] in await self?.verifyPlanningInvitation(invitation) }
    }

    func retryPendingPlanningInvitations() async {
        for invitation in roomInvitations {
            guard !Task.isCancelled else { return }
            await verifyPlanningInvitation(invitation)
        }
    }

    private func verifyPlanningInvitation(_ invitation: RoomInvitation) async {
        let room = invitation.room
        let epoch = connectionEpoch
        guard !isStopped, connection == .online, roomInvitations.contains(invitation),
              let ticket = planning.beginInvitationCheck(in: room, epoch: epoch)
        else { return }
        let generation = history.generation(of: .room(room))
        var retry = true
        defer { planning.endInvitationCheck(ticket, epoch: epoch, in: room, retry: retry) }

        func isCurrent() -> Bool {
            !Task.isCancelled && !isStopped && epoch == connectionEpoch
                && generation == history.generation(of: .room(room))
                && planning.isCurrentInvitationCheck(ticket, epoch: epoch, in: room)
                && roomInvitations.contains(invitation)
        }

        do {
            try await verifyPlanningService(of: room)
            guard isCurrent() else { return }
            _ = try await verifiedPlanningItems(in: room)
            guard isCurrent() else { return }
            retry = false
            planning.recordVerification(of: room)
            planning.record(PlanningInvitation(room: room, inviter: invitation.inviter, reason: invitation.reason))
        } catch {
            // A verified denial or a non-planning room is definitive for this invitation.
            if isCurrent(), error is PlanningReadError || error is PlanningVerificationError
                || error as? PortError == .invalidRequest {
                retry = false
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
        let epoch = connectionEpoch
        let access = planning.accessGeneration(of: room)
        let items: [PlanningItem]
        do {
            items = try await whileOnline { try await port.fetchPlanningItems(in: room) }
        } catch let error as PlanningReadError {
            // Foreground actions replace operation tickets without changing access.
            if !isStopped, epoch == connectionEpoch, access == planning.accessGeneration(of: room) {
                revokePlanningAccess(to: room)
            }
            throw error
        }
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

    /// An existing-room join must not create a room (XEP-0045 §10.1).
    func rejectAccidentalPlanningCreation(_ stanza: WirePresence) -> Bool {
        let room = stanza.from.bare
        guard !isStopped, let join = planning.existingRoomJoins[room] else { return false }
        let occupant = stanza.occupant
        if join == .cancellingCreation {
            // Joins already on the wire may still answer before the leave takes effect.
            if stanza.kind == .unavailable, occupant?.isSelf == true || occupant?.roomDestroyed == true {
                planning.existingRoomJoins[room] = nil
            }
            return stanza.kind == .available && occupant?.isSelf == true
        }
        if case .error = stanza.kind {
            planning.existingRoomJoins[room] = nil
            return false
        }
        guard stanza.kind == .available, let nick = stanza.from.resource,
              let occupant, occupant.isSelf else { return false }
        guard occupant.statusCodes.contains(201) else {
            planning.existingRoomJoins[room] = nil
            return false
        }
        // Leaving before initial configuration cancels the new, still locked room.
        planning.existingRoomJoins[room] = .cancellingCreation
        revokePlanningAccess(to: room, occupantNick: nick)
        return true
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
            } else if !statuses.isDisjoint(with: [332, 333]) {
                planning.clearOccupancy(in: room, suspendChat: false)
            } else if statuses.contains(307) || planning.workspaces[room]?.phase == .ready {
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
        in room: BareJID, joinRequested: Bool = false, suspendChat: Bool = true, occupantNick: String? = nil
    ) {
        guard planning.hasVerified(room) else { return }
        let nick = occupantNick ?? presence.selfNicks[room] ?? (joinRequested ? account.nick : nil)
        planning.clearOccupancy(in: room, suspendChat: suspendChat)
        presence.markLeft(room)
        onDemandRooms.remove(room)
        if suspendChat {
            endHuddleInUnavailableRoom(room)
            directory.remove(room)
            directoryMutations.append(.remove(room))
        }
        forgetRoomContents(room)
        guard let nick, !isStopped, connection == .online else { return }
        let epoch = connectionEpoch
        let generation = history.generation(of: .room(room))
        Task {
            guard epoch == connectionEpoch, generation == history.generation(of: .room(room)),
                  !presence.joinedRooms.contains(room)
            else { return }
            await port.leaveRoom(room, nick: nick)
        }
    }

    func revokePlanningAccess(to room: BareJID, occupantNick: String? = nil) {
        guard planning.hasVerified(room) else { return }
        if !planning.isRevoked(room) || occupantNick != nil {
            clearPlanningOccupancy(in: room, occupantNick: occupantNick)
            roomInvitations.removeAll { $0.room == room }
            planning.revoke(room)
        }
        reconcileRevokedPlanningBookmark(in: room)
    }
}

enum PlanningVerificationError: Error {
    case missingOverview
}
