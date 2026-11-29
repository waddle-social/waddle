import Foundation

extension SessionCoordinator {
    public func createPlanningSpace(named name: String) async throws -> BareJID {
        let title = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !title.isEmpty, title.count <= 200 else { throw PortError.invalidRequest }
        let event = PlanningItem(
            id: "event", kind: .event, title: title, timezone: TimeZone.current.identifier, status: .proposed
        )
        return try await createPlanningSpace(event, for: .standalone(title))
    }

    public func createPlanningSpace(for eventID: String) async throws -> BareJID {
        guard let event = events.event(eventID) else { throw PortError.invalidRequest }
        if let linked = event.workspaceRoom {
            planning.complete(.calendarEvent(eventID))
            return linked
        }
        guard events.canManage else { throw PortError.rejected }
        let utc = TimeZone(secondsFromGMT: 0)!
        let overview = PlanningItem(
            id: "event", kind: .event, title: event.title,
            description: event.details, location: event.location, timezone: "UTC",
            startsAt: event.start?.date(in: utc), endsAt: event.end?.date(in: utc), status: .proposed
        )
        return try await createPlanningSpace(overview, for: .calendarEvent(eventID))
    }

    private func createPlanningSpace(_ overview: PlanningItem, for creation: PlanningStore.Creation) async throws -> BareJID {
        let creationTicket = try planning.beginCreation(creation)
        defer { planning.endCreation(creationTicket, creation) }
        var pending: PlanningStore.PendingRoom
        let isNew = planning.pendingRoom(for: creation) == nil
        if let existing = planning.pendingRoom(for: creation) {
            pending = existing
        } else {
            let created = try await whileOnline { try await port.createPlanningRoom(named: overview.title) }
            guard planning.isCurrentCreation(creationTicket, creation) else { throw PortError.notConnected }
            pending = PlanningStore.PendingRoom(room: created)
            planning.remember(pending, for: creation)
        }
        let room = pending.room
        let ticket = try planning.begin(room)
        defer { planning.end(ticket, in: room) }

        try await verifyPlanningService(of: room)
        try requirePlanningOperation(ticket, in: room)
        // Room creation leaves after configuring it. Ignore the first join's occupancy.
        if isNew { presence.markLeft(room) }
        try await joinPlanningRoom(room)
        try requirePlanningOperation(ticket, in: room)
        try requirePlanningOrganiser(in: room)

        if !pending.overviewPublished {
            _ = try await whileOnline { try await port.publishPlanningItem(overview, in: room) }
            try requirePlanningOperation(ticket, in: room)
            pending.overviewPublished = true
            planning.remember(pending, for: creation)
        }

        if case let .calendarEvent(id) = creation {
            guard events.canManage, let current = events.event(id) else { throw PortError.rejected }
            if let linked = current.workspaceRoom {
                planning.complete(creation)
                return linked
            }
            try requirePlanningOrganiser(in: room)
            let saved = try await whileOnline { try await port.linkPlanningRoom(room, to: current) }
            events.save(saved)
            try requirePlanningOperation(ticket, in: room)
        }
        planning.complete(creation)
        return room
    }

    private func requirePlanningOrganiser(in room: BareJID) throws {
        let affiliation = try planningAffiliation(in: room)
        guard affiliation == .owner || affiliation == .admin else { throw PortError.rejected }
    }
}
