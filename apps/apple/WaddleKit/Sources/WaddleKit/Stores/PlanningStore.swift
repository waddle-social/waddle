import Foundation
import Observation

/// In-memory event overviews for the current account and connection.
@MainActor
@Observable
public final class PlanningStore {
    public private(set) var workspaces: [BareJID: PlanningWorkspace] = [:]
    @ObservationIgnored private var operations: [BareJID: Operation] = [:]
    @ObservationIgnored private var writeWaiters: [BareJID: [CheckedContinuation<Void, Never>]] = [:]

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

    func waitForWrite(in room: BareJID) async {
        while operations[room]?.writing == true, !Task.isCancelled {
            await withCheckedContinuation { writeWaiters[room, default: []].append($0) }
        }
    }

    func isCurrent(_ ticket: UUID, in room: BareJID) -> Bool { operations[room]?.ticket == ticket }

    func end(_ ticket: UUID, in room: BareJID) {
        if isCurrent(ticket, in: room) { finishOperation(in: room) }
    }

    func load(_ workspace: PlanningWorkspace, in room: BareJID) {
        workspaces[room] = workspace
    }

    func store(_ item: PlanningItem, in room: BareJID) {
        workspaces[room]?.items.removeAll { $0.id == item.id }
        workspaces[room]?.items.append(item)
    }

    func invalidate(_ room: BareJID) {
        finishOperation(in: room)
        if workspaces[room] != nil { load(PlanningWorkspace(phase: .failed), in: room) }
    }

    func reset() {
        operations.removeAll()
        workspaces.removeAll()
        for room in Array(writeWaiters.keys) { finishOperation(in: room) }
    }

    private func finishOperation(in room: BareJID) {
        operations[room] = nil
        writeWaiters.removeValue(forKey: room)?.forEach { $0.resume() }
    }
}
