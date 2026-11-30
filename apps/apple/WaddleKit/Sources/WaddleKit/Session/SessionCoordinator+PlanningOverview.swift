import Foundation

extension SessionCoordinator {
    public func savePlanningStatus(_ status: PlanningStatus, in room: BareJID) async throws {
        try await withFreshPlanningWorkspace(in: room) { fresh, ticket in
            guard fresh.canOrganise, var event = fresh.event else { throw PortError.rejected }
            event.status = status
            try await saveOverviewItem(event, replacing: fresh.event, in: room, ticket: ticket)
        }
    }

    public func beginPlanningOverviewDraft(in room: BareJID, adding: Bool = false) async throws -> PlanningOverviewDraft {
        try await withFreshPlanningWorkspace(in: room) { fresh, _ in
            guard fresh.canOrganise, let generation = fresh.accessGeneration else { throw PortError.rejected }
            let event: PlanningItem
            if adding {
                guard fresh.canAddOverview else { throw PortError.rejected }
                event = PlanningItem(id: "event", kind: .event, title: "Event planning", status: .proposed)
            } else {
                guard let current = fresh.event else { throw PortError.rejected }
                event = current
            }
            return PlanningOverviewDraft(event, accessGeneration: generation, isNew: adding)
        }
    }

    public func savePlanningOverview(_ draft: PlanningOverviewDraft, in room: BareJID) async throws {
        try await withFreshPlanningWorkspace(in: room) { fresh, ticket in
            guard draft.canResume(in: fresh) else { throw PortError.rejected }
            let event = try draft.applying(to: fresh.event)
            try await saveOverviewItem(event, replacing: fresh.event, in: room, ticket: ticket)
        }
    }

    private func saveOverviewItem(
        _ event: PlanningItem, replacing previous: PlanningItem?, in room: BareJID, ticket: UUID
    ) async throws {
        guard event != previous else { return }
        try event.validateOverview()
        try await publishOverviewItem(event, in: room, ticket: ticket)
    }

    public func replyToPlanning(_ attendance: PlanningAttendance, in room: BareJID) async throws {
        guard attendance != .invited else { throw PortError.invalidRequest }
        try await withFreshPlanningWorkspace(in: room) { _, ticket in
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

    /// The picker supplies a writer only after the destination is confirmed.
    public func exportPlanningCalendar(
        _ room: BareJID,
        choosingDestination: () async throws -> ((String) throws -> Void)?
    ) async throws {
        try Task.checkCancellation()
        guard let write = try await choosingDestination() else { return }
        try Task.checkCancellation()
        try await withFreshPlanningWorkspace(in: room) { fresh, ticket in
            try requirePlanningOperation(ticket, in: room)
            try write(PlanningCalendar.text(items: fresh.items, room: room))
        }
    }

    public func planningMapURL(in room: BareJID) async throws -> URL {
        try await withFreshPlanningWorkspace(in: room) { fresh, _ in
            guard let location = fresh.event?.location, !location.isEmpty else { throw PortError.invalidRequest }
            var url = URLComponents()
            url.scheme = "https"
            url.host = "www.openstreetmap.org"
            url.path = "/search"
            url.queryItems = [URLQueryItem(name: "query", value: location)]
            url.percentEncodedQuery = url.percentEncodedQuery?.replacingOccurrences(of: "+", with: "%2B")
            guard let address = url.url else { throw PortError.invalidRequest }
            return address
        }
    }

    private func withFreshPlanningWorkspace<Value>(
        in room: BareJID,
        _ operation: (PlanningWorkspace, UUID) async throws -> Value
    ) async throws -> Value {
        try requirePlanningConnection()
        guard planning.workspaces[room]?.canAccess == true else { throw PortError.rejected }
        let ticket = try planning.begin(room, writing: true)
        defer { planning.end(ticket, in: room) }
        let fresh = try await readPlanning(in: room, ticket: ticket)
        try requirePlanningOperation(ticket, in: room)
        return try await operation(fresh, ticket)
    }
}
