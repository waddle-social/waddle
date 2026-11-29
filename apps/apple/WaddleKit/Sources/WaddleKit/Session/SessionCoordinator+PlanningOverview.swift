import Foundation

extension SessionCoordinator {
    public func savePlanningStatus(_ status: PlanningStatus, in room: BareJID) async throws {
        try await updatePlanningOverview(in: room) { $0.status = status }
    }

    public func savePlanningOverview(_ event: PlanningItem, in room: BareJID) async throws {
        let title = event.title.trimmingCharacters(in: .whitespacesAndNewlines)
        guard event.id == "event", event.kind == .event else {
            throw PortError.invalidRequest
        }
        try await updatePlanningOverview(in: room) { overview in
            overview.title = title
            overview.description = event.description
            overview.location = event.location
            overview.timezone = event.timezone
            overview.startsAt = event.startsAt
            overview.endsAt = event.endsAt
        }
    }

    private func updatePlanningOverview(
        in room: BareJID, change: (inout PlanningItem) -> Void
    ) async throws {
        try await withPlanningWorkspace(in: room) { workspace, ticket in
            guard workspace.canOrganise else { throw PortError.rejected }
            let items: [PlanningItem]
            do {
                items = try await verifiedPlanningItems(in: room)
            } catch {
                throw handlingPlanningReadFailure(error, in: room, ticket: ticket)
            }
            try requirePlanningOperation(ticket, in: room)
            guard try currentPlanningWorkspace(in: room).canOrganise,
                var event = items.first(where: { $0.id == "event" && $0.kind == .event })
            else { throw PortError.rejected }
            change(&event)
            try event.validateOverview()
            try await publishOverviewItem(event, in: room, ticket: ticket)
        }
    }

    public func replyToPlanning(_ attendance: PlanningAttendance, in room: BareJID) async throws {
        guard attendance != .invited else { throw PortError.invalidRequest }
        try await withPlanningWorkspace(in: room) { _, ticket in
            let jid = account.jid.description
            let item = PlanningItem(id: "attendance:\(jid)", kind: .attendance, title: jid, attendance: attendance)
            try await publishOverviewItem(item, in: room, ticket: ticket)
        }
    }

    private func publishOverviewItem(_ item: PlanningItem, in room: BareJID, ticket: UUID) async throws {
        let saved = try await whileOnline { try await port.publishPlanningItem(item, in: room) }
        try requirePlanningOperation(ticket, in: room)
        planning.store(saved, in: room)
    }

    public func inviteToPlanning(_ invitee: BareJID, in room: BareJID) async throws {
        guard invitee.localpart != nil, invitee != account.jid, invitee.domain == account.jid.domain else {
            throw PortError.invalidRequest
        }
        try await withPlanningWorkspace(in: room) { workspace, ticket in
            guard workspace.canOrganise else { throw PortError.rejected }
            try await whileOnline { try await port.inviteToRoom(invitee, in: room, reason: nil) }
            try requirePlanningOperation(ticket, in: room)
            let members = try? await whileOnline { try await port.listMembers(of: room) }
            try requirePlanningOperation(ticket, in: room)
            if let members { planning.storeMembers(members, in: room) }
        }
    }

    public func changePlanningRole(_ affiliation: RoomAffiliation, of jid: BareJID, in room: BareJID) async throws {
        try await withPlanningWorkspace(in: room) { workspace, ticket in
            guard let member = workspace.members.first(where: { $0.jid == jid }) else { throw PortError.invalidRequest }
            switch affiliation {
            case .none:
                guard workspace.mayRemove(member, account: account.jid) else { throw PortError.rejected }
            case .member, .admin:
                guard workspace.mayChangeRole(of: member, account: account.jid) else { throw PortError.rejected }
            case .owner, .outcast:
                throw PortError.invalidRequest
            }
            guard member.affiliation != affiliation else { return }
            try await whileOnline { try await port.setAffiliation(affiliation, of: jid, in: room, reason: nil) }
            try requirePlanningOperation(ticket, in: room)
            planning.storeMember(jid, affiliation: affiliation, in: room)
        }
    }

    public func exportPlanningCalendar(_ room: BareJID) throws -> String {
        let workspace = try currentPlanningWorkspace(in: room)
        return try PlanningCalendar.text(items: workspace.items, room: room)
    }

    public func planningMapURL(in room: BareJID) throws -> URL {
        let workspace = try currentPlanningWorkspace(in: room)
        guard let location = workspace.event?.location, !location.isEmpty else { throw PortError.invalidRequest }
        var url = URLComponents()
        url.scheme = "https"
        url.host = "www.openstreetmap.org"
        url.path = "/search"
        url.queryItems = [URLQueryItem(name: "query", value: location)]
        url.percentEncodedQuery = url.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
        guard let address = url.url else { throw PortError.invalidRequest }
        return address
    }

    func currentPlanningWorkspace(in room: BareJID) throws -> PlanningWorkspace {
        let affiliation = try planningAffiliation(in: room)
        guard var workspace = planning.workspaces[room], workspace.phase == .ready else { throw PortError.rejected }
        workspace.affiliation = affiliation
        return workspace
    }

    func withPlanningWorkspace<Value>(
        in room: BareJID,
        _ operation: (PlanningWorkspace, UUID) async throws -> Value
    ) async throws -> Value {
        let workspace = try currentPlanningWorkspace(in: room)
        let ticket = try planning.begin(room)
        defer { planning.end(ticket, in: room) }
        return try await operation(workspace, ticket)
    }
}
