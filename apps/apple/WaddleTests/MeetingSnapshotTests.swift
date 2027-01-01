#if os(macOS)
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

/// Night and Daylight goldens for the sheet a meeting link opens, one per
/// state. It has no design frame; it is drawn from the styleguide's
/// components, in the words of the web's page. Shown in Oslo, in British
/// English, on Wednesday 3 March 2027. Mac only: no iPhone goldens are
/// recorded yet.
///
/// After an intended visual change, delete the affected goldens under
/// `__Snapshots__/MeetingSnapshotTests` and run the tests once to record
/// new ones (that run fails), then commit them.
@MainActor
final class MeetingSnapshotTests: XCTestCase {
    private static let sheet = CGSize(width: 440, height: 480)

    func testAMeetingLaterToday() async throws {
        try await assertMeeting(at: "2027-03-03T13:15:00+01:00")
    }

    func testAMeetingThatCanBeJoinedBeforeItStarts() async throws {
        try await assertMeeting(at: "2027-03-03T13:50:00+01:00")
    }

    func testAMeetingUnderway() async throws {
        try await assertMeeting(at: "2027-03-03T14:20:00+01:00")
    }

    func testAMeetingThatHasEnded() async throws {
        try await assertMeeting(at: "2027-03-03T15:00:00+01:00")
    }

    func testAMeetingWhoseRoomIsArchived() async throws {
        let sample = sample(inRoom: SampleSession.design)
        sample.port.archivedRooms = [SampleSession.design]
        let visit = visit(sample, MeetingLink(eventID: "critique"), at: "2027-03-03T14:20:00+01:00")
        let following = Task { await visit.follow() }
        defer { following.cancel() }
        let open = visit.state
        for _ in 0..<250 where visit.state.isOpen { try await Task.sleep(for: .milliseconds(20)) }
        XCTAssertFalse(visit.state.isOpen)
        XCTAssertEqual(MeetingCopy.announcement(from: open, to: visit.state), "The meeting has ended.")
        try await assertSheet(sample, visit)
    }

    func testAnEventWithoutARoom() async throws {
        try await assertMeeting(hasRoom: false, at: "2027-03-03T13:15:00+01:00")
    }

    func testAMeetingNotOnTheCalendar() async throws {
        let sample = SampleSession()
        sample.seedEvents()
        try await assertSheet(sample, MeetingLink(eventID: "elsewhere"), at: "2027-03-03T13:15:00+01:00", reads: true)
    }

    func testACalendarThatCannotBeRead() async throws {
        let sample = SampleSession()
        sample.port.calendar.list = .failure(.timeout)
        try await assertSheet(sample, MeetingLink(eventID: "critique"), at: "2027-03-03T13:15:00+01:00", reads: true)
    }

    func testARoomTheAccountIsNotInvitedTo() async throws {
        let sample = sample(inRoom: SampleSession.design)
        let visit = visit(sample, MeetingLink(eventID: "critique"), at: "2027-03-03T14:20:00+01:00")
        let entering = Task { await visit.enter(.joiningCall) { _ in XCTFail("The room refused us") } }
        while sample.port.joined.isEmpty { await Task.yield() }
        sample.coordinator.handle(.presence(WirePresence(
            from: SampleSession.design.with(resource: "Ana Lindqvist")!, kind: .error(condition: "registration-required"))))
        await entering.value
        XCTAssertEqual(visit.problem, .notInvited)
        try await assertSheet(sample, visit)
    }

    func testAMeetingInARoomWithoutCalls() async throws {
        let sample = sample(inRoom: SampleSession.design)
        sample.port.groupCallMixers[SampleSession.design] = .some(nil)
        await sample.coordinator.discoverGroupCallService(in: SampleSession.design)
        try await assertSheet(sample, MeetingLink(eventID: "critique"), at: "2027-03-03T14:20:00+01:00")
    }

    func testARoomTheAccountLeft() async throws {
        let sample = sample(inRoom: SampleSession.design)
        let channels = sample.coordinator.directory.channels.filter { $0.roomJID != SampleSession.design }
        sample.coordinator.directory.apply(Topology(
            spaces: [], channels: channels + [Channel(roomJID: SampleSession.design, name: "design", hasLeft: true)]))
        let visit = visit(sample, MeetingLink(eventID: "critique"), at: "2027-03-03T14:20:00+01:00")
        await visit.enter(.joiningCall) { _ in XCTFail("The room was left") }
        XCTAssertEqual(visit.problem, .leftRoom)
        try await assertSheet(sample, visit)
    }

    /// What the server answers about an event's own room to someone who
    /// is not invited, the same as for a room that does not exist.
    func testARoomTheServerDoesNotShow() async throws {
        let room = BareJID(parsing: "meeting-critique@rooms.waddle.test")!
        let sample = sample(inRoom: room)
        sample.port.roomServiceResult = .success(BareJID(localpart: nil, domain: "rooms.waddle.test")!)
        let visit = visit(sample, MeetingLink(eventID: "critique"), at: "2027-03-03T14:20:00+01:00")
        await visit.enter(.joiningCall) { _ in XCTFail("The room is not shown to us") }
        XCTAssertEqual(visit.problem, .notFoundOrNotInvited)
        try await assertSheet(sample, visit)
    }

    private func assertMeeting(
        hasRoom: Bool = true, at clock: String, testName: String = #function
    ) async throws {
        try await assertSheet(sample(inRoom: hasRoom ? SampleSession.design : nil), MeetingLink(eventID: "critique"), at: clock, testName: testName)
    }

    /// `reads`: the calendar is still to be read, as the fake port gives it.
    private func assertSheet(
        _ sample: SampleSession, _ link: MeetingLink, at clock: String, reads: Bool = false, testName: String = #function
    ) async throws {
        let visit = visit(sample, link, at: clock)
        if reads {
            let following = Task { await visit.follow() }
            defer { following.cancel() }
            while visit.state == .loading { try await Task.sleep(for: .milliseconds(20)) }
        }
        try await assertSheet(sample, visit, testName: testName)
    }

    private func assertSheet(_ sample: SampleSession, _ visit: MeetingVisit, testName: String = #function) async throws {
        var calendar = Calendar(identifier: .gregorian)
        calendar.firstWeekday = 2
        let sheet = sample.host(MeetingSheet(visit: visit))
            .environment(\.calendar, calendar)
            .environment(\.timeZone, SampleSession.oslo)
            .environment(\.locale, Locale(identifier: "en_GB"))
        try await assertScreenSnapshot(of: sheet, size: Self.sheet, asSheet: true, testName: testName)
    }

    private func visit(_ sample: SampleSession, _ link: MeetingLink, at clock: String) -> MeetingVisit {
        let now = SampleSession.instant(clock)
        return MeetingVisit(link, in: sample.coordinator, timeZone: SampleSession.oslo) { now }
    }

    private func sample(inRoom room: BareJID?) -> SampleSession {
        let sample = SampleSession()
        let event = CommunityEvent(
            id: "critique", uid: "critique", title: "Design critique",
            details: "Bring one screen you are stuck on. Ten minutes each.", location: "Studio",
            organizer: SampleSession.jo, workspaceRoom: room,
            start: .instant(SampleSession.instant("2027-03-03T14:00:00+01:00")),
            end: .instant(SampleSession.instant("2027-03-03T15:00:00+01:00"))
        )
        sample.port.calendar.list = .success([event])
        sample.coordinator.events.save(event)
        return sample
    }
}
#endif
