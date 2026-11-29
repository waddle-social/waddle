import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct PlanningCreationTests {
    private let room = BareJID(parsing: "event-a@muc.waddle.test")!
    private let otherRoom = BareJID(parsing: "event-b@muc.waddle.test")!

    @Test func oversizedOverviewIsRejectedBeforeCreatingARoom() async throws {
        let (session, port) = await online(with: [
            CommunityEvent(id: "description", uid: "description", title: "Weekend",
                details: String(repeating: "é", count: 8_193)),
            CommunityEvent(id: "location", uid: "location", title: "Weekend",
                location: String(repeating: "é", count: 1_025)),
        ])

        await #expect(throws: PortError.invalidRequest) {
            try await session.createPlanningSpace(named: String(repeating: "🎉", count: 150))
        }
        for id in ["description", "location"] {
            await #expect(throws: PortError.invalidRequest) { try await session.createPlanningSpace(for: id) }
        }

        #expect(port.planning.createdNames.isEmpty)
        #expect(port.planning.bookmarks.isEmpty)
        #expect(port.planning.published.isEmpty)
    }

    @Test func linkingUsesTheFreshMasterAfterAConcurrentCalendarEdit() async throws {
        let original = CommunityEvent(
            id: "weekend", uid: "weekend", title: "Original",
            start: .instant(Date(timeIntervalSince1970: 0)), recurrence: EventRecurrence(frequency: .weekly)
        )
        let moved = CalendarMoment.instant(Date(timeIntervalSince1970: 86_400))
        let changed = CommunityEvent(
            id: original.id, uid: original.uid, title: "Moved weekend", start: moved, recurrence: original.recurrence,
            cancelled: [.instant(Date(timeIntervalSince1970: 691_200))],
            changed: [EventOccurrenceChange(recurrenceStart: .instant(Date(timeIntervalSince1970: 1_296_000)),
                location: "New venue")]
        )
        let (session, port) = await online(with: [original])
        scriptOwnerJoin(session, port) { $0.calendar.list = .success([changed]) }

        _ = try await session.createPlanningSpace(for: original.id)

        #expect(port.planning.linkedEvents.first?.event == changed)
        #expect(session.events.event(original.id)?.changed == changed.changed)
        #expect(session.events.event(original.id)?.cancelled == changed.cancelled)
    }

    @Test func anExistingServerLinkPreventsRoomCreation() async throws {
        let initial = CommunityEvent(id: "weekend", uid: "weekend", title: "Weekend")
        let linked = CommunityEvent(id: initial.id, uid: initial.uid, title: initial.title, workspaceRoom: otherRoom)
        let (session, port) = await online(with: [initial])
        port.calendar.list = .success([linked])
        scriptOwnerJoin(session, port)

        #expect(try await session.createPlanningSpace(for: initial.id) == otherRoom)
        #expect(port.planning.createdNames.isEmpty)
        #expect(port.planning.linkedEvents.isEmpty)
        #expect(session.events.event(initial.id)?.workspaceRoom == otherRoom)
    }

    @Test func anExistingLinkIsRecheckedForNonOwners() async throws {
        let initial = CommunityEvent(id: "weekend", uid: "weekend", title: "Weekend", workspaceRoom: room)
        let linked = CommunityEvent(id: initial.id, uid: initial.uid, title: initial.title, workspaceRoom: otherRoom)
        let (session, port) = await online(with: [initial])
        port.calendar.isOwner = false
        await session.refreshEvents()
        port.calendar.list = .success([linked])

        #expect(try await session.createPlanningSpace(for: initial.id) == otherRoom)
        #expect(port.planning.createdNames.isEmpty)
        #expect(port.planning.linkedEvents.isEmpty)
    }

    @Test func aRelaunchReusesALinkThatSucceededAfterTheClientTimedOut() async throws {
        let initial = CommunityEvent(id: "weekend", uid: "weekend", title: "Weekend")
        let linked = CommunityEvent(id: initial.id, uid: initial.uid, title: initial.title, workspaceRoom: room)
        let (first, port) = await online(with: [initial])
        scriptOwnerJoin(first, port)
        port.calendar.publishResult = .failure(.timeout)
        await #expect(throws: PortError.timeout) { try await first.createPlanningSpace(for: initial.id) }
        await first.stop()

        let restarted = SessionCoordinator(account: me, port: port)
        restarted.status.connection = .online
        await restarted.refreshEvents()
        port.calendar.list = .success([linked])
        port.calendar.publishResult = .success(())
        scriptOwnerJoin(restarted, port)

        #expect(try await restarted.createPlanningSpace(for: initial.id) == room)
        #expect(port.planning.createdNames == [initial.title])
        #expect(port.planning.linkedEvents.count == 1)
    }

    @Test func aLinkThatAppearsDuringCreationIsNeverOverwritten() async throws {
        let initial = CommunityEvent(id: "weekend", uid: "weekend", title: "Weekend")
        let linked = CommunityEvent(id: initial.id, uid: initial.uid, title: initial.title, workspaceRoom: otherRoom)
        let (session, port) = await online(with: [initial])
        scriptOwnerJoin(session, port) { $0.calendar.list = .success([linked]) }

        #expect(try await session.createPlanningSpace(for: initial.id) == otherRoom)
        #expect(port.planning.linkedEvents.isEmpty)
        #expect(session.events.event(initial.id)?.workspaceRoom == otherRoom)
    }

    @Test func calendarReadFailurePreventsRoomCreation() async throws {
        let event = CommunityEvent(id: "weekend", uid: "weekend", title: "Weekend")
        let (session, port) = await online(with: [event])
        port.calendar.list = .failure(.timeout)
        scriptOwnerJoin(session, port)

        await #expect(throws: PortError.timeout) { try await session.createPlanningSpace(for: event.id) }
        #expect(port.planning.createdNames.isEmpty)
        #expect(port.planning.linkedEvents.isEmpty)
    }

    private func online(with events: [CommunityEvent]) async -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        port.planning.roomToCreate = room
        port.calendar.isOwner = true
        port.calendar.list = .success(events)
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        await session.refreshEvents()
        return (session, port)
    }

    private func scriptOwnerJoin(
        _ session: SessionCoordinator, _ port: FakePort, onJoin: @escaping (FakePort) -> Void = { _ in }
    ) {
        port.planning.afterJoin = { [weak session, weak port] room in
            if let port { onJoin(port) }
            guard let session else { return }
            session.handle(.presence(WirePresence(
                from: room.with(resource: session.account.nick)!, kind: .available,
                occupant: .init(affiliation: .owner, role: .moderator, realJID: nil, statusCodes: [110])
            )))
        }
    }
}
