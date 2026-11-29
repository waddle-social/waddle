import Foundation

extension SessionCoordinator {
    public func refreshPlanningBookmarks() async throws {
        let ticket = planning.beginBookmarkRefresh()
        let bookmarks = try await whileOnline { try await port.fetchPlanningBookmarks() }
        guard !Task.isCancelled else { throw CancellationError() }
        planning.loadBookmarks(bookmarks, at: ticket)
    }

    public func openPlanning(address: String) async throws -> BareJID {
        let text = address.trimmingCharacters(in: .whitespacesAndNewlines)
        guard let room = BareJID(parsing: text), room.isPlanningRoom else { throw PortError.invalidRequest }
        try await openPlanning(room)
        return room
    }

    public func openPlanning(_ room: BareJID) async throws {
        guard room.isPlanningRoom else { throw PortError.invalidRequest }
        let ticket = try planning.begin(room)
        defer { planning.end(ticket, in: room) }
        planning.showLoading(in: room)
        do {
            try await verifyPlanningService(of: room)
            try requirePlanningOperation(ticket, in: room)
            try await joinPlanningRoom(room)
            try await readPlanningWorkspace(room, ticket: ticket)
            planning.dismissInvitation(to: room)
        } catch {
            if planning.isCurrent(ticket, in: room) { planning.fail(room) }
            throw error
        }
    }

    public func refreshPlanning(_ room: BareJID) async throws {
        try await openPlanning(room)
    }

    public func acceptPlanningInvitation(_ invitation: PlanningInvitation) async throws -> BareJID {
        guard planning.invitations.contains(invitation) else { throw PortError.invalidRequest }
        try await openPlanning(invitation.room)
        return invitation.room
    }

    func receivePlanningInvitation(_ invitation: PlanningInvitation) {
        guard !isStopped, connection == .online, invitation.room.isPlanningRoom else { return }
        Task { [weak self] in
            guard let self else { return }
            do {
                try await verifyPlanningService(of: invitation.room)
                planning.record(invitation)
            } catch {
                // A relay outside the account's MUC service cannot offer a workspace here.
            }
        }
    }

    func verifyPlanningService(of room: BareJID) async throws {
        let service = try await whileOnline { try await port.planningRoomService() }
        guard room.isPlanningRoom, service.localpart == nil, service.domain == room.domain else {
            throw PortError.invalidRequest
        }
    }

    func joinPlanningRoom(_ room: BareJID) async throws {
        guard !isStopped, connection == .online, !isConnectResetting else { throw PortError.notConnected }
        guard !isFenced(room), !directory.hasLeft(room) else { throw PortError.rejected }
        let epoch = connectionEpoch
        let joined = await presence.waitForRoomJoin(room) { await self.join(room) }
        guard epoch == connectionEpoch, !isStopped else { throw PortError.notConnected }
        guard !Task.isCancelled else { throw CancellationError() }
        guard joined else { throw PortError.rejected }
        _ = try planningAffiliation(in: room)
    }

    func readPlanningWorkspace(_ room: BareJID, ticket: UUID) async throws {
        try requirePlanningOperation(ticket, in: room)
        _ = try planningAffiliation(in: room)
        let items: [PlanningItem]
        do {
            items = try await whileOnline { try await port.fetchPlanningItems(in: room) }
        } catch PortError.rejected {
            if planning.isCurrent(ticket, in: room) { revokePlanningAccess(to: room) }
            throw PortError.rejected
        }
        try requirePlanningOperation(ticket, in: room)
        guard items.contains(where: { $0.id == "event" && $0.kind == .event }) else { throw PortError.rejected }
        _ = try planningAffiliation(in: room)
        async let membersRequest = Self.attempt { try await self.port.listMembers(of: room) }
        let bookmarkTicket = planning.beginBookmarkRefresh()
        let bookmarks = try? await port.fetchPlanningBookmarks()
        let members = await membersRequest ?? []
        try requirePlanningOperation(ticket, in: room)
        let affiliation = try planningAffiliation(in: room)
        planning.load(
            PlanningWorkspace(
                phase: .ready,
                items: items,
                members: members.filter { $0.affiliation.allowsPlanningAccess }.sorted { $0.jid < $1.jid },
                affiliation: affiliation,
                notifyMode: planning.bookmarks.first { $0.room == room }?.mode ?? .onMention
            ), in: room)
        if let bookmarks { planning.loadBookmarks(bookmarks, at: bookmarkTicket) }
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
        guard !isStopped, room.isPlanningRoom else { return }
        switch update {
        case .destroyed:
            revokePlanningAccess(to: room)
        case let .joinFailed(_, condition):
            if let condition, ["forbidden", "registration-required", "item-not-found"].contains(condition) {
                revokePlanningAccess(to: room)
            }
        case .left:
            if stanza.occupant?.removesAccess == true {
                revokePlanningAccess(to: room)
            } else if planning.workspaces[room]?.phase == .ready {
                clearPlanningOccupancy(in: room)
            }
        case .joined, .occupant:
            guard let occupant = stanza.occupant, occupant.isSelf, stanza.kind == .available,
                let affiliation = occupant.affiliation
            else { return }
            if affiliation.allowsPlanningAccess {
                planning.setAffiliation(affiliation, in: room)
            } else {
                revokePlanningAccess(to: room)
            }
        case .contact, .ignored:
            break
        }
    }

    func clearPlanningOccupancy(in room: BareJID) {
        guard room.isPlanningRoom else { return }
        planning.clearOccupancy(in: room)
        onDemandRooms.remove(room)
    }

    func revokePlanningAccess(to room: BareJID) {
        guard room.isPlanningRoom else { return }
        if planning.workspaces[room] != nil, directory.channel(for: room) != nil {
            directory.remove(room)
            directoryMutations.append(.remove(room))
        }
        planning.revoke(room)
        onDemandRooms.remove(room)
    }
}
