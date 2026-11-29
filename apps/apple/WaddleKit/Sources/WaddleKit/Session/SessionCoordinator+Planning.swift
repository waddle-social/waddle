import Foundation

extension SessionCoordinator {
    public func openPlanning(_ room: BareJID) async throws {
        try requirePlanningConnection()
        guard room.isPlanningRoom else { throw PortError.invalidRequest }
        let ticket = try planning.begin(room)
        defer { planning.end(ticket, in: room) }

        planning.load(PlanningWorkspace(phase: .loading), in: room)
        do {
            let service = try await whileOnline { try await port.planningRoomService() }
            try requirePlanningOperation(ticket, in: room)
            guard service.localpart == nil, service.domain == room.domain else { throw PortError.invalidRequest }
        } catch {
            handlePlanningReadFailure(error, in: room, ticket: ticket)
            throw error
        }
        _ = try await readPlanning(in: room, ticket: ticket)
    }

    public func refreshPlanning(_ room: BareJID) async throws {
        try requirePlanningConnection()
        guard planning.workspaces[room]?.canAccess == true,
              let ticket = planning.beginRefresh(room) else { return }
        defer { planning.end(ticket, in: room) }
        _ = try await readPlanning(in: room, ticket: ticket)
    }

    /// A successful planning read proves member access. The affiliation list
    /// can establish organiser access even when the account has no occupant.
    func readPlanning(in room: BareJID, ticket: UUID) async throws -> PlanningWorkspace {
        do {
            try requirePlanningOperation(ticket, in: room)
            let members = (try? await port.listMembers(of: room)) ?? []
            try requirePlanningOperation(ticket, in: room)
            let items = try await whileOnline { try await port.fetchPlanningItems(in: room) }
            try requirePlanningOperation(ticket, in: room)

            let roster = members.filter { $0.affiliation.allowsPlanningAccess }
            let affiliation = roster.first { $0.jid == account.jid }?.affiliation ?? .member
            let workspace = PlanningWorkspace(
                phase: .ready, items: items, members: roster.sorted { $0.jid < $1.jid }, affiliation: affiliation
            )
            planning.load(workspace, in: room)
            return workspace
        } catch {
            handlePlanningReadFailure(error, in: room, ticket: ticket)
            throw error
        }
    }

    private func handlePlanningReadFailure(_ error: any Error, in room: BareJID, ticket: UUID) {
        if planning.isCurrent(ticket, in: room), !(error is CancellationError) {
            planning.invalidate(room)
        }
    }

    func requirePlanningOperation(_ ticket: UUID, in room: BareJID) throws {
        try requirePlanningConnection()
        try Task.checkCancellation()
        guard planning.isCurrent(ticket, in: room) else { throw PortError.rejected }
    }

    func requirePlanningConnection() throws {
        guard !isStopped, connection == .online, !isConnectResetting else { throw PortError.notConnected }
    }
}
