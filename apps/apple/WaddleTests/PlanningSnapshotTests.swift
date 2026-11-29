#if os(macOS)
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class PlanningSnapshotTests: XCTestCase {
    private let room = BareJID(parsing: "event-london@muc.waddle.test")!

    func testEventWithPlanningSpace() async throws {
        try await assertEntry(room: room, canManage: false)
    }

    func testEventWithoutPlanningSpaceAsEditor() async throws {
        try await assertEntry(room: nil, canManage: true)
    }

    func testEventWithoutPlanningSpaceAsNonEditor() async throws {
        try await assertEntry(room: nil, canManage: false)
    }

    func testPlanningSpaces() async throws {
        let sample = SampleSession()
        sample.port.planning.bookmarks = [
            PlanningBookmark(room: room, name: "Waddle maintainers · London", mode: .onMention)
        ]
        sample.port.planning.items[room] = [
            PlanningItem(id: "event", kind: .event, title: "Waddle maintainers · London")
        ]
        sample.coordinator.planning.record(
            PlanningInvitation(
                room: BareJID(parsing: "event-offsite@muc.waddle.test")!,
                inviter: JID(parsing: SampleSession.priya.description)!
            ))
        try await assertScreenSnapshot(
            of: pinned(sample.host(PlanningSheet())), size: CGSize(width: 560, height: 700), asSheet: true
        )
    }

    func testOverviewAsOrganiser() async throws {
        try await assertOverview(workspace(as: .owner, status: .proposed))
    }

    func testOverviewAsMember() async throws {
        try await assertOverview(workspace(as: .member, status: .confirmed))
    }

    func testMemberSeesAttendanceAuthorsMissingFromTheirRoster() {
        let sample = SampleSession()
        let member = SampleSession.ana.jid
        let organiser = SampleSession.priya
        let workspace = PlanningWorkspace(
            phase: .ready,
            items: [
                PlanningItem(
                    id: "attendance:\(member)", kind: .attendance, author: member, title: "Ana", attendance: .interested
                ),
                PlanningItem(
                    id: "attendance:\(organiser)", kind: .attendance,
                    author: organiser, title: "Priya", attendance: .going
                ),
            ],
            members: [RoomMember(jid: member, nick: nil, affiliation: .member)],
            affiliation: .member
        )
        assertHuddleSnapshot(
            precision: 0.9995,
            of: pinned(sample.host(PlanningPeople(room: room, workspace: workspace, actions: PlanningActions())))
        )
    }

    func testCancelledOverview() async throws {
        try await assertOverview(workspace(as: .owner, status: .cancelled))
    }

    func testLoadingOverview() async throws {
        try await assertOverview(PlanningWorkspace(phase: .loading), precision: 0.998)
    }

    func testFailedOverview() async throws {
        try await assertOverview(PlanningWorkspace(phase: .failed))
    }

    private func assertEntry(room: BareJID?, canManage: Bool, testName: String = #function) async throws {
        let sample = SampleSession()
        let event = CommunityEvent(
            id: "london", uid: "london", title: "Waddle maintainers · London",
            details: "A few days together to work on Waddle, share ideas and explore London.",
            location: "London, United Kingdom", organizer: SampleSession.ana.jid, workspaceRoom: room
        )
        let store = sample.coordinator.events
        store.publish(events: [event], refresh: store.begin())
        store.finish(failed: false, canManage: canManage)
        let sheet = EventDetailSheet(opened: OpenEvent(eventID: event.id, occurrence: nil))
        try await assertScreenSnapshot(
            of: pinned(sample.host(sheet)), size: CGSize(width: 440, height: 680),
            asSheet: true, testName: testName
        )
    }

    private func assertOverview(
        _ workspace: PlanningWorkspace, precision: Float = 0.9995, testName: String = #function
    ) async throws {
        let sample = SampleSession()
        // Fit every section of the populated overview in both macOS scroller styles.
        let size = CGSize(width: 560, height: workspace.canAccess ? 1000 : 700)
        let overview = NavigationStack {
            PlanningOverview(room: room, workspace: workspace, onOpenChat: { _ in })
                .scrollIndicators(workspace.canOrganise ? .hidden : .automatic)
                .navigationTitle("Overview")
        }
        .frame(width: size.width, height: size.height)
        try await assertScreenSnapshot(
            of: pinned(sample.host(overview)), size: size,
            asSheet: true, precision: precision, testName: testName
        )
    }

    private func workspace(as affiliation: RoomAffiliation, status: PlanningStatus) -> PlanningWorkspace {
        let selfJID = SampleSession.ana.jid
        let attendees = [
            PlanningItem(id: "attendance:\(selfJID)", kind: .attendance, author: selfJID, title: "Ana", attendance: .going),
            PlanningItem(
                id: "attendance:\(SampleSession.priya)", kind: .attendance,
                author: SampleSession.priya, title: "Priya", attendance: .interested
            ),
        ]
        let event = PlanningItem(
            id: "event", kind: .event, title: "Waddle maintainers · London",
            description: "A few days together to work on Waddle, share ideas and explore London.",
            location: "London, United Kingdom", timezone: "Europe/London",
            startsAt: SampleSession.instant("2027-02-12T09:00:00Z"), endsAt: SampleSession.instant("2027-02-14T17:00:00Z"),
            status: status
        )
        return PlanningWorkspace(
            phase: .ready, items: [event] + attendees,
            members: [
                RoomMember(jid: selfJID, nick: nil, affiliation: affiliation),
                RoomMember(jid: SampleSession.priya, nick: nil, affiliation: .member),
            ], affiliation: affiliation, notifyMode: .onMention)
    }

    private func pinned<V: View>(_ view: V) -> some View {
        view.environment(\.locale, Locale(identifier: "en_GB"))
            .environment(\.timeZone, SampleSession.oslo)
    }
}
#endif
