import Foundation
import Observation

/// The bots each room declares, as the server last listed them.
@MainActor
@Observable
public final class RoomBotStore {
    typealias Lookup = @MainActor (BareJID) async -> [RoomBot]?

    private struct Request {
        let room: BareJID
        let epoch: Int
        let id: UUID
        let task: Task<Void, Never>
    }

    private struct Listing: Equatable {
        let bots: [RoomBot]
        let epoch: Int
    }

    private var listings: [BareJID: Listing] = [:]
    @ObservationIgnored private var pending: [BareJID: Request] = [:]
    @ObservationIgnored private var homeRequest: Request?

    public init() {}

    public func bots(in room: BareJID) -> [RoomBot] {
        listings[room]?.bots ?? []
    }

    /// Whether `jid` is one of the bots `room` declares.
    public func isDeclared(_ jid: BareJID, in room: BareJID) -> Bool {
        bots(in: room).contains { $0.jid == jid }
    }

    func refresh(in room: BareJID, epoch: Int, lookup: @escaping Lookup) async {
        await request(in: room, epoch: epoch, lookup: lookup).task.value
    }

    func pendingRefresh(in room: BareJID, epoch: Int) -> Task<Void, Never>? {
        guard let request = pending[room], request.epoch == epoch else { return nil }
        return request.task
    }

    /// Discover one room at a time, even if a new Home task starts while the old
    /// task is waiting. A cancelled scan stops after its shared request settles.
    func discoverForHome(_ rooms: [BareJID], epoch: Int, canLoad: (BareJID) -> Bool, lookup: @escaping Lookup) async {
        var attempted: Set<BareJID> = []
        for room in rooms {
            while let active = homeRequest, active.epoch == epoch {
                guard !Task.isCancelled else { return }
                attempted.insert(active.room)
                await finishHomeRequest(active)
            }
            guard !Task.isCancelled else { return }
            guard attempted.insert(room).inserted, listings[room]?.epoch != epoch, canLoad(room) else { continue }
            let next = request(in: room, epoch: epoch, lookup: lookup)
            homeRequest = next
            await finishHomeRequest(next)
        }
    }

    private func finishHomeRequest(_ request: Request) async {
        await request.task.value
        if homeRequest?.id == request.id { homeRequest = nil }
    }

    private func request(in room: BareJID, epoch: Int, lookup: @escaping Lookup) -> Request {
        if let running = pending[room], running.epoch == epoch { return running }
        pending[room]?.task.cancel()
        let id = UUID()
        let task = Task { [weak self] in
            let listed = await lookup(room)
            guard let self, pending[room]?.id == id else { return }
            pending[room] = nil
            guard let listed else { return }
            let sorted = listed.sorted { $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending }
            let listing = Listing(bots: sorted, epoch: epoch)
            guard listings[room] != listing else { return }
            listings[room] = listing
        }
        let request = Request(room: room, epoch: epoch, id: id, task: task)
        pending[room] = request
        return request
    }

    public func clear() {
        for request in pending.values { request.task.cancel() }
        homeRequest = nil
        pending.removeAll()
        listings.removeAll()
    }
}
