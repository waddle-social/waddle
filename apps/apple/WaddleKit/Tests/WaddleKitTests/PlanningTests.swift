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

        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.location = "New venue"
        try await session.savePlanningOverview(draft, in: room)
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

    @Test func anOrganiserCanSaveTheFirstOverview() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room] = []
        try await session.refreshPlanning(room)

        var draft = try await session.beginPlanningOverviewDraft(in: room, adding: true)
        draft.event.location = "A new venue"
        try await session.savePlanningOverview(draft, in: room)

        #expect(port.planning.published.last?.item.id == "event")
        #expect(session.planning.workspaces[room]?.event?.location == "A new venue")
    }

    @Test(arguments: [PlanningKind.event, .itinerary])
    func creatingAnOverviewDoesNotReplaceAnOccupiedEventID(kind: PlanningKind) async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room] = []
        try await session.refreshPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room, adding: true)
        draft.event.title = "My event"
        port.planning.items[room] = [PlanningItem(id: "event", kind: kind, title: "Other organiser's item")]

        await #expect(throws: PortError.rejected) { try await session.savePlanningOverview(draft, in: room) }
        #expect(port.planning.published.isEmpty)
        #expect(session.planning.workspaces[room]?.canAddOverview == false)
    }

    @Test func aMemberCannotStartAnOverview() async throws {
        let (session, port) = try await opened(as: .member)
        port.planning.items[room] = []
        try await session.refreshPlanning(room)

        #expect(session.planning.workspaces[room]?.canAddOverview == false)
        await #expect(throws: PortError.rejected) { try await session.beginPlanningOverviewDraft(in: room, adding: true) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func exportWhileAnotherWindowSavesOffersARetry() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room]?[0].startsAt = Date(timeIntervalSince1970: 3_600)
        port.planning.publishes.isHolding = true
        let save = Task { try await session.savePlanningStatus(.confirmed, in: room) }
        await eventually { port.planning.publishes.count == 1 }

        do {
            try await session.exportPlanningCalendar(room) { { _ in Issue.record("Export wrote during a save") } }
            Issue.record("Export unexpectedly ran during a save")
        } catch {
            let message = ActionErrorCopy.message(
                for: error, fallback: "Add a date to the event or an itinerary entry before exporting."
            )
            #expect(message == "Another action is in progress. Try again.")
        }
        port.planning.publishes.release()
        try await save.value
    }

    @Test func editingTheTitlePreservesAnotherOrganisersVenueChange() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room]?[0].location = "Hall A"
        try await session.refreshPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.title = "Summer plans"
        port.planning.items[room]?[0].location = "Hall B"

        try await session.savePlanningOverview(draft, in: room)

        let saved = try #require(port.planning.published.last?.item)
        #expect(saved.title == "Summer plans")
        #expect(saved.location == "Hall B")
    }

    @Test func editingTheSameFieldUsesTheOrganisersDraft() async throws {
        let (session, port) = try await opened(as: .owner)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.title = "Local title"
        port.planning.items[room]?[0].title = "Remote title"

        try await session.savePlanningOverview(draft, in: room)

        #expect(port.planning.published.last?.item.title == "Local title")
    }

    @Test func editingTheTitleKeepsAnUnspecifiedTimeZone() async throws {
        let (session, port) = try await opened(as: .owner)
        let start = Date(timeIntervalSince1970: 36_000)
        port.planning.items[room]?[0].startsAt = start
        try await session.refreshPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.title = "Summer plans"
        #expect(draft.datePickerTimeZone == .gmt)

        try await session.savePlanningOverview(draft, in: room)

        let saved = try #require(port.planning.published.last?.item)
        #expect(saved.timezone == nil)
        #expect(saved.startsAt == start)
    }

    @Test func changingTheTimeZoneKeepsTheWallClockTime() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room]?[0].startsAt = Date(timeIntervalSince1970: 36_000)
        try await session.refreshPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.timezone = "America/New_York"

        try await session.savePlanningOverview(draft, in: room)

        let saved = try #require(port.planning.published.last?.item)
        #expect(saved.timezone == "America/New_York")
        #expect(saved.startsAt == Date(timeIntervalSince1970: 54_000))
    }

    @Test func changingOnlyTheTimeZoneKeepsTheLatestSchedule() async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room]?[0].timezone = "UTC"
        port.planning.items[room]?[0].startsAt = try Date("2027-01-10T10:00:00Z", strategy: .iso8601)
        port.planning.items[room]?[0].endsAt = try Date("2027-01-10T11:00:00Z", strategy: .iso8601)
        try await session.refreshPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.timezone = "America/New_York"

        port.planning.items[room]?[0].startsAt = try Date("2027-01-11T10:00:00Z", strategy: .iso8601)
        port.planning.items[room]?[0].endsAt = try Date("2027-01-11T11:00:00Z", strategy: .iso8601)
        try await session.savePlanningOverview(draft, in: room)

        let saved = try #require(port.planning.published.last?.item)
        #expect(saved.timezone == "America/New_York")
        let expectedStart = try Date("2027-01-11T15:00:00Z", strategy: .iso8601)
        let expectedEnd = try Date("2027-01-11T16:00:00Z", strategy: .iso8601)
        #expect(saved.startsAt == expectedStart)
        #expect(saved.endsAt == expectedEnd)
    }

    @Test(arguments: ["2024-03-10T02:30:00Z", "2024-11-03T01:30:00Z"])
    func changingTheTimeZoneRejectsSkippedOrRepeatedWallClockTimes(wallClock: String) async throws {
        let (session, port) = try await opened(as: .owner)
        port.planning.items[room]?[0].startsAt = try Date(wallClock, strategy: .iso8601)
        try await session.refreshPlanning(room)
        var draft = try await session.beginPlanningOverviewDraft(in: room)
        draft.event.timezone = "America/New_York"

        await #expect(throws: PortError.invalidRequest) { try await session.savePlanningOverview(draft, in: room) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func aMemberCannotEditAnOverviewTheyAuthored() async throws {
        let (session, port) = try await opened(as: .member)

        await #expect(throws: PortError.rejected) { try await session.savePlanningStatus(.confirmed, in: room) }
        #expect(port.planning.published.isEmpty)
    }

    @Test func aFormerMembersAttendanceDoesNotMakeThemAMember() async throws {
        let (session, port) = try await opened(as: .owner)
        let formerMember = BareJID(parsing: "former@waddle.test")!
        port.planning.items[room]?.append(PlanningItem(
            id: "attendance:\(formerMember)", kind: .attendance, author: formerMember,
            title: "Former member", attendance: .going
        ))
        try await session.refreshPlanning(room)

        let workspace = try #require(session.planning.workspaces[room])
        #expect(workspace.members.map(\.jid) == [me.jid])
        #expect(workspace.peopleSectionTitle == "People")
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

    @Test func aMemberCanChangeAttendanceAfterEventDetailsAreRetracted() async throws {
        let (session, port) = try await opened(as: .member)
        try await session.replyToPlanning(.going, in: room)
        port.planning.items[room]?.removeAll { $0.id == "event" }
        try await session.refreshPlanning(room)
        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(session.planning.workspaces[room]?.attendance.first?.attendance == .going)

        try await session.replyToPlanning(.declined, in: room)

        #expect(session.planning.workspaces[room]?.event == nil)
        #expect(session.planning.workspaces[room]?.attendance.map(\.attendance) == [.declined])
        #expect(port.planning.published.last?.item.attendance == .declined)

        port.planning.fetchResult = .failure(.rejected)
        await #expect(throws: PortError.rejected) { try await session.replyToPlanning(.interested, in: room) }
        #expect(port.planning.published.count == 2)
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

    @Test func exportWritesTheFreshItineraryAndRejectsUndatedWorkspaces() async throws {
        let (session, port) = try await opened(as: .member)
        await #expect(throws: PlanningCalendar.ExportError.noScheduledItems) {
            try await session.exportPlanningCalendar(room) { { _ in Issue.record("Export wrote an undated calendar") } }
        }
        #expect(ActionErrorCopy.message(for: PlanningCalendar.ExportError.noScheduledItems, fallback: "Retry")
                == "Add a date to the event or an itinerary entry before exporting.")
        port.planning.items[room]?.append(
            PlanningItem(id: "walk", kind: .itinerary, title: "Earlier walk", startsAt: Date(timeIntervalSince1970: 0))
        )
        try await session.refreshPlanning(room)
        let readsBeforePicking = port.planning.itemFetches
        var saved: String?

        try await session.exportPlanningCalendar(room) {
            #expect(port.planning.itemFetches == readsBeforePicking)
            port.planning.items[room]?[1].title = "Night walk"
            port.planning.items[room]?[1].startsAt = Date(timeIntervalSince1970: 3_600)
            return { saved = $0 }
        }

        let text = try #require(saved)
        #expect(text.contains("DTSTART:19700101T010000Z\r\nSUMMARY:Night walk\r\n"))
        #expect(!text.contains("SUMMARY:Earlier walk"))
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
