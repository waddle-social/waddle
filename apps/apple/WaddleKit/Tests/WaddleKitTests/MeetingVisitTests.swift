import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

/// A meeting link followed on an account, from a cold start to the state
/// the screen shows.
@MainActor
struct MeetingVisitTests {
    private let port = FakePort()
    private let session: SessionCoordinator
    private let now = Date(timeIntervalSince1970: 1_800_000_000)

    init() {
        session = SessionCoordinator(account: me, port: port)
    }

    @Test func aColdStartWaitsForTheConnectionThenReadsTheCalendar() async {
        let event = meeting(at: now)
        port.calendar.list = .success([event])
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        try? await Task.sleep(for: .milliseconds(100))
        #expect(visit.state == .loading)
        #expect(port.calendar.fetchRequests == 0)

        session.status.connection = .online

        await eventually { visit.state != .loading }
        #expect(visit.state == .open(event, occurrence(of: event), hasStarted: true))
        #expect(port.calendar.fetchRequests == 1)
    }

    @Test func aMeetingNotOnTheCalendarIsNotFoundOnlyOnceTheCalendarHasBeenRead() async {
        session.status.connection = .online
        port.calendar.held = ["fetchEvents"]
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { port.calendar.fetchRequests == 1 }
        #expect(visit.state == .loading)

        port.calendar.held = []
        port.calendar.release()

        await eventually { visit.state != .loading }
        #expect(visit.state == .notFound)
    }

    /// Whatever the calendar says, there is nothing to join in a closed room.
    @Test func anArchivedRoomIsSaidAndItsCallNotJoined() async {
        session.status.connection = .online
        let event = meeting(at: now)
        let room = event.workspaceRoom!
        port.calendar.list = .success([event])
        port.roomServiceResult = .success(BareJID(localpart: nil, domain: room.domain)!)
        port.archivedRooms = [room]
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { visit.state == .archived(event) }
        #expect(visit.state == .archived(event))
        await visit.enter(.joiningCall) { _ in Issue.record("An archived room has no call") }
        #expect(port.joined.isEmpty)
    }

    /// Until the room has answered, the calendar's word stands.
    @Test func aFailedReadOfTheRoomIsTriedOnceMoreAtOnce() async {
        session.status.connection = .online
        let event = meeting(at: now)
        let room = event.workspaceRoom!
        port.calendar.list = .success([event])
        port.roomServiceResult = .success(BareJID(localpart: nil, domain: room.domain)!)
        port.archivedRooms = [room]
        port.failingArchivedReads = 1
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { port.archivedRequests.count == 1 }
        #expect(visit.state.isOpen)
        await eventually { visit.state == .archived(event) }
        #expect(visit.state == .archived(event))
        #expect(port.archivedRequests == [room, room])
    }

    /// An event can name any room: another server's is not asked.
    @Test func aRoomOnAnotherServerIsNotAskedWhetherItIsArchived() async {
        session.status.connection = .online
        let event = meeting(at: now)
        port.calendar.list = .success([event])
        port.roomServiceResult = .success(BareJID(localpart: nil, domain: "rooms.elsewhere.test")!)
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { visit.state.isOpen }
        try? await Task.sleep(for: .milliseconds(50))
        #expect(port.archivedRequests.isEmpty)
    }

    /// The calendar on screen may be older than the link.
    @Test func aLinkThatNamesNoEventIsNotFoundAtOnce() {
        let visit = MeetingVisit(MeetingLink(eventID: nil), in: session, timeZone: .gmt) { [now] in now }
        #expect(visit.state == .notFound)
        #expect(port.calendar.fetchRequests == 0)
    }

    @Test func aMeetingMissingFromACalendarReadEarlierIsLookedUpAgain() async {
        session.status.connection = .online
        await session.refreshEvents(at: now - 5)
        let event = meeting(at: now)
        port.calendar.list = .success([event])
        let visit = visit()
        #expect(visit.state == .loading)
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { visit.state != .loading }
        #expect(visit.state == .open(event, occurrence(of: event), hasStarted: true))
    }

    @Test func aMeetingAlreadyOnTheCalendarShowsAtOnce() {
        let event = meeting(at: now)
        session.events.save(event)
        #expect(visit().state == .open(event, occurrence(of: event), hasStarted: true))
    }

    @Test func aCalendarThatCannotBeReadIsNotAMissingMeeting() async {
        session.status.connection = .online
        port.calendar.list = .failure(.timeout)
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { visit.state != .loading }
        #expect(visit.state == .unavailable)

        let event = meeting(at: now)
        port.calendar.list = .success([event])
        visit.retry()

        await eventually { visit.state != .unavailable && visit.state != .loading }
        #expect(visit.state == .open(event, occurrence(of: event), hasStarted: true))
    }

    @Test func aReconnectReadsACalendarThatFailedAgain() async {
        session.status.connection = .online
        port.calendar.list = .failure(.timeout)
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { visit.state == .unavailable }
        // Long enough for it to have settled on the failure.
        try? await Task.sleep(for: .milliseconds(600))
        #expect(port.calendar.fetchRequests == 1)
        port.calendar.list = .success([meeting(at: now)])
        session.connectionEpoch += 1
        await eventually { visit.state != .unavailable }
        #expect(visit.state != .unavailable)
        #expect(port.calendar.fetchRequests == 2)
    }

    @Test func aWaitForTheConnectionIsGivenUpAfterTwentySeconds() async {
        var clock = now
        let visit = MeetingVisit(link, in: session, timeZone: .gmt) { clock }
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        clock = now + 19.9
        try? await Task.sleep(for: .milliseconds(600))
        #expect(visit.state == .loading)
        clock = now + 20
        await eventually { visit.state != .loading }
        #expect(visit.state == .unavailable)
        visit.retry()
        #expect(visit.state == .loading)
    }

    /// On the real clock: the meeting opens a moment from now.
    @Test func itMovesOnByItselfAsTimePasses() async {
        let start = Date() + 15 * 60 + 0.5
        let event = meeting(at: start)
        session.events.save(event)
        let visit = MeetingVisit(link, in: session, timeZone: .gmt)
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        #expect(visit.state == .upcoming(event, occurrence(of: event)))
        await eventually { visit.state != .upcoming(event, occurrence(of: event)) }
        #expect(visit.state == .open(event, occurrence(of: event), hasStarted: false))
    }

    @Test func aMeetingCancelledWhileOnScreenIsNoLongerFound() async {
        session.status.connection = .online
        port.calendar.list = .success([meeting(at: now)])
        let visit = visit()
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        await eventually { visit.state != .loading }
        session.events.remove(link.eventID!)
        #expect(visit.state == .notFound)
    }

    private let link = MeetingLink(eventID: "m")

    private func visit() -> MeetingVisit {
        MeetingVisit(link, in: session, timeZone: .gmt) { [now] in now }
    }

    private func meeting(at start: Date) -> CommunityEvent {
        CommunityEvent(
            id: "m", uid: "m", title: "Planning", workspaceRoom: room, start: .instant(start), end: .instant(start + 1_800))
    }

    private func occurrence(of event: CommunityEvent) -> EventOccurrence {
        EventOccurrence(eventID: event.id, recurrenceStart: nil, start: event.start!, end: event.end, title: event.title)
    }
}
