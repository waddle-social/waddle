import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct PlanningAccessTests {
    private let room = BareJID(parsing: "event-hidden@muc.waddle.test")!

    @Test func hiddenOverviewCanBeReadWithoutRoomPresenceOrBookmark() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]

        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.event?.title == "Private plans")
        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(session.planning.workspaces[room]?.canOrganise == false)
        #expect(port.joined.isEmpty)
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func foreignWorkspaceDoesNotSendAPlanningRead() async {
        let (session, port) = online()
        let foreign = BareJID(parsing: "event-hidden@muc.somewhere.test")!

        await #expect(throws: PortError.invalidRequest) { try await session.openPlanning(foreign) }
        #expect(port.planning.itemFetches == 0)
        #expect(port.joined.isEmpty)
    }

    @Test func anAuthorizedEmptyOverviewIsReady() async throws {
        let (session, port) = online()

        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(port.joined.isEmpty)
    }

    @Test func aDeniedRefreshClearsThePrivateOverview() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.refreshPlanning(room) }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
        await #expect(throws: PortError.rejected) { try await session.exportPlanningCalendar(room) }
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func exportRechecksAccessBeforeReturningPrivateDetails() async throws {
        let (session, port) = online()
        port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Private plans", startsAt: Date(timeIntervalSince1970: 3_600))
        ]
        try await session.openPlanning(room)
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.exportPlanningCalendar(room) }
        #expect(session.planning.workspaces[room]?.phase == .failed)
    }

    @Test func aRosterTimeoutLeavesOrganiserRightsUnknownUntilRevalidated() async throws {
        let (session, port) = online()
        let organiser = RoomMember(jid: me.jid, nick: nil, affiliation: .owner)
        port.roomMembers[room] = [organiser]
        try await session.openPlanning(room)

        port.planning.rosterError = .timeout
        try await session.refreshPlanning(room)

        let workspace = try #require(session.planning.workspaces[room])
        #expect(workspace.canAccess)
        #expect(workspace.affiliation == nil)
        #expect(workspace.members == [organiser])
        #expect(!workspace.canOrganise)
        await #expect(throws: PortError.rejected) { try await session.savePlanningStatus(.confirmed, in: room) }
        #expect(port.planning.published.isEmpty)

        port.planning.rosterError = nil
        port.planning.hasOrganiserTiers = false
        port.roomMembers[room] = []
        try await session.refreshPlanning(room)
        #expect(session.planning.workspaces[room]?.affiliation == nil)

        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .member)]
        try await session.refreshPlanning(room)

        #expect(session.planning.workspaces[room]?.affiliation == .member)
        #expect(session.planning.workspaces[room]?.canOrganise == false)
    }

    @Test func supersedingAnotherWindowsOpenIsNotAnAccessDenial() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Stale plans")]
        port.planning.fetches.isHolding = true
        let first = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }

        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Fresh plans")]
        port.planning.fetches.isHolding = false
        let second = await Task { try await session.openPlanning(room) }.result
        port.planning.fetches.release()
        try second.get()

        await #expect(throws: CancellationError.self) { try await first.value }
        #expect(session.planning.workspaces[room]?.event?.title == "Fresh plans")
    }

    @Test func closingTheSecondWindowDoesNotLeaveTheFirstLoading() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        port.planning.fetches.isHolding = true
        let first = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        let second = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 2 }

        second.cancel()
        port.planning.fetches.release()
        _ = await first.result
        _ = await second.result

        #expect(session.planning.workspaces[room]?.event?.title == "Private plans")
    }

    @Test func aSecondWindowCanOpenWhileAnOrganiserSaves() async throws {
        let (session, port) = online()
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .owner)]
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.publishes.isHolding = true
        let save = Task { try await session.savePlanningStatus(.confirmed, in: room) }
        await eventually { port.planning.publishes.count == 1 }

        let (started, signal) = AsyncStream<Void>.makeStream()
        let second = Task {
            signal.yield(())
            signal.finish()
            try await session.openPlanning(room)
        }
        for await _ in started { break }
        port.planning.publishes.release()

        try await save.value
        try await second.value
        #expect(session.planning.workspaces[room]?.event?.status == .confirmed)
    }

    @Test func exportIncludesDatedItineraryEvenAfterTheOverviewIsRetracted() async throws {
        let (session, port) = online()
        let attendee = RoomMember(jid: me.jid, nick: nil, affiliation: .member)
        port.roomMembers[room] = [attendee]
        port.planning.items[room] = [
            PlanningItem(id: "walk", kind: .itinerary, title: "Night walk", startsAt: Date(timeIntervalSince1970: 3_600))
        ]
        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(session.planning.workspaces[room]?.members == [attendee])
        let text = try await session.exportPlanningCalendar(room)
        #expect(text.contains("DTSTART:19700101T010000Z\r\nSUMMARY:Night walk\r\n"))
    }

    @Test func reopeningDoesNotExposeThePreviousOverviewWhileCheckingAccess() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.fetches.isHolding = true
        let open = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .loading))
        await #expect(throws: PortError.rejected) { try await session.exportPlanningCalendar(room) }

        port.planning.fetchResult = .failure(.rejected)
        port.planning.fetches.release()

        await #expect(throws: PortError.rejected) { try await open.value }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
    }

    @Test func aLateReadCannotRestoreTheOverviewAfterDisconnect() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)

        port.planning.fetches.isHolding = true
        let refresh = Task { try await session.refreshPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        session.handle(.disconnected)
        #expect(session.planning.workspaces.isEmpty)
        port.planning.fetches.release()

        await #expect(throws: PortError.notConnected) { try await refresh.value }
        #expect(session.planning.workspaces.isEmpty)
        await session.stop()
    }

    @Test func aTransientReadFailureCanBeRetriedWithoutChangingRoomState() async throws {
        let (session, port) = online()
        port.planning.fetchResult = .failure(.timeout)

        await #expect(throws: PortError.timeout) { try await session.openPlanning(room) }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))

        port.planning.fetchResult = .success(())
        try await session.openPlanning(room)

        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(port.joined.isEmpty)
        #expect(port.membershipWrites.isEmpty)
        #expect(port.notifySettingsWrites.isEmpty)
    }

    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let coordinator = SessionCoordinator(account: me, port: port)
        coordinator.status.connection = .online
        return (coordinator, port)
    }
}

extension PlanningAccessTests {
    @Test func explicitlyLinkedRoomDoesNotNeedAnEventPrefix() async throws {
        let (session, port) = online()
        let linked = BareJID(parsing: "summer@muc.waddle.test")!
        port.planning.items[linked] = [PlanningItem(id: "event", kind: .event, title: "Summer plans")]

        try await session.openPlanning(linked)

        #expect(port.planning.itemFetches == 1)
        #expect(session.planning.workspaces[linked]?.event?.title == "Summer plans")
        #expect(session.planning.workspaces[linked]?.canAccess == true)
    }

    @Test func serviceAddressAloneDoesNotSendAPlanningRead() async {
        let (session, port) = online()
        let service = BareJID(parsing: "muc.waddle.test")!

        await #expect(throws: PortError.invalidRequest) { try await session.openPlanning(service) }
        #expect(port.planning.itemFetches == 0)
    }
}
