import Foundation
import Observation

/// In-memory event overviews for the current account and connection.
@MainActor
@Observable
public final class PlanningStore {
    public private(set) var workspaces: [BareJID: PlanningWorkspace] = [:]
    @ObservationIgnored private var operations: [BareJID: Operation] = [:]

    private struct Operation {
        let ticket = UUID()
        let writing: Bool
    }

    func begin(_ room: BareJID, writing: Bool = false) throws -> UUID {
        guard operations[room]?.writing != true else { throw PortError.failed }
        // Opening again or making an edit supersedes an earlier read.
        let operation = Operation(writing: writing)
        operations[room] = operation
        return operation.ticket
    }

    func beginRefresh(_ room: BareJID) -> UUID? {
        guard operations[room] == nil else { return nil }
        let operation = Operation(writing: false)
        operations[room] = operation
        return operation.ticket
    }

    func isCurrent(_ ticket: UUID, in room: BareJID) -> Bool { operations[room]?.ticket == ticket }

    func end(_ ticket: UUID, in room: BareJID) {
        if isCurrent(ticket, in: room) { operations[room] = nil }
    }

    func load(_ workspace: PlanningWorkspace, in room: BareJID) {
        workspaces[room] = workspace
    }

    func store(_ item: PlanningItem, in room: BareJID) {
        workspaces[room]?.items.removeAll { $0.id == item.id }
        workspaces[room]?.items.append(item)
    }

    func invalidate(_ room: BareJID) {
        operations[room] = nil
        if workspaces[room] != nil { load(PlanningWorkspace(phase: .failed), in: room) }
    }

    func reset() {
        operations.removeAll()
        workspaces.removeAll()
    }
}
