#if os(macOS)
import AppKit
import SnapshotTesting
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class PlanningSnapshotTests: XCTestCase {
    private let room = BareJID(parsing: "event-london@muc.waddle.test")!

    func testEventWithPlanningSpace() async throws {
        let sample = SampleSession()
        let event = CommunityEvent(
            id: "london", uid: "london", title: "Waddle maintainers · London",
            details: "A few days together to work on Waddle, share ideas and explore London.",
            location: "London, United Kingdom", organizer: SampleSession.ana.jid, workspaceRoom: room
        )
        let store = sample.coordinator.events
        store.publish(events: [event], refresh: store.begin())
        store.finish(failed: false, canManage: false)
        let sheet = EventDetailSheet(opened: OpenEvent(eventID: event.id, occurrence: nil))
        try await assertScreenSnapshot(
            of: pinned(sample.host(sheet)), size: CGSize(width: 440, height: 680), asSheet: true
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
            of: pinned(sample.host(PlanningPeople(workspace: workspace)))
        )
    }

    func testCancelledOverview() async throws {
        try await assertOverview(workspace(as: .owner, status: .cancelled))
    }

    func testLoadingOverview() async throws {
        try await assertOverview(PlanningWorkspace(phase: .loading), precision: 0.998)
    }

    func testEmptyOverview() throws {
        let attendee = SampleSession.ana.jid
        let workspace = PlanningWorkspace(
            phase: .ready,
            items: [
                PlanningItem(
                    id: "walk", kind: .itinerary, title: "Night walk",
                    startsAt: SampleSession.instant("2027-02-12T19:00:00Z")
                ),
                PlanningItem(
                    id: "attendance:\(attendee)", kind: .attendance, author: attendee, title: "Ana", attendance: .going
                ),
            ],
            members: [RoomMember(jid: attendee, nick: nil, affiliation: .member)],
            affiliation: .member
        )
        try assertWindowlessOverview(workspace)
    }

    func testEmptyOverviewAsOrganiser() throws {
        try assertWindowlessOverview(PlanningWorkspace(phase: .ready, affiliation: .owner))
    }

    func testOfflineEditor() {
        assertHuddleSnapshot(
            of: pinned(PlanningSuspendedEditor(state: .offline, onRetry: {}, onCancel: {}))
        )
    }

    private func assertWindowlessOverview(
        _ workspace: PlanningWorkspace, testName: String = #function
    ) throws {
        try XCTSkipUnless(
            ProcessInfo.processInfo.operatingSystemVersion.majorVersion == screenGoldenOSVersion,
            "Screen goldens are recorded on OS \(screenGoldenOSVersion)"
        )
        let sample = SampleSession()
        let overview = PlanningOverview(room: room, workspace: workspace) {}
            .scrollIndicators(.hidden)
        let size = CGSize(width: 560, height: 600)
        for theme in SnapshotTheme.allCases {
            let root = pinned(sample.host(overview))
                .environment(\.colorScheme, theme.colorScheme)
                .frame(width: size.width, height: size.height)
            let host = NSHostingView(rootView: root)
            host.appearance = NSAppearance(named: theme == .night ? .darkAqua : .aqua)
            host.frame = CGRect(origin: .zero, size: size)
            assertSnapshot(
                of: try captureView(host), as: .image(precision: 0.9995, perceptualPrecision: 0.98),
                named: "\(theme.rawValue)-macOS", testName: testName
            )
        }
    }

    func testFailedOverview() async throws {
        try await assertOverview(PlanningWorkspace(phase: .failed))
    }

    private func assertOverview(
        _ workspace: PlanningWorkspace, precision: Float = 0.9995, testName: String = #function
    ) async throws {
        let sample = SampleSession()
        let size = CGSize(width: 560, height: workspace.event == nil ? 700 : 1000)
        let overview = NavigationStack {
            PlanningOverview(room: room, workspace: workspace) {}
                .scrollIndicators(.hidden)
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
            ], affiliation: affiliation)
    }

    private func pinned<V: View>(_ view: V) -> some View {
        view.environment(\.locale, Locale(identifier: "en_GB"))
            .environment(\.timeZone, SampleSession.oslo)
    }
}
#endif
