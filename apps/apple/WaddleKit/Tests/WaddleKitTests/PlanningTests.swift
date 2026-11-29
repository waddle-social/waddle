import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct PlanningTests {
    private let room = BareJID(parsing: "event-a@muc.waddle.test")!

    @Test(arguments: [RoomAffiliation.owner, .admin])
    func organisersCanEditTheOverviewWithoutJoining(affiliation: RoomAffiliation) async throws {
        let (session, port) = try await opened(as: affiliation)
        #expect(session.planning.workspaces[room]?.canOrganise == true)

        var event = try #require(session.planning.workspaces[room]?.event)
        event.location = "New venue"
        try await session.savePlanningOverview(event, in: room)
        try await session.savePlanningStatus(.confirmed, in: room)

        let saved = try #require(session.planning.workspaces[room]?.event)
        #expect(saved.status == .confirmed)
        #expect(saved.location == "New venue")
        #expect(port.joined.isEmpty)
        #expect(port.membershipWrites.isEmpty)
        #expect(port.notifySettingsWrites.isEmpty)
    }

    @Test func theLatestOverviewIsUsedWhenSavingStatus() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room]?[0].location = "Venue changed on another device"

        try await session.savePlanningStatus(.confirmed, in: room)

        let saved = try #require(port.planning.published.last?.item)
        #expect(saved.location == "Venue changed on another device")
    }

    @Test func aMemberCannotEditAnOverviewTheyAuthored() async throws {
        let (session, port) = try await opened(as: .member)

        await #expect(throws: PortError.rejected) { try await session.savePlanningStatus(.confirmed, in: room) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func losingOrganiserRightsPreventsAnEditWhileTheOverviewIsOpen() async throws {
        let (session, port) = try await opened(as: .owner)
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: .member)]

        await #expect(throws: PortError.rejected) { try await session.savePlanningStatus(.confirmed, in: room) }
        #expect(port.planning.published.isEmpty)
        #expect(session.planning.workspaces[room]?.canAccess == true)
        #expect(session.planning.workspaces[room]?.canOrganise == false)
    }

    @Test func losingReadAccessClearsTheOverviewBeforeAnEdit() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.fetchResult = .failure(.rejected)

        await #expect(throws: PortError.rejected) { try await session.savePlanningStatus(.confirmed, in: room) }
        #expect(port.planning.published.isEmpty)
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
    }

    @Test func aDeniedPublishRechecksReadAccess() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.publishes.isHolding = true
        let save = Task { try await session.savePlanningStatus(.confirmed, in: room) }
        await eventually { port.planning.publishes.count == 1 }
        port.planning.publishResult = .failure(.rejected)
        port.planning.fetchResult = .failure(.rejected)
        port.planning.publishes.release()

        await #expect(throws: PortError.rejected) { try await save.value }
        #expect(session.planning.workspaces[room] == PlanningWorkspace(phase: .failed))
    }

    @Test func anEmptyOverviewCannotAcceptAttendance() async throws {
        let (session, port) = try await opened(as: .member)
        port.planning.items[room] = []

        await #expect(throws: PortError.rejected) { try await session.replyToPlanning(.going, in: room) }
        #expect(port.planning.published.isEmpty)
        #expect(session.planning.workspaces[room]?.event == nil)
    }

    @Test func attendanceUsesTheAccountKeyAndLeavesThePublicCalendarAlone() async throws {
        let (session, port) = try await opened(as: .member)
        try await session.replyToPlanning(.going, in: room)
        try await session.replyToPlanning(.interested, in: room)

        let item = try #require(session.planning.workspaces[room]?.attendance.first)
        #expect(item.id == "attendance:\(me.jid)")
        #expect(item.attendance == .interested)
        #expect(session.planning.workspaces[room]?.attendance.count == 1)
        #expect(port.calendar.replies.isEmpty)
        #expect(port.joined.isEmpty)
        #expect(port.membershipWrites.isEmpty)
    }

    @Test func exportIncludesDatedItineraryAndRejectsUndatedWorkspaces() async throws {
        let (session, port) = try await opened(as: .member)
        #expect(throws: PlanningCalendar.ExportError.noScheduledItems) { try session.exportPlanningCalendar(room) }
        port.planning.items[room]?.append(
            PlanningItem(id: "walk", kind: .itinerary, title: "Night walk", startsAt: Date(timeIntervalSince1970: 3_600))
        )

        try await session.refreshPlanning(room)

        let text = try session.exportPlanningCalendar(room)
        #expect(text.contains("DTSTART:19700101T010000Z\r\nSUMMARY:Night walk\r\n"))
        #expect(!text.contains("SUMMARY:Private plans"))
    }

    @Test func aSupersededPollCannotOverwriteAnAttendanceReply() async throws {
        let (session, port) = try await opened(as: .member)
        port.planning.fetches.isHolding = true
        let refresh = Task { try await session.refreshPlanning(room) }
        await eventually { port.planning.fetches.count == 1 }

        port.planning.fetches.isHolding = false
        let reply = await Task { try await session.replyToPlanning(.going, in: room) }.result
        port.planning.fetches.release()
        _ = await refresh.result
        try reply.get()

        #expect(session.planning.workspaces[room]?.attendance.first?.attendance == .going)
    }

    private func opened(as affiliation: RoomAffiliation) async throws -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        port.planning.items[room] = [PlanningItem(id: "event", kind: .event, author: me.jid, title: "Private plans")]
        port.roomMembers[room] = [RoomMember(jid: me.jid, nick: nil, affiliation: affiliation)]
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        try await session.openPlanning(room)
        return (session, port)
    }
}
