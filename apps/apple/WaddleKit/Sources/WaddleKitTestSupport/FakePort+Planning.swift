import WaddleKit

@MainActor
final class FakePlanning {
    var roomToCreate = BareJID(parsing: "event-a@muc.waddle.test")!
    var service = BareJID(parsing: "muc.waddle.test")!
    var items: [BareJID: [PlanningItem]] = [:]
    var bookmarks: [PlanningBookmark] = []
    var inviteResult: Result<Void, PortError> = .success(())
    var affiliationResult: Result<Void, PortError> = .success(())
    var serviceResult: Result<Void, PortError> = .success(())
    var fetchResult: Result<Void, PortError> = .success(())
    var readErrors: [BareJID: PlanningReadError] = [:]
    var publishResult: Result<Void, PortError> = .success(())

    var createdNames: [String] = []
    var published: [(room: BareJID, item: PlanningItem)] = []
    var linkedEvents: [(room: BareJID, event: CommunityEvent)] = []
    var bookmarkWrites: [PlanningBookmark] = []
    var serviceLookups = 0
    var itemFetches = 0
    var inviteRequests: [(room: BareJID, invitee: BareJID)] = []
    var affiliationWrites: [(room: BareJID, target: BareJID, affiliation: RoomAffiliation)] = []
    var afterJoin: ((BareJID) -> Void)?
    let fetches = HeldCalls()
}

extension FakePort {
    func planningRoomService() async throws -> BareJID {
        planning.serviceLookups += 1
        try planning.serviceResult.get()
        return planning.service
    }

    func createPlanningRoom(named name: String) async throws -> BareJID {
        planning.createdNames.append(name)
        let room = planning.roomToCreate
        planning.bookmarks.append(PlanningBookmark(room: room, name: name, mode: .onMention))
        return room
    }

    func fetchPlanningItems(in room: BareJID) async throws -> [PlanningItem] {
        planning.itemFetches += 1
        let items = planning.items[room] ?? []
        await planning.fetches.wait()
        try planning.fetchResult.get()
        if let error = planning.readErrors[room] { throw error }
        return items
    }

    func publishPlanningItem(_ item: PlanningItem, in room: BareJID) async throws -> PlanningItem {
        planning.published.append((room, item))
        try planning.publishResult.get()
        var saved = item
        saved.author = item.author ?? me.jid
        planning.items[room, default: []].removeAll { $0.id == item.id }
        planning.items[room, default: []].append(saved)
        return saved
    }

    func retractPlanningItem(_ id: String, from room: BareJID) async throws {
        planning.items[room]?.removeAll { $0.id == id }
    }

    func linkPlanningRoom(_ room: BareJID, to event: CommunityEvent) async throws -> CommunityEvent {
        planning.linkedEvents.append((room, event))
        try calendar.publishResult.get()
        return CommunityEvent(
            id: event.id, uid: event.uid, title: event.title, details: event.details, location: event.location,
            organizer: event.organizer, workspaceRoom: room, start: event.start, end: event.end,
            attendees: event.attendees, recurrence: event.recurrence, cancelled: event.cancelled, changed: event.changed
        )
    }

    func fetchPlanningBookmarks() async throws -> [PlanningBookmark] { planning.bookmarks }

    func savePlanningBookmark(
        for room: BareJID, name: String?, mode: NotifyMode, showsMessagesInPush: Bool
    ) async throws -> PlanningBookmark {
        let previous = planning.bookmarks.first { $0.room == room }
        let bookmark = PlanningBookmark(
            room: room, name: previous?.name ?? name, mode: mode, showsMessagesInPush: showsMessagesInPush
        )
        planning.bookmarkWrites.append(bookmark)
        planning.bookmarks.removeAll { $0.room == room }
        planning.bookmarks.append(bookmark)
        return bookmark
    }

    func inviteToRoom(_ invitee: BareJID, in room: BareJID, reason _: String?) async throws {
        planning.inviteRequests.append((room, invitee))
        try planning.inviteResult.get()
    }
}
