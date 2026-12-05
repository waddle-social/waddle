import XCTest
@testable import Waddle
@testable import WaddleKit

final class TimelineListModeTests: XCTestCase {
    private let sizes = TimelineWindow.Sizes.standard

    func testEligibilityRequiresSwitchOnChatOrderAndNewestRows() {
        let newest = 850..<1_000
        XCTAssertTrue(TimelineListMode.eligible(enabled: true, newestFirst: false, range: newest, indexCount: 1_000, sizes: sizes))
        XCTAssertFalse(TimelineListMode.eligible(enabled: false, newestFirst: false, range: newest, indexCount: 1_000, sizes: sizes))
        XCTAssertFalse(TimelineListMode.eligible(enabled: true, newestFirst: true, range: newest, indexCount: 1_000, sizes: sizes))
        XCTAssertFalse(TimelineListMode.eligible(enabled: true, newestFirst: false, range: newest, indexCount: 1_001, sizes: sizes))
        XCTAssertFalse(TimelineListMode.eligible(enabled: true, newestFirst: false, range: -1..<5, indexCount: 5, sizes: sizes))
    }

    func testEligibilityAllowsExactlySizePlusStep() {
        XCTAssertTrue(eligible(800..<1_000))
        XCTAssertFalse(eligible(799..<1_000))
        let small = TimelineWindow.Sizes(size: 10, step: 3)
        XCTAssertTrue(TimelineListMode.eligible(enabled: true, newestFirst: false, range: 987..<1_000, indexCount: 1_000, sizes: small))
        XCTAssertFalse(TimelineListMode.eligible(enabled: true, newestFirst: false, range: 986..<1_000, indexCount: 1_000, sizes: small))
    }

    func testInitialModeRequiresEligibilityAndNoTarget() {
        XCTAssertEqual(TimelineListMode.initial(eligible: true, targetPosition: nil), .live)
        XCTAssertEqual(TimelineListMode.initial(eligible: true, targetPosition: 999), .lazy)
        XCTAssertEqual(TimelineListMode.initial(eligible: true, targetPosition: 975), .lazy)
        XCTAssertEqual(TimelineListMode.initial(eligible: true, targetPosition: 974), .lazy)
        XCTAssertEqual(TimelineListMode.initial(eligible: true, targetPosition: 1_000), .lazy)
        XCTAssertEqual(TimelineListMode.initial(eligible: false, targetPosition: nil), .lazy)
    }

    func testReentryRequiresEdgeAndSettledScrollAndEligibility() {
        XCTAssertTrue(canReenter())
        XCTAssertFalse(canReenter(eligible: false))
        XCTAssertFalse(canReenter(atEdge: false))
        XCTAssertFalse(canReenter(pending: true))
    }

    func testBurstCannotReenterUntilTheResolvedWindowQualifies() {
        // The trim keeps 150 previous rows plus the entire incoming batch.
        XCTAssertFalse(canReenter(eligible: eligible(790..<1_000)))
        XCTAssertTrue(canReenter(eligible: eligible(800..<1_000)))
        XCTAssertTrue(canReenter(eligible: eligible(850..<1_000)))
    }

    func testJumpToLatestReentersOnlyWhenEdgeReportedAndScrollSettled() {
        XCTAssertFalse(canReenter(eligible: eligible(400..<1_000), atEdge: false))
        let trimmed = eligible(850..<1_000)
        XCTAssertFalse(canReenter(eligible: trimmed, atEdge: false, pending: true))
        XCTAssertFalse(canReenter(eligible: trimmed, atEdge: true, pending: true))
        XCTAssertFalse(canReenter(eligible: trimmed, atEdge: false))
        XCTAssertTrue(canReenter(eligible: trimmed))
    }

