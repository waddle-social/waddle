import WaddleKit

@MainActor
final class FakePlanning {
    var service = BareJID(parsing: "muc.waddle.test")!
    var rosterError: PortError?
    var hasOrganiserTiers = true
    var items: [BareJID: [PlanningItem]] = [:]
    var fetchResult: Result<Void, PortError> = .success(())
    var publishResult: Result<Void, PortError> = .success(())
    var published: [(room: BareJID, item: PlanningItem)] = []
    var itemFetches = 0
    let fetches = HeldCalls()
    let publishes = HeldCalls()
}

extension FakePort {
    func planningRoomService() async throws -> BareJID { planning.service }

    func fetchPlanningRoster(in room: BareJID) async throws -> (members: [RoomMember], hasOrganiserTiers: Bool) {
        if let error = planning.rosterError { throw error }
        return (try await listMembers(of: room), planning.hasOrganiserTiers)
    }

    func fetchPlanningItems(in room: BareJID) async throws -> [PlanningItem] {
        planning.itemFetches += 1
        let items = planning.items[room] ?? []
        await planning.fetches.wait()
        try planning.fetchResult.get()
        return items
    }

    func publishPlanningItem(_ item: PlanningItem, in room: BareJID) async throws -> PlanningItem {
        await planning.publishes.wait()
        try planning.publishResult.get()
        planning.published.append((room, item))
        var saved = item
        saved.author = item.author ?? me.jid
        planning.items[room, default: []].removeAll { $0.id == item.id }
        planning.items[room, default: []].append(saved)
        return saved
    }
}
