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
        #expect(throws: PortError.rejected) { try session.exportPlanningCalendar(room) }
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func reopeningDoesNotExposeThePreviousOverviewWhileCheckingAccess() async throws {
        let (session, port) = online()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, title: "Private plans")]
        try await session.openPlanning(room)
        port.planning.fetches.isHolding = true
        let open = Task { try await session.openPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .loading))
        #expect(throws: PortError.rejected) { try session.exportPlanningCalendar(room) }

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