    func testUnrenderedLoadedRowsUseControlEvenWithTerminalHistory() {
        let range = 95..<120
        XCTAssertFalse(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range))
        XCTAssertTrue(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range, olderControlVisible: true))
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: range, historyHeaderVisible: true, historyActionable: true
        ))
    }

    func testHistoryHeaderOnlySwitchesWhenItIsVisibleAndCanLoadOrRetry() {
        let range = 0..<120
        XCTAssertTrue(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: range, historyHeaderVisible: true, historyActionable: true
        ))
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: range, historyHeaderVisible: false, historyActionable: true
        ))
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: range, historyHeaderVisible: true, historyActionable: false
        ))
        XCTAssertFalse(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range, olderControlVisible: true))
    }

    func testEndsAreInertUntilTheirRowsAreRendered() {
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: 0..<0, historyHeaderVisible: true, historyActionable: true
        ))
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: 120..<120, olderControlVisible: true
        ))
    }

    func testPendingScrollSuppressesGeometryButNotAnExplicitActivation() {
        let partial = 95..<120
        let full = 0..<120
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: partial, olderControlVisible: true, isScrollPending: true
        ))
        XCTAssertFalse(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: full, historyHeaderVisible: true, historyActionable: true, isScrollPending: true
        ))
        XCTAssertTrue(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: partial, olderControlVisible: true, explicit: true, isScrollPending: true
        ))
        XCTAssertTrue(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: full, historyHeaderVisible: true, historyActionable: true,
            explicit: true, isScrollPending: true
        ))
    }

    func testTargetOutsideRenderedRowsSwitchesEvenDuringPendingScroll() {
        let range = 975..<1_000
        XCTAssertFalse(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range, targetPosition: 975))
        XCTAssertFalse(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range, targetPosition: 999))
        XCTAssertTrue(TimelineListMode.mustLeave(
            canStayLive: true, renderedRange: range, targetPosition: 974, isScrollPending: true
        ))
        XCTAssertTrue(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range, targetPosition: 1_000))
    }

    func testWindowGrowthOrLostNewestWindowSwitchWithoutGeometry() {
        let range = 850..<1_000
        XCTAssertTrue(TimelineListMode.mustLeave(canStayLive: false, renderedRange: range, isScrollPending: true))
        XCTAssertTrue(TimelineListMode.mustLeave(canStayLive: true, renderedRange: range, windowGrew: true))
    }

    func testSizeCapRestrictsEntryButNotStayingLive() {
        for range in [799..<1_000, 350..<1_000] {
            XCTAssertFalse(eligible(range))
            let canStay = TimelineListMode.canStayLive(
                enabled: true, newestFirst: false, range: range, indexCount: 1_000
            )
            XCTAssertFalse(TimelineListMode.mustLeave(canStayLive: canStay, renderedRange: range))
        }
        XCTAssertFalse(TimelineListMode.canStayLive(
            enabled: false, newestFirst: false, range: 799..<1_000, indexCount: 1_000
        ))
        XCTAssertFalse(TimelineListMode.canStayLive(
            enabled: true, newestFirst: false, range: 799..<1_000, indexCount: 1_001
        ))
    }

    func testShortRoomRemainsLiveAcrossOwnSendsWithTerminalHeaderInView() {
        var mode = TimelineListMode.initial(eligible: true, targetPosition: nil)
        XCTAssertEqual(mode, .live)
        var switches = 0
        for count in 6...8 {
            let range = 0..<count
            let qualifies = TimelineListMode.eligible(
                enabled: true, newestFirst: false, range: range, indexCount: count, sizes: sizes
            )
            let canStay = TimelineListMode.canStayLive(
                enabled: true, newestFirst: false, range: range, indexCount: count
            )
            if mode == .live, TimelineListMode.mustLeave(
                canStayLive: canStay, renderedRange: range, historyHeaderVisible: true, historyActionable: false
            ) {
                switches += 1
                mode = .lazy
            }
            if mode == .lazy, canReenter(eligible: qualifies) {
                switches += 1
                mode = .live
            }
        }
        XCTAssertEqual(mode, .live)
        XCTAssertEqual(switches, 0)
    }

    private func eligible(_ range: Range<Int>) -> Bool {
        TimelineListMode.eligible(enabled: true, newestFirst: false, range: range, indexCount: 1_000, sizes: sizes)
    }

    private func canReenter(eligible: Bool = true, atEdge: Bool = true, pending: Bool = false) -> Bool {
        TimelineListMode.canReenter(eligible: eligible, isAtLiveEdge: atEdge, isScrollPending: pending)
    }
}
