import Foundation

extension SessionCoordinator {
    public func savePlanningStatus(_ status: PlanningStatus, in room: BareJID) async throws {
        try await updatePlanningOverview(in: room) { $0.status = status }
    }

    public func savePlanningOverview(_ draft: PlanningOverviewDraft, in room: BareJID) async throws {
        try await updatePlanningOverview(in: room) { try draft.apply(to: &$0) }
    }

    private func updatePlanningOverview(
        in room: BareJID, change: (inout PlanningItem) throws -> Void
    ) async throws {
        try await withPlanningWorkspace(in: room) { workspace, ticket in
            guard workspace.canOrganise else { throw PortError.rejected }
            let fresh = try await readPlanning(in: room, ticket: ticket)
            guard fresh.canOrganise, var event = fresh.event else { throw PortError.rejected }
            try change(&event)
            guard event != fresh.event else { return }
            try event.validateOverview()
            try await publishOverviewItem(event, in: room, ticket: ticket)
        }
    }

    public func replyToPlanning(_ attendance: PlanningAttendance, in room: BareJID) async throws {
        guard attendance != .invited else { throw PortError.invalidRequest }
        try await withPlanningWorkspace(in: room) { _, ticket in
            let fresh = try await readPlanning(in: room, ticket: ticket)
            guard fresh.event != nil else { throw PortError.rejected }
            let jid = account.jid.description
            let item = PlanningItem(id: "attendance:\(jid)", kind: .attendance, title: jid, attendance: attendance)
            try await publishOverviewItem(item, in: room, ticket: ticket)
        }
    }

    private func publishOverviewItem(_ item: PlanningItem, in room: BareJID, ticket: UUID) async throws {
        do {
            let saved = try await whileOnline { try await port.publishPlanningItem(item, in: room) }
            try requirePlanningOperation(ticket, in: room)
            planning.store(saved, in: room)
        } catch PortError.rejected {
            // Write access can be lost independently of read access.
            _ = try? await readPlanning(in: room, ticket: ticket)
            throw PortError.rejected
        }
    }

    public func exportPlanningCalendar(_ room: BareJID) async throws -> String {
        try await withPlanningWorkspace(in: room) { _, ticket in
            let fresh = try await readPlanning(in: room, ticket: ticket)
            return try PlanningCalendar.text(items: fresh.items, room: room)
        }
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

    private func currentPlanningWorkspace(in room: BareJID) throws -> PlanningWorkspace {
        try requirePlanningConnection()
        guard let workspace = planning.workspaces[room], workspace.canAccess else { throw PortError.rejected }
        return workspace
    }

    private func withPlanningWorkspace<Value>(
        in room: BareJID,
        _ operation: (PlanningWorkspace, UUID) async throws -> Value
    ) async throws -> Value {
        let workspace = try currentPlanningWorkspace(in: room)
        let ticket = try planning.begin(room, writing: true)
        defer { planning.end(ticket, in: room) }
        return try await operation(workspace, ticket)
    }
}
