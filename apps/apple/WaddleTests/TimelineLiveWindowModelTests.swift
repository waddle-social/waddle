import Observation
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineLiveWindowModelTests: XCTestCase {
    func testSwitchAndOrderAndInitialDestinationControlFirstPaint() throws {
        let timeline = ConversationTimeline(conversation: roomConversation)
        timeline.publish((0..<120).map { row($0) })
        for newestFirst in [false, true] {
            let model = TimelineWindowModel(newestFirst: newestFirst)
            synchronize(model, with: timeline)
            XCTAssertEqual(model.mode, newestFirst ? .lazy : .live)
            XCTAssertEqual(model.renderedRange, newestFirst ? 0..<120 : 105..<120)
        }
        for target in [90, 110] {
            let id = timeline.feedIndex.id(at: target)
            for reveal in [true, false] {
                let model = TimelineWindowModel()
                model.synchronize(with: timeline, reveal: reveal ? id : nil, unread: reveal ? nil : id,
                                  keepsNewestRowsLive: true)
                XCTAssertEqual(model.mode, .lazy)
                XCTAssertEqual(model.renderedRange, model.window.range)
                XCTAssertEqual(model.scroll?.destination, reveal ? .reveal(id) : .unread(id))
                try finishScroll(model)
                XCTAssertEqual(model.mode, .lazy)
                reportLazyMarker(model)
                XCTAssertEqual(model.mode, .live)
            }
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

    func testFillStartsWithFifteenRowsThenAddsFivePerSettledStep() throws {
        let (timeline, model) = makeTimeline()
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.window.range, 1_850..<2_000)
        XCTAssertEqual(model.renderedRange, 1_985..<2_000)

        // Opening is not settled yet.
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, 1_985..<2_000)
        try finishScroll(model)

        for start in stride(from: 1_985, to: 1_850, by: -5) {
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
            // The marker did not move, so it reports nothing: the fill goes on from where
            // it last was, without waiting for a sample that would never come.
            model.endScrolling(pending)
        }

        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, model.window.range)
        XCTAssertNil(model.scroll)
        XCTAssertFalse(model.showsJump)
    }

    /// Live mode starts over with the newest rows; a selection older than those would be lost
    /// and the keyboard would pick another message for copy, delete and reactions.
    func testReentryWaitsWhileAMessageIsKeyboardSelected() async throws {
        let (timeline, model) = makeTimeline()
        try await growLazyWindow(model, in: timeline)
        let selected = timeline.feedIndex.id(at: model.window.range.lowerBound + 10)
        model.synchronize(with: timeline, protecting: selected, keepsNewestRowsLive: true)

        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(jump))
        reportLazyMarker(model)
        model.endScrolling(jump, focused: selected)
        XCTAssertEqual(model.mode, .lazy, "The selected row is older than what live mode would render")

        model.synchronize(with: timeline, protecting: nil, keepsNewestRowsLive: true)
        XCTAssertEqual(model.mode, .live)
    }

    func testReentryFillStartsWithEitherMarkerOrdering() async throws {
        for trigger in ["arrival", "jump", "own send", "own send at edge"] {
            for markerBeforeSettlement in [false, true] {
                let (timeline, model) = makeTimeline()
                try await growLazyWindow(model, in: timeline)
                if trigger == "jump" {
                    model.jumpToLatest(in: timeline.feedIndex)
                    let jump = try XCTUnwrap(model.scroll)
                    XCTAssertTrue(model.beginScrolling(jump))
                    reportLazyMarker(model)
                    model.endScrolling(jump)
                } else {
                    if trigger != "own send" { reportLazyMarker(model) }
                    timeline.publish(timeline.items + [row(2_000, live: true, mine: trigger != "arrival")])
                    synchronize(model, with: timeline)
                    if trigger == "own send" {
                        let jump = try XCTUnwrap(model.scroll)
                        XCTAssertEqual(jump.destination, .latest)
                        XCTAssertTrue(model.beginScrolling(jump))
                        reportLazyMarker(model)
                        model.endScrolling(jump)
                    } else {
                        try finishScroll(model)
                    }
                }
                XCTAssertEqual(model.mode, .live, trigger)
                let landing = try XCTUnwrap(model.scroll)
                XCTAssertTrue(model.beginScrolling(landing))
                if markerBeforeSettlement {
                    // Taken as the marker's position, acted on when the scroll ends.
                    reportLiveMarker(model, near: true)
                    XCTAssertFalse(model.canFillLive)
                }
                let update = model.scrollUpdate
                model.endScrolling(landing)
                XCTAssertGreaterThan(model.scrollUpdate, update)
                if !markerBeforeSettlement {
                    XCTAssertFalse(model.canFillLive, "Nothing is known about the marker yet")
                    reportLiveMarker(model, near: true)
                }
                // Either order starts the fill; a marker that does not move reports only once.
                XCTAssertTrue(model.canFillLive, trigger)
                let before = model.renderedRange
                advance(model, in: timeline)
                XCTAssertEqual(model.renderedRange.lowerBound, before.lowerBound - 5)
            }
        }
    }

    func testReturningToExactMarkerTrimsOversizedLiveWindowWithoutPublication() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        for _ in 0..<27 {
            advance(model, in: timeline)
            try finishScroll(model)
        }
        reportLiveMarker(model, near: false)
        timeline.publish(timeline.items + (2_000..<2_500).map { row($0, live: true) })
        synchronize(model, with: timeline)
        XCTAssertEqual(model.window.range, 1_850..<2_500)
        let revision = timeline.revision
        let retained = Array(model.chunks.suffix(30))
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        XCTAssertEqual(model.window.range.count, 650)
        model.liveMarker(onScreen: true, near: true, generation: model.completedScrollGeneration,
                         focused: timeline.feedIndex.id(at: 2_499))
        XCTAssertEqual(model.window.range.count, 650)
        let focused = timeline.feedIndex.id(at: 2_499)
        model.focus(focused, in: timeline.feedIndex)
        let keyboard = try XCTUnwrap(model.scroll)
        reportLiveMarker(model, near: true)
        XCTAssertEqual(model.window.range.count, 650)
        XCTAssertTrue(model.beginScrolling(keyboard))
        reportLiveMarker(model, near: true)
        XCTAssertEqual(model.window.range.count, 650)
        model.endScrolling(keyboard, focused: focused)
        model.liveMarker(onScreen: true, near: true, generation: model.completedScrollGeneration, focused: focused)
        XCTAssertEqual(model.window.range.count, 650)
        reportLiveMarker(model, near: true)
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.window.range, 2_350..<2_500)
        XCTAssertEqual(model.renderedRange, model.window.range)
        XCTAssertEqual(model.chunks, retained)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
        XCTAssertEqual(timeline.revision, revision)
        try finishScroll(model)
        XCTAssertNil(model.scroll)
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

        // Near enough to follow does not mean pinned enough to fill.
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.isMarkerOnScreen)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, rendered)
        XCTAssertNil(model.scroll)

        let effectsUpdate = model.scrollUpdate
        reportLiveMarker(model, near: true)
        XCTAssertGreaterThan(model.scrollUpdate, effectsUpdate)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange.lowerBound, rendered.lowerBound - 5)
        XCTAssertEqual(model.renderedRange.upperBound, rendered.upperBound)
    }

    func testFillFollowsAgainWhenTheMarkerDriftsOffScreenBeforeTheStepRuns() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange

        // The step was requested with the marker on screen; the layout then settled and the
        // marker is just off screen when the step runs, so nothing would resume the fill.
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        XCTAssertNil(model.scroll)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange, rendered)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))

        let follow = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(follow))
        reportLiveMarker(model, near: true)
        model.endScrolling(follow)
        XCTAssertNil(model.scroll)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange.lowerBound, rendered.lowerBound - 5)
    }

    func testTransientMarkerReportsDoNotRenewTheShortLandingBudget() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        advance(model, in: timeline)

        // The marker crosses the viewport in flight, then the list stops short.
        for _ in 0..<5 {
            let follow = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(follow))
            reportLiveMarker(model, near: true)
            model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
            model.endScrolling(follow)
        }
        advance(model, in: timeline)
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)

        // A settled return resumes the fill and restores its retry budget.
        reportLiveMarker(model, near: true)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange.lowerBound, rendered.lowerBound - 5)
        let fill = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(fill))
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        model.endScrolling(fill)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testMixedDriftAndShortLandingsShareOneRetryBudget() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        advance(model, in: timeline)

        // The first follow settles on screen but drifts before any rows are added.
        let first = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(first))
        reportLiveMarker(model, near: true)
        model.endScrolling(first)
        XCTAssertNil(model.scroll)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        advance(model, in: timeline)
        for _ in 0..<4 {
            let follow = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(follow))
            model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
            model.endScrolling(follow)
        }
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)
    }

    func testProgressAfterCancelingTheLastRetryRenewsTheBudget() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        advance(model, in: timeline)
        for _ in 0..<4 {
            let follow = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(follow))
            model.endScrolling(follow)
        }

        // The fifth request is still queued when the marker reappears.
        XCTAssertNotNil(model.scroll)
        reportLiveMarker(model, near: true)
        model.userScroll(true)
        XCTAssertNil(model.scroll)
        model.userScroll(false)
        advance(model, in: timeline)
        XCTAssertEqual(model.renderedRange.lowerBound, rendered.lowerBound - 5)
        let fill = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(fill))
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        model.endScrolling(fill)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testFillPausesForAReaderWhoScrolledAndResumesOnceTheMarkerIsBackOnScreen() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange

        // The reader touches the list and the marker ends just off screen.
        model.userScroll(true)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        advance(model, in: timeline)
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)

        // Letting go does not pull them down either: the fill waits for the marker.
        model.userScroll(false)
        advance(model, in: timeline)
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)

        // Back on screen, the fill resumes, and a later drift is followed again.
        model.liveMarker(onScreen: true, near: true, generation: model.completedScrollGeneration)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        advance(model, in: timeline)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testAReaderWhoNudgesAwayAfterTheStepWasQueuedIsNotFollowed() async throws {
        let (_, model) = makeTimeline()
        try finishScroll(model)
        // The model queued the next step with the marker on screen. Before it runs the reader
        // drags the list and the marker slips just off screen.
        model.userScroll(true)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        let rendered = model.renderedRange

        for _ in 0..<5 { await Task.yield() }
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)
    }

    func testMarkerPassingThroughTheViewportDuringADragDoesNotResumeFill() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange
        model.userScroll(true)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        reportLiveMarker(model, near: true)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)

        advance(model, in: timeline)
        XCTAssertNil(model.scroll)
        model.userScroll(false)
        model.advanceLiveFill()
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)
    }

    func testDragCancelsAnUndeliveredFillOrRetryEvenAfterRelease() throws {
        for kind in ["fill", "drift", "short"] {
            let (timeline, model) = makeTimeline()
            try finishScroll(model)
            if kind == "drift" {
                model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
            }
            advance(model, in: timeline)
            if kind == "short" {
                let first = try XCTUnwrap(model.scroll)
                XCTAssertTrue(model.beginScrolling(first))
                model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
                model.endScrolling(first)
            }
            let queued = try XCTUnwrap(model.scroll)
            model.userScroll(true)
            XCTAssertNil(model.scroll, kind)
            model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
            model.userScroll(false)
            XCTAssertFalse(model.beginScrolling(queued), kind)
            XCTAssertFalse(model.isScrollPending, kind)
        }
    }

    func testCancelingAFillAppliesTheFarMarkerReportedBeforeTheDrag() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        advance(model, in: timeline)
        XCTAssertNotNil(model.scroll)
        // The sample arrived while delivery was pending. No endScrolling
        // callback or later geometry report will apply it after cancellation.
        reportLiveMarker(model, near: false)
        model.userScroll(true)
        model.userScroll(false)
        XCTAssertFalse(model.isAtLiveEdge)
        model.showLeftLiveEdge()
        XCTAssertTrue(model.showsJump)

        timeline.publish(timeline.items + [row(2_000, live: true)])
        synchronize(model, with: timeline)
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.unseenCount, 1)
    }

    func testDragDoesNotCancelAnExplicitJumpThatReplacedAFill() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        advance(model, in: timeline)
        let fill = try XCTUnwrap(model.scroll)
        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        XCTAssertEqual(jump.destination, .latest)
        model.userScroll(true)
        XCTAssertFalse(model.beginScrolling(fill))
        XCTAssertTrue(model.beginScrolling(jump))
    }

    func testVisibleMarkerWaitsForIdleThenResumesWithoutAnotherSample() async throws {
        let (_, model) = makeTimeline()
        // No earlier idle marker or queued step can cause the fill after release.
        let opening = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(opening))
        model.endScrolling(opening)
        let rendered = model.renderedRange
        model.userScroll(true)
        reportLiveMarker(model, near: true)
        XCTAssertFalse(model.canFillLive)
        model.advanceLiveFill()
        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.renderedRange, rendered)

        model.userScroll(false)
        let deadline = ContinuousClock.now + .seconds(2)
        while model.scroll == nil && ContinuousClock.now < deadline { await Task.yield() }
        XCTAssertEqual(model.renderedRange.lowerBound, rendered.lowerBound - 5)
        let follow = try XCTUnwrap(model.scroll)
        XCTAssertEqual(follow.destination, .follow(animated: false))
        XCTAssertTrue(model.beginScrolling(follow))
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        model.endScrolling(follow)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testOnlyAnUndisturbedFillFollowRetriesAShortLanding() throws {
        for phase in ["idle", "dragging", "released"] {
            let (timeline, model) = makeTimeline()
            try finishScroll(model)
            advance(model, in: timeline)
            let follow = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(follow))
            if phase != "idle" { model.userScroll(true) }
            model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
            if phase == "released" { model.userScroll(false) }
            model.endScrolling(follow)
            XCTAssertEqual(model.scroll?.destination, phase == "idle" ? .follow(animated: false) : nil, phase)
        }
    }

    func testModelAsksForTheNextFillStepOnceTheListIsAtRestWithTheMarkerOnScreen() async throws {
        let (_, model) = makeTimeline()
        try finishScroll(model)
        let rendered = model.renderedRange

        // No view asks for the step here: the model does, on a later turn.
        for _ in 0..<5 { await Task.yield() }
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
        XCTAssertEqual(model.renderedRange, 1_970..<2_000)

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
        XCTAssertEqual(model.mode, .live)
        // An oversized live window is bounded again after the follow settles.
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
        XCTAssertEqual(model.mode, .live, "Keep filling when both ends of the partial list fit")
        XCTAssertNil(model.scroll)

        reportLiveMarker(model, near: false)
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertEqual(model.renderedRange, model.window.range)
        XCTAssertEqual(model.scroll?.destination, .keepPlace(oldest, atTop: true))
    }

    func testOwnSendAtLiveEdgeInGrownLazyWindowTrimsAndReturnsToLive() async throws {
        let (timeline, model) = makeTimeline()
        try await growLazyWindow(model, in: timeline)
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
        XCTAssertEqual(model.renderedRange, 1_986..<2_001)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testBurstAtLiveEdgeStaysLazyUntilAQualifyingArrival() async throws {
        let (timeline, model) = makeTimeline()
        try await growLazyWindow(model, in: timeline)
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
        XCTAssertEqual(model.renderedRange, 2_046..<2_061)
    }

    func testJumpToLatestReentersWhenScrollSettlesWithoutAnotherPublication() async throws {
        for edgeBeforeSettlement in [false, true] {
            let (timeline, model) = makeTimeline()
            try await growLazyWindow(model, in: timeline)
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
            XCTAssertEqual(model.renderedRange, 1_985..<2_000)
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

    func testLiveDestinationCancelsLandingFollow() throws {
        for destination in ["reveal", "unread", "keyboard"] {
            let (timeline, model) = makeTimeline(count: 120)
            let opening = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(opening))
            model.endScrolling(opening) // No marker report yet: still landing.
            let id = timeline.feedIndex.id(at: 110)
            switch destination {
            case "reveal":
                model.synchronize(with: timeline, reveal: id, keepsNewestRowsLive: true)
            case "unread":
                model.synchronize(with: timeline, unread: id, keepsNewestRowsLive: true)
            default:
                model.focus(id, in: timeline.feedIndex)
            }
            let scroll = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(scroll))
            model.endScrolling(scroll)
            reportLiveMarker(model, near: false)
            XCTAssertEqual(model.mode, .live)
            XCTAssertNil(model.scroll, destination)
            XCTAssertFalse(model.isAtLiveEdge, destination)
        }
    }

    func testArrivalsWhileAwayExtendOnlyTheNewestEndWithoutScrolling() throws {
        for count in [51, 500] {
            let (timeline, model) = makeTimeline()
            try finishScroll(model)
            for _ in 0..<27 {
                advance(model, in: timeline)
                try finishScroll(model)
            }
            let oldRange = model.renderedRange
            XCTAssertEqual(oldRange, model.window.range)
            let oldChunks = model.chunks
            reportLiveMarker(model, near: false)

            timeline.publish(timeline.items + (2_000..<(2_000 + count)).map { row($0, live: true) })
            synchronize(model, with: timeline)
            XCTAssertEqual(model.mode, .live)
            XCTAssertEqual(model.renderedRange, oldRange.lowerBound..<(oldRange.upperBound + count))
            XCTAssertEqual(Array(model.chunks.prefix(oldChunks.count)), oldChunks)
            XCTAssertEqual(model.chunks.flatMap(\.rowIDs), Array(timeline.feedIndex.ids[model.renderedRange]))
            XCTAssertNil(model.scroll)
        }
    }

    func testDeferredTargetPreventsReentryBeforeAndAfterLazyStackAppears() async throws {
        for reveal in [true, false] {
            let (timeline, model) = makeTimeline(count: 120)
            try finishScroll(model)
            let id = timeline.feedIndex.id(at: 20)
            func request() {
                model.synchronize(with: timeline, reveal: reveal ? id : nil, unread: reveal ? nil : id,
                                  keepsNewestRowsLive: true)
            }
            request()
            XCTAssertEqual(model.mode, .lazy)
            XCTAssertTrue(model.awaitsLazyStack)
            XCTAssertNil(model.scroll)
            reportLazyMarker(model)
            XCTAssertEqual(model.mode, .lazy)
            await appearLazyStack(model)
            model.setAtLiveEdge(false)
            reportLazyMarker(model)
            XCTAssertEqual(model.mode, .lazy)
            request()
            XCTAssertEqual(model.scroll?.destination, reveal ? .reveal(id) : .unread(id))
        }
    }

    func testMissingKeyboardTargetCancelsWhenLazyScrollIsReleased() async throws {
        let (timeline, model) = makeTimeline(count: 120)
        try finishScroll(model)
        let id = timeline.feedIndex.id(at: 90)
        model.focus(id, in: timeline.feedIndex)
        let pending = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.awaitsLazyStack)
        timeline.publish(timeline.items.filter { $0.presentationID != id })
        synchronize(model, with: timeline)
        await appearLazyStack(model)

        XCTAssertFalse(model.beginScrolling(pending))
        XCTAssertFalse(model.isScrollPending)
    }

    func testEmptyTerminalHistoryPageAllowsReentryWithoutPublication() async throws {
        let (timeline, model) = makeTimeline(count: 3)
        try finishScroll(model)
        let revision = timeline.revision
        model.reachedLiveOlderEnd(
            range: model.renderedRange, revision: revision, generation: model.completedScrollGeneration,
            controlVisible: false, historyActionable: true, explicit: false
        )
        XCTAssertEqual(model.mode, .lazy)
        await appearLazyStack(model)
        XCTAssertTrue(model.historyLoadMustWait())
        try finishScroll(model)
        reportLazyMarker(model)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertTrue(model.takeWaitingHistoryLoad())
        XCTAssertEqual(model.mode, .lazy)
        var history = HistoryState()
        history.hasLoadedLatest = true
        history.isLoading = true
        model.historyStateChanged(history)
        XCTAssertEqual(model.mode, .lazy)
        history.isLoading = false
        history.hasMoreOlder = false
        model.historyStateChanged(history)
        XCTAssertEqual(model.mode, .lazy, "Release the deferred load before replacing its header")
        model.historyLoadFinished(history)
        XCTAssertEqual(timeline.revision, revision)
        XCTAssertEqual(model.mode, .live)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testVisibleHistoryHeaderBlocksReentryAcrossEmptyNonterminalPagesAndFailure() async throws {
        let (timeline, model) = makeTimeline(count: 3)
        try finishScroll(model)
        model.reachedLiveOlderEnd(
            range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
            controlVisible: false, historyActionable: true, explicit: false
        )
        await appearLazyStack(model)
        XCTAssertTrue(model.historyLoadMustWait())
        try finishScroll(model)
        reportLazyMarker(model)
        XCTAssertTrue(model.takeWaitingHistoryLoad())
        var history = HistoryState()
        history.hasLoadedLatest = true
        history.hasMoreOlder = true
        model.lazyHistoryHeaderVisibility(true, state: history, generation: model.completedScrollGeneration)
        let revision = timeline.revision
        for page in 0..<3 {
            history.isLoading = true
            model.historyStateChanged(history)
            history.isLoading = false
            history.olderCursor = "before-\(page)"
            model.historyStateChanged(history)
            model.historyLoadFinished(history)
            XCTAssertEqual(model.mode, .lazy)
            model.lazyHistoryHeaderVisibility(true, state: history, generation: model.completedScrollGeneration)
            XCTAssertEqual(model.mode, .lazy)
            XCTAssertEqual(timeline.revision, revision)
            XCTAssertFalse(model.takeWaitingHistoryLoad(), "No automatic next page")
        }
        history.failed = true
        model.historyStateChanged(history)
        model.historyLoadFinished(history)
        var reacted = timeline.items
        reacted[2].reactions = [ReactionGroup(emoji: "👍", count: 1, includesMine: false, reactors: ["bob"])]
        timeline.publish(reacted)
        synchronize(model, with: timeline)
        XCTAssertEqual(model.mode, .lazy)
        XCTAssertFalse(model.takeWaitingHistoryLoad(), "A failed load needs an explicit retry")
        model.lazyHistoryHeaderVisibility(false, state: history, generation: model.completedScrollGeneration)
        XCTAssertEqual(model.mode, .live)
    }

    func testInitialLazyHeaderAppearanceBlocksReentryUntilItsVisibilityIsKnown() throws {
        let timeline = ConversationTimeline(conversation: roomConversation)
        timeline.publish((0..<3).map { row($0) })
        let model = TimelineWindowModel()
        model.synchronize(with: timeline, reveal: timeline.feedIndex.id(at: 1), keepsNewestRowsLive: true)
        var history = HistoryState()
        history.hasLoadedLatest = true
        model.lazyHistoryHeaderAppeared(history)
        try finishScroll(model)
        reportLazyMarker(model)
        XCTAssertEqual(model.mode, .lazy)
        model.lazyHistoryHeaderVisibility(true, state: history, generation: model.completedScrollGeneration)
        XCTAssertEqual(model.mode, .lazy)
        model.lazyHistoryHeaderVisibility(false, state: history, generation: model.completedScrollGeneration)
        XCTAssertEqual(model.mode, .live)
    }

    func testFailedLiveHistoryHeaderDefersRetryOnlyOnExplicitActivation() async throws {
        for explicit in [false, true] {
            let (timeline, model) = makeTimeline(count: 3)
            try finishScroll(model)
            model.reachedLiveOlderEnd(
                range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
                controlVisible: false, historyActionable: true, explicit: explicit, historyFailed: true
            )
            XCTAssertEqual(model.mode, .lazy)
            await appearLazyStack(model)
            try finishScroll(model)
            reportLazyMarker(model)
            XCTAssertEqual(model.mode, .lazy)
            XCTAssertEqual(model.takeWaitingHistoryLoad(), explicit)
        }
    }

    func testShortRoomHeaderReevaluatesWhenLandingReadinessChanges() throws {
        for headerFirst in [false, true] {
            let (timeline, model) = makeTimeline(count: 3)
            let opening = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(opening))
            model.endScrolling(opening)
            func reportHeader() {
                model.reachedLiveOlderEnd(
                    range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
                    controlVisible: false, historyActionable: true, explicit: false
                )
            }
            XCTAssertFalse(model.liveEndsReady)
            if headerFirst {
                reportHeader()
                XCTAssertEqual(model.mode, .live)
            }
            let update = model.scrollUpdate
            reportLiveMarker(model, near: true)
            XCTAssertTrue(model.liveEndsReady)
            XCTAssertGreaterThan(model.scrollUpdate, update)
            // Readiness is part of the header sample, even when its geometry did not change.
            reportHeader()
            XCTAssertEqual(model.mode, .lazy)
        }
    }

    func testClearingHistoryWaitWhenHeaderDisappearsAllowsReentry() async throws {
        let (timeline, model) = makeTimeline(count: 3)
        try finishScroll(model)
        model.reachedLiveOlderEnd(
            range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
            controlVisible: false, historyActionable: true, explicit: false
        )
        await appearLazyStack(model)
        XCTAssertTrue(model.historyLoadMustWait())
        try finishScroll(model)
        reportLazyMarker(model)
        XCTAssertEqual(model.mode, .lazy)
        model.historyHeaderDisappeared()
        XCTAssertEqual(model.mode, .live)
    }

    func testOlderControlSwitchesWhenMarkerIsNearButFillIsPaused() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        model.liveMarker(onScreen: false, near: true, generation: model.completedScrollGeneration)
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.canFillLive)

        // With a tall viewport the reader can reach the older end without getting
        // outside the 48-point near-edge band. The rest must still be reachable.
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .lazy)
    }

    func testOlderControlActivationStillSwitchesDuringPinnedFill() throws {
        let (timeline, model) = makeTimeline()
        try finishScroll(model)
        XCTAssertTrue(model.canFillLive)
        model.reachedLiveOlderEnd(
            range: model.renderedRange, revision: timeline.revision, generation: model.completedScrollGeneration,
            controlVisible: true, historyActionable: false, explicit: true
        )
        XCTAssertEqual(model.mode, .lazy)
    }

    private func appearLazyStack(_ model: TimelineWindowModel) async {
        model.lazyStackAppeared()
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            DispatchQueue.main.async { continuation.resume() }
        }
        XCTAssertFalse(model.awaitsLazyStack)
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

    private func growLazyWindow(_ model: TimelineWindowModel, in timeline: ConversationTimeline) async throws {
        try finishScroll(model)
        reportLiveMarker(model, near: false)
        reportOlderControl(model, in: timeline)
        XCTAssertEqual(model.mode, .lazy)
        await appearLazyStack(model)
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
