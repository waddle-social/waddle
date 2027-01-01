import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

/// Night and Daylight goldens for the list of people who wait to be let
/// into a call we moderate, at iPhone width and at its widest.
///
/// To re-record after an intended change, delete the affected files under
/// `__Snapshots__/CallWaitingListSnapshotTests` and run the tests twice.
@MainActor
final class CallWaitingListSnapshotTests: XCTestCase {
    private nonisolated static let phone: CGFloat = 393
    private static let wide = CallDockView.maxWidth + 2 * Theme.Spacing.l

    private static func row(_ name: String, _ account: String, isAnswering: Bool = false) -> CallWaitingListView.Row {
        .init(
            waiter: CallWaiter(room: BareJID(parsing: "design@muc.waddle.test")!, account: BareJID(parsing: account)!),
            name: name, roomName: "design", isAnswering: isAnswering)
    }
    private static let mika = row("Mika Lindqvist", "mika@waddle.test")
    private static let ana = row("Ana Okafor", "ana@partner.example.org")

    private func assertList(
        _ rows: [CallWaitingListView.Row], tenant: String? = nil, problem: String? = nil, isExpanded: Bool = true,
        width: CGFloat = phone, testName: String = #function, line: UInt = #line
    ) {
        assertHuddleSnapshot(
            precision: 0.97,
            of: CallWaitingListView(
                rows: rows, tenant: tenant, problem: problem, isExpanded: .constant(isExpanded), announcesChanges: false
            ) { _, _ in /* only drawn */ },
            width: width, testName: testName, line: line
        )
    }

    func testOnePersonWaiting() { assertList([Self.mika]) }
    func testTwoPeopleWaitingWide() { assertList([Self.mika, Self.ana], width: Self.wide) }
    func testAnswering() { assertList([Self.row("Mika Lindqvist", "mika@waddle.test", isAnswering: true), Self.ana]) }
    func testCollapsedOnAnotherAccount() { assertList([Self.mika, Self.ana], tenant: "rawkode.waddle.test", isExpanded: false) }
    func testAnAnswerThatCameTooLate() { assertList([], problem: "Mika Lindqvist is no longer waiting.") }
}
