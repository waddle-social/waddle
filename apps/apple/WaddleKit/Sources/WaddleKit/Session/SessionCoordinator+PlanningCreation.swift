import Foundation

extension SessionCoordinator {
    public func createPlanningSpace(named name: String) async throws -> BareJID {
        let title = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard title.count <= 200 else { throw PortError.invalidRequest }
        return try await createPlanningSpace(for: .standalone(title))
    }

    public func createPlanningSpace(for eventID: String) async throws -> BareJID {
        try await createPlanningSpace(for: .calendarEvent(eventID))
    }

    private func createPlanningSpace(for creation: PlanningStore.Creation) async throws -> BareJID {
        let creationTicket = try planning.beginCreation(creation)
        defer { planning.endCreation(creationTicket, creation) }

        let overview: PlanningItem
        switch creation {
        case let .standalone(title):
            overview = PlanningItem(
                id: "event", kind: .event, title: title, timezone: TimeZone.current.identifier, status: .proposed
            )
        case let .calendarEvent(id):
            guard events.event(id) != nil else { throw PortError.invalidRequest }
            let current = try await fetchPlanningCalendarEvent(id)
            guard planning.isCurrentCreation(creationTicket, creation) else { throw PortError.notConnected }
            if let linked = current.workspaceRoom {
                events.save(current)
                planning.complete(creation)
                return linked
            }
            guard events.canManage else { throw PortError.rejected }
            overview = PlanningItem(
                id: "event", kind: .event, title: current.title,
                description: current.details, location: current.location, timezone: "UTC",
                startsAt: current.start?.date(in: .gmt), endsAt: current.end?.date(in: .gmt), status: .proposed
            )
        }

        let previous = planning.pendingRoom(for: creation)
        if previous?.overviewPublished != true { try overview.validateOverview() }
        var pending: PlanningStore.PendingRoom
        if let previous {
            pending = previous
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
        if previous == nil { presence.markLeft(room) }
        try await joinPlanningRoom(room, ticket: ticket)
        try requirePlanningOperation(ticket, in: room)
        try requirePlanningOrganiser(in: room)

        if !pending.overviewPublished {
            _ = try await whileOnline { try await port.publishPlanningItem(overview, in: room) }
            try requirePlanningOperation(ticket, in: room)
            pending.overviewPublished = true
            planning.remember(pending, for: creation)
        }
        planning.recordVerification(of: room)

        if case let .calendarEvent(id) = creation {
            // The available publisher rewrites the master. Use the most recent
            // snapshot and keep any link already saved by another attempt.
            let current = try await fetchPlanningCalendarEvent(id)
            try requirePlanningOperation(ticket, in: room)
            if let linked = current.workspaceRoom {
                events.save(current)
                planning.complete(creation)
                return linked
            }
            guard events.canManage else { throw PortError.rejected }
            try requirePlanningOrganiser(in: room)
            let saved = try await whileOnline { try await port.linkPlanningRoom(room, to: current) }
            try requirePlanningOperation(ticket, in: room)
            events.save(saved)
        }
        planning.complete(creation)
        return room
    }

    private func fetchPlanningCalendarEvent(_ id: String) async throws -> CommunityEvent {
        let fetched = try await whileOnline { try await port.fetchEvents() }
        guard !Task.isCancelled else { throw CancellationError() }
        guard let event = fetched.first(where: { $0.id == id }) else {
            throw PortError.rejected
        }
        return event
    }

    private func requirePlanningOrganiser(in room: BareJID) throws {
        let affiliation = try planningAffiliation(in: room)
        guard affiliation == .owner || affiliation == .admin else { throw PortError.rejected }
    }
}
