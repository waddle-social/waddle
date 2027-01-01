import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

/// Night and Daylight goldens for the card that holds our place in a room
/// call's waiting room, at iPhone width and at its widest.
///
/// To re-record after an intended change, delete the affected files under
/// `__Snapshots__/CallWaitCardSnapshotTests` and run the tests twice.
@MainActor
final class CallWaitCardSnapshotTests: XCTestCase {
    private nonisolated static let phone: CGFloat = 393
    private static let wide = CallDockView.maxWidth + 2 * Theme.Spacing.l

    private func assertCard(
        _ phase: CallWait.Phase, tenant: String? = nil, canJoin: Bool = true, width: CGFloat = phone,
        textSize: DynamicTypeSize = .large, testName: String = #function, line: UInt = #line
    ) {
        assertHuddleSnapshot(
            precision: 0.97,
            of: CallWaitCardView(
                phase: phase, roomName: "design", tenant: tenant, canJoin: canJoin, announcesChanges: false,
                dismiss: { /* only drawn */ }, join: { /* only drawn */ }, askAgain: { /* only drawn */ }
            )
            .dynamicTypeSize(textSize),
            width: width, testName: testName, line: line
        )
    }

    func testWaiting() { assertCard(.waiting) }
    func testWaitingWide() { assertCard(.waiting, width: Self.wide) }
    func testWaitingWithLargeText() { assertCard(.waiting, textSize: .accessibility2) }
    func testWaitingOnAnotherAccount() { assertCard(.waiting, tenant: "rawkode.waddle.test") }
    func testLetInDuringAnotherCall() { assertCard(.admitted, canJoin: false) }
    func testTurnedAway() { assertCard(.denied(nil)) }
    func testNobodyAnswered() { assertCard(.unanswered) }
    func testRefusedKnock() { assertCard(.failed("You’ve asked several times. Wait a few minutes, then try again.")) }
}
