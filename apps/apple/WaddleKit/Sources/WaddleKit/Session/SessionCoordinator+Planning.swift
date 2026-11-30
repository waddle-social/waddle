import Foundation

extension SessionCoordinator {
    public func openPlanning(_ room: BareJID) async throws {
        try requirePlanningConnection()
        guard room.localpart != nil else { throw PortError.invalidRequest }
        let epoch = connectionEpoch
        let generation = planning.trackAccess(in: room)
        await planning.waitForWrite(in: room)
        try Task.checkCancellation()
        guard epoch == connectionEpoch else { throw PortError.notConnected }
        try requirePlanningConnection()
        guard generation == planning.accessGeneration(in: room) else { throw CancellationError() }

        let ticket = try planning.begin(room)
        planning.load(PlanningWorkspace(phase: .loading), in: room)
        // The result belongs to the shared workspace. Closing one window
        // must not cancel the read another window is waiting to display.
        try await Task {
            defer { planning.end(ticket, in: room) }
            try await loadPlanning(in: room, ticket: ticket)
        }.value
        try Task.checkCancellation()
    }

    private func loadPlanning(in room: BareJID, ticket: UUID) async throws {
        do {
            try requirePlanningOperation(ticket, in: room)
            let service = try await whileOnline { try await port.planningRoomService() }
            try requirePlanningOperation(ticket, in: room)
            guard service.localpart == nil, service.domain == room.domain else { throw PortError.invalidRequest }
        } catch {
            try failPlanningRead(error, in: room, ticket: ticket)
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
            let roster = try? await port.fetchPlanningRoster(in: room)
            try requirePlanningOperation(ticket, in: room)
            let items = try await whileOnline { try await port.fetchPlanningItems(in: room) }
            try requirePlanningOperation(ticket, in: room)

            let members = roster?.members.filter { $0.affiliation.allowsPlanningAccess }
            let affiliation = members?.first { $0.jid == account.jid }?.affiliation
                ?? (roster?.hasOrganiserTiers == true ? .member : nil)
            var workspace = PlanningWorkspace(
                phase: .ready, items: items,
                members: members?.sorted { $0.jid < $1.jid } ?? [],
                affiliation: affiliation
            )
            workspace.accessGeneration = planning.confirmAccess(affiliation, in: room)
            planning.load(workspace, in: room)
            return workspace
        } catch PortError.rejected {
            // A window can close while its request is in flight. A denial
            // still applies to the other windows sharing this workspace.
            try requirePlanningConnection()
            guard planning.isCurrent(ticket, in: room) else { throw CancellationError() }
            planning.revokeAccess(in: room)
            try Task.checkCancellation()
            throw PortError.rejected
        } catch {
            try failPlanningRead(error, in: room, ticket: ticket)
        }
    }

    private func failPlanningRead(_ error: any Error, in room: BareJID, ticket: UUID) throws -> Never {
        try requirePlanningOperation(ticket, in: room)
        planning.invalidate(room)
        throw error
    }

    func requirePlanningOperation(_ ticket: UUID, in room: BareJID) throws {
        try requirePlanningConnection()
        try Task.checkCancellation()
        guard planning.isCurrent(ticket, in: room) else { throw CancellationError() }
    }

    func requirePlanningConnection() throws {
        guard !isStopped, connection == .online, !isConnectResetting else { throw PortError.notConnected }
    }

    func updatePlanningAccess(from wirePresence: WirePresence) {
        guard wirePresence.from.resource != nil, let occupant = wirePresence.occupant, occupant.isSelf else { return }
        let room = wirePresence.from.bare
        switch wirePresence.kind {
        case .available:
            guard let affiliation = occupant.affiliation, let nick = presence.selfNicks[room],
                  let prior = presence.occupant(named: nick, in: room)?.affiliation else { return }
            let lostReadAccess = prior.allowsPlanningAccess && !affiliation.allowsPlanningAccess
            let lostOrganiserAccess = prior.isPlanningOrganiser && !affiliation.isPlanningOrganiser
            if lostReadAccess || lostOrganiserAccess { planning.revokeAccess(in: room) }
        case .unavailable:
            if occupant.revokesSelfAccess { planning.revokeAccess(in: room) }
        case .error, .other:
            break
        }
    }
}
