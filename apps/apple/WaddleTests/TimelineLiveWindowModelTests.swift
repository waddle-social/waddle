import Observation
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineLiveWindowModelTests: XCTestCase {
    func testSwitchAndOrderAndInitialDestinationControlFirstPaint() {
        let timeline = ConversationTimeline(conversation: roomConversation)
        timeline.publish((0..<120).map { row($0) })
        for newestFirst in [false, true] {
            let model = TimelineWindowModel(newestFirst: newestFirst)
            synchronize(model, with: timeline)
            XCTAssertEqual(model.mode, newestFirst ? .lazy : .live)
            XCTAssertEqual(model.renderedRange, newestFirst ? 0..<120 : 95..<120)
        }
        for target in [90, 100] {
            let model = TimelineWindowModel()
            model.synchronize(with: timeline, reveal: timeline.feedIndex.id(at: target), keepsNewestRowsLive: true)
            XCTAssertEqual(model.mode, target == 100 ? .live : .lazy)
            XCTAssertEqual(model.scroll?.destination, .reveal(timeline.feedIndex.id(at: target)))
        }
        let disabled = TimelineWindowModel()
        disabled.synchronize(with: timeline)
        XCTAssertEqual(disabled.mode, .lazy)
        XCTAssertEqual(disabled.renderedRange, disabled.window.range)
    }

    func testEmptyLiveListDecidesInitialDestinationOnFirstRows() {
        let timeline = ConversationTimeline(conversation: roomConversation)
        let model = TimelineWindowModel()
        synchronize(model, with: timeline)
        XCTAssertEqual(model.mode, .live)
        XCTAssertTrue(model.renderedRange.isEmpty)
        XCTAssertNil(model.scroll)
        timeline.publish((0..<120).map { row($0) })
        model.synchronize(with: timeline, unread: timeline.feedIndex.id(at: 20), keepsNewestRowsLive: true)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.scroll?.destination, .unread(timeline.feedIndex.id(at: 20)))
    }

    func testOlderPublicationSwitchesEvenWhenTheWindowStillQualifies() throws {
        let (timeline, model) = makeTimeline(count: 120)
        try finishScroll(model)
        let oldest = timeline.feedIndex.id(at: model.renderedRange.lowerBound)
        timeline.publish([row(-1)] + timeline.items)
        synchronize(model, with: timeline)
        XCTAssertEqual(model.window.range, 0..<121)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.scroll?.destination, .keepPlace(oldest, atTop: true))
    }

    func testKeyboardPastRenderedRowsSwitchesWithoutKeepPlace() throws {
        let (timeline, model) = makeTimeline(count: 120)
        try finishScroll(model)
        let id = timeline.feedIndex.id(at: model.renderedRange.lowerBound - 1)
        model.focus(id, in: timeline.feedIndex)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.scroll?.destination, .keyboard(id))
    }

    func testFillStartsWithTwentyFiveRowsThenAddsFivePerSettledStep() throws {
        let (timeline, model) = makeTimeline()
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.window.range, 1_850..<2_000)
        XCTAssertEqual(model.renderedRange, 1_975..<2_000)

        // Opening is not settled yet.
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, 1_975..<2_000)
        try finishScroll(model)

        for start in stride(from: 1_975, to: 1_850, by: -5) {
            XCTAssertEqual(model.renderedRange, start..<2_000)
            advance(model, in: timeline)
            let next = (start - 5)..<2_000
            XCTAssertEqual(model.renderedRange, next)
            XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
            XCTAssertLessThanOrEqual(model.renderedRange.count, model.window.range.count)
            XCTAssertEqual(model.chunks.flatMap(\.rowIDs), Array(timeline.feedIndex.ids[next]))

            // Another main-queue turn cannot fill while its scroll is queued or in flight.
            advance(model, in: timeline)
            XCTAssertEqual(model.renderedRange, next)
            let pending = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(pending))
            advance(model, in: timeline)
            XCTAssertEqual(model.renderedRange, next)
            model.endScrolling(pending)
            // Until a fresh marker sample, the completed scroll may have landed away.
            advance(model, in: timeline)
            XCTAssertEqual(model.renderedRange, next)
            reportLiveMarker(model, near: true)
        }

        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, model.window.range)
        XCTAssertNil(model.scroll)
        XCTAssertFalse(model.showsJump)
    }

    func testLiveFollowSettlementDoesNotInvalidateTheFeedObservation() throws {
        let (timeline, model) = makeTimeline(count: 3)
        let opening = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(opening))
        withObservationTracking {
            // The scroller tracks synchronization and its rendered projection.
            synchronize(model, with: timeline)
            _ = model.renderedRange
            _ = model.chunks
        } onChange: {
            XCTFail("Scroll settlement must invalidate effects, not the feed")
        }
        model.endScrolling(opening)
        reportLiveMarker(model, near: true)
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.renderedRange, 0..<3)
    }

    func testFillPausesAwayFromTheLiveEdgeAndResumesOnReturn() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        advance(model, in: timeline)
        try finishScroll(model)
        let rendered = model.renderedRange

        reportLiveMarker(model, near: false)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, rendered)
        XCTAssertNil(model.scroll)

        // Near enough to follow does not give permission to trim.
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.isMarkerOnScreen)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange.lowerBound, rendered.lowerBound - 5)
        XCTAssertEqual(model.renderedRange.upperBound, rendered.upperBound)
    }

    func testFillIgnoresAStaleRangeOrPublicationAndUsesTheNewestWindow() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let initial = model.renderedRange
        let revision = timeline.revision
        advance(model, in: timeline)
        try finishScroll(model)
        let next = model.renderedRange

        model.advanceLiveFill(range: initial, revision: revision)
        XCTAssertEqual(model.renderedRange, next)

        var edited = timeline.items
        edited[1_999].body = "Edited"
        timeline.publish(edited)
        synchronize(model, with: timeline)
        XCTAssertNotEqual(timeline.revision, revision)
        XCTAssertEqual(model.renderedRange, next)

        model.advanceLiveFill(range: next, revision: revision)
        XCTAssertEqual(model.renderedRange, next)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange.lowerBound, next.lowerBound - 5)
    }

    func testRenderedRangeNeverExceedsWindowAfterRemovalOrArrivalTrim() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        reportLiveMarker(model, near: true)
        for _ in 0..<3 {
            advance(model, in: timeline)
            try finishScroll(model)
        }
        XCTAssertEqual(model.renderedRange, 1_960..<2_000)

        timeline.publish(Array(timeline.items.suffix(10)))
        synchronize(model, with: timeline)
        XCTAssertEqual(model.renderedRange, 0..<10)
        XCTAssertEqual(model.window.range, 0..<10)
        XCTAssertEqual(model.chunks.flatMap(\.rowIDs), Array(timeline.feedIndex.ids))

        reportLiveMarker(model, near: true)
        timeline.publish(timeline.items + (2_000..<2_140).map { row($0, live: true) })
        synchronize(model, with: timeline)
        try finishScroll(model)
        reportLiveMarker(model, near: true)
        timeline.publish(timeline.items + (2_140..<2_191).map { row($0, live: true) })
        synchronize(model, with: timeline)
        try finishScroll(model)
        reportLazyMarker(model)
        // A single live arrival now trims the oversized lazy window.
        timeline.publish(timeline.items + [row(2_191, live: true)])
        synchronize(model, with: timeline)
        try finishScroll(model)

        XCTAssertEqual(model.mode, .live)
        XCTAssertLessThanOrEqual(model.window.range.lowerBound, model.renderedRange.lowerBound)
        XCTAssertEqual(model.renderedRange.upperBound, model.window.range.upperBound)
        XCTAssertLessThanOrEqual(model.renderedRange.count, model.window.range.count)
        XCTAssertEqual(model.chunks.flatMap(\.rowIDs), Array(timeline.feedIndex.ids[model.renderedRange]))
    }

    func testOlderControlIgnoresQueuedAndInFlightScrollsThenKeepsOldestRenderedRow() throws {
        let (timeline, model) = makeTimeline()
        let rendered = model.renderedRange
        let oldest = timeline.feedIndex.id(at: rendered.lowerBound)
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .live)

        let opening = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(opening))
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .live)
        model.endScrolling(opening)

        // Until the list has come to rest at the live edge, its older end is where a plain
        // stack starts out, not somewhere the reader went.
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .live)
        model.liveMarker(onScreen: true, near: true, generation: model.completedScrollGeneration)

        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.renderedRange, model.window.range)
        XCTAssertEqual(model.scroll?.destination, .keepPlace(oldest, atTop: true))
    }

    func testOwnSendAtLiveEdgeInGrownLazyWindowTrimsAndReturnsToLive() throws {
        let (timeline, model) = makeTimeline()
        try growLazyWindow(model, in: timeline)
        reportLazyMarker(model)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.window.range.count, 300)

        timeline.publish(timeline.items + [row(2_000, live: true, mine: true)])
        synchronize(model, with: timeline)
        XCTAssertEqual(model.window.range, 1_851..<2_001)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertTrue(model.isScrollPending)

        try finishScroll(model)
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.renderedRange, 1_976..<2_001)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testBurstAtLiveEdgeStaysLazyUntilAQualifyingArrival() throws {
        let (timeline, model) = makeTimeline()
        try growLazyWindow(model, in: timeline)
        reportLazyMarker(model)

        timeline.publish(timeline.items + (2_000..<2_060).map { row($0, live: true) })
        synchronize(model, with: timeline)
        XCTAssertEqual(model.window.range, 1_850..<2_060)
        XCTAssertEqual(model.mode, .lazy)
        try finishScroll(model)
        reportLazyMarker(model)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.renderedRange.count, 210)

        timeline.publish(timeline.items + [row(2_060, live: true)])
        synchronize(model, with: timeline)
        XCTAssertEqual(model.window.range, 1_910..<2_061)
        try finishScroll(model)
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.renderedRange, 2_036..<2_061)
    }

    func testJumpToLatestReentersWhenScrollSettlesWithoutAnotherPublication() throws {
        for edgeBeforeSettlement in [false, true] {
            let (timeline, model) = makeTimeline()
            try growLazyWindow(model, in: timeline)
            for _ in 0..<2 {
                model.grow(in: timeline.feedIndex)
                try finishScroll(model)
            }
            XCTAssertEqual(model.window.range.count, 600)
            let revision = timeline.revision
            model.jumpToLatest(in: timeline.feedIndex)
            XCTAssertEqual(model.mode, .lazy)
            let jump = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(jump))
            if edgeBeforeSettlement {
                reportLazyMarker(model)
                XCTAssertEqual(model.mode, .lazy)
            }
            model.endScrolling(jump)
            if !edgeBeforeSettlement {
                XCTAssertEqual(model.mode, .lazy)
                reportLazyMarker(model)
            }
            XCTAssertEqual(model.mode, .live)
            XCTAssertEqual(model.window.range, 1_850..<2_000)
            XCTAssertEqual(model.renderedRange, 1_975..<2_000)
            XCTAssertEqual(timeline.revision, revision)
            XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
        }
    }

    func testTerminalShortRoomRemainsLiveAcrossOwnSends() throws {
        let (timeline, model) = makeTimeline(count: 3)
        try finishScroll(model)
        reportLiveMarker(model, near: true)

        for index in 3..<6 {
            model.reachedLiveOlderEnd(
                range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
                controlVisible: false, historyActionable: false, explicit: false
            )
            XCTAssertEqual(model.mode, .live)
            timeline.publish(timeline.items + [row(index, live: true, mine: true)])
            synchronize(model, with: timeline)
            XCTAssertEqual(model.mode, .live)
            XCTAssertEqual(model.renderedRange, 0..<(index + 1))
            try finishScroll(model)
            reportLiveMarker(model, near: true)
            XCTAssertEqual(model.mode, .live)
        }
    }

    private func makeTimeline(count: Int = 2_000) -> (ConversationTimeline, TimelineWindowModel) {
        let timeline = ConversationTimeline(conversation: roomConversation)
        timeline.publish((0..<count).map { row($0) })
        let model = TimelineWindowModel()
        synchronize(model, with: timeline)
        return (timeline, model)
    }

    private func synchronize(_ model: TimelineWindowModel, with timeline: ConversationTimeline) {
        model.synchronize(with: timeline, keepsNewestRowsLive: true)
    }

    private func finishScroll(_ model: TimelineWindowModel) throws {
        let scroll = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(scroll))
        model.endScrolling(scroll)
        if model.mode == .live, !model.isScrollPending {
            reportLiveMarker(model, near: model.isAtLiveEdge)
        }
    }

    private func advance(_ model: TimelineWindowModel, in timeline: ConversationTimeline) {
        model.advanceLiveFill(range: model.renderedRange, revision: timeline.revision)
    }

    private func reportLiveMarker(_ model: TimelineWindowModel, near: Bool) {
        model.liveMarker(onScreen: near, near: near, generation: model.completedScrollGeneration)
    }

    private func reportLazyMarker(_ model: TimelineWindowModel) {
        model.setAtLiveEdge(true)
        model.setMarkerOnScreen(true, generation: model.completedScrollGeneration)
    }

    private func reportOlderControl(_ model: TimelineWindowModel, in timeline: ConversationTimeline) {
        model.reachedLiveOlderEnd(
            range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
            controlVisible: true, historyActionable: false, explicit: false
        )
    }

    private func growLazyWindow(_ model: TimelineWindowModel, in timeline: ConversationTimeline) throws {
        try finishScroll(model)
        reportLiveMarker(model, near: false)
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .lazy)
        try finishScroll(model)
        model.grow(in: timeline.feedIndex)
        try finishScroll(model)
        XCTAssertEqual(model.window.range.count, 300)
    }

    private func row(_ index: Int, live: Bool = false, mine: Bool = false) -> TimelineItem {
        let id = "live-window-\(index)"
        let message = roomMessage(
            id, from: mine ? me.nick : "bob", stanzaID: id, at: date(Double(index)),
            source: live ? .live : .archive(mamID: id)
        )
        return TimelineItem(
            id: id, presentationID: id, conversation: roomConversation,
            isMine: mine, message: message, body: id
        )
    }
}
