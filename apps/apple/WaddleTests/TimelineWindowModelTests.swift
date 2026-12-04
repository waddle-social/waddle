import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineWindowModelTests: XCTestCase {
    func testLiveArrivalTrimsAGrownWindowWhileTheMarkerIsVisible() {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        XCTAssertEqual(model.window.range, 2..<12)

        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline)

        XCTAssertEqual(model.window.range, 6..<13)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testArrivalAwayFromTheMarkerKeepsTheGrownWindow() {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        reportLiveEdge(false, to: model)

        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline)

        XCTAssertEqual(model.window.range, 2..<13)
        XCTAssertEqual(model.unseenCount, 1)
        XCTAssertTrue(model.showsJump)
        XCTAssertNil(model.scroll)
    }

    func testFocusPreventsTrimmingAndCountsAnArrivalAtTheLiveEdge() {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        let focused = timeline.feedIndex.id(at: 6)

        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline, protecting: focused)

        XCTAssertEqual(model.window.range, 2..<13)
        XCTAssertEqual(model.unseenCount, 1)
        XCTAssertNil(model.scroll)
    }

    func testLeavingTheExactMarkerImmediatelyStopsTrimmingButKeepsFollowing() {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        reportMarker(false, to: model)

        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline)

        XCTAssertEqual(model.window.range, 2..<13)
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.showsJump)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testQueuedAndInFlightScrollsPreventTrimmingAndGrowing() throws {
        for inFlight in [false, true] {
            let (timeline, model) = makeTimeline()
            model.grow(in: timeline.feedIndex)
            let pending = try XCTUnwrap(model.scroll)
            if inFlight { XCTAssertTrue(model.beginScrolling(pending)) }

            // Both operations would change the range if the pending-scroll guard were gone.
            reportMarker(true, to: model)
            XCTAssertTrue(model.isMarkerOnScreen)
            model.grow(in: timeline.feedIndex)
            XCTAssertEqual(model.window.range, 2..<12, "In flight: \(inFlight)")

            timeline.publish(timeline.items + [row(12, live: true)])
            model.synchronize(with: timeline)
            XCTAssertEqual(model.window.range, 2..<13, "In flight: \(inFlight)")
            XCTAssertEqual(model.scroll, inFlight ? nil : pending)
            XCTAssertTrue(model.isScrollPending)
        }
    }

    func testEditsReactionsAndTombstonesDoNotTrimAGrownWindowAtTheLiveEdge() throws {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        let range = model.window.range
        let original = try XCTUnwrap(timeline.items.last)
        var edited = original
        edited.body = "Edited body"
        edited.isEdited = true
        var reacted = edited
        reacted.reactions = [ReactionGroup(emoji: "👍", count: 1, includesMine: false, reactors: ["bob"])]
        var retracted = reacted
        retracted.tombstone = .retracted
        let prefix = timeline.items.dropLast()

        for replacement in [edited, reacted, retracted] {
            timeline.publish(Array(prefix) + [replacement])
            model.synchronize(with: timeline)
            XCTAssertEqual(model.window.range, range)
            XCTAssertEqual(model.unseenCount, 0)
            XCTAssertNil(model.scroll)
        }
    }

    func testCatchUpArchiveDoesNotTrimAtTheLiveEdge() {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)

        timeline.publish(timeline.items + [row(12)])
        model.synchronize(with: timeline)

        XCTAssertEqual(model.window.range, 2..<13)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
    }

    func testFirstNonemptyPublicationScrollsToTheLiveEdge() {
        let timeline = ConversationTimeline(conversation: roomConversation)
        let model = TimelineWindowModel(sizes: sizes)
        XCTAssertTrue(model.isAtLiveEdge)
        model.synchronize(with: timeline)
        XCTAssertNil(model.scroll)

        timeline.publish([row(0)])
        model.synchronize(with: timeline)

        XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.showsJump)
    }

    func testArrivalsReplaceQueuedAndInFlightFollowsWithoutCountingOrTrimming() throws {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        reportMarker(false, to: model)

        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline)
        let first = try XCTUnwrap(model.scroll)

        timeline.publish(timeline.items + [row(13, live: true)])
        model.synchronize(with: timeline)
        let second = try XCTUnwrap(model.scroll)
        XCTAssertFalse(model.beginScrolling(first))
        XCTAssertTrue(model.beginScrolling(second))

        timeline.publish(timeline.items + [row(14, live: true)])
        model.synchronize(with: timeline)
        let third = try XCTUnwrap(model.scroll)
        XCTAssertEqual([first.destination, second.destination, third.destination],
                       Array(repeating: .follow(animated: false), count: 3))
        XCTAssertGreaterThan(third.generation, second.generation)
        XCTAssertEqual(model.window.range, 2..<15)
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.showsJump)
        XCTAssertEqual(model.unseenCount, 0)
    }

    func testAnArrivalAfterTheReaderLeftDuringAFollowIsCountedNotFollowed() throws {
        let (timeline, model) = makeTimeline(newestFirst: true)
        reportMarker(false, to: model)
        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline)
        let follow = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(follow))
        model.setAtLiveEdge(false)
        model.showLeftLiveEdge()

        timeline.publish(timeline.items + [row(13, live: true)])
        model.synchronize(with: timeline)

        XCTAssertNil(model.scroll)
        XCTAssertEqual(model.unseenCount, 1)
        XCTAssertTrue(model.showsJump)
    }

    func testAnUnreadAnchorPublishedAfterARevealFinishedDoesNotScroll() throws {
        let (timeline, model) = makeTimeline()
        let target = timeline.feedIndex.id(at: 3)
        model.synchronize(with: timeline, reveal: target)
        let reveal = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(reveal))
        model.endScrolling(reveal)

        model.synchronize(with: timeline, unread: timeline.feedIndex.id(at: 8))

        XCTAssertNil(model.scroll)
    }

    func testUnseenCountsOnlyNewUnreadRowsAfterThePreviousNewest() {
        let (timeline, model) = makeTimeline()
        reportLiveEdge(false, to: model)
        let before = timeline.items
        let arrivals = [
            row(12, live: true), row(13), row(14, mine: true),
            row(15, call: true), row(16, tombstone: .retracted),
        ]
        let history = [row(-2), row(-1, live: true)] + before
        timeline.publish(history + arrivals)
        model.synchronize(with: timeline)

        XCTAssertEqual(model.unseenCount, 2)
        XCTAssertNil(model.scroll)

        timeline.publish(history + arrivals.suffix(1) + arrivals.dropLast())
        model.synchronize(with: timeline)
        XCTAssertEqual(model.unseenCount, 2)

        reportLiveEdge(true, to: model)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertFalse(model.showsJump)
    }

    func testOwnSendJumpsWithoutFocusEvenWhenThereIsANewerReply() {
        for hasFocus in [false, true] {
            let (timeline, model) = makeTimeline(newestFirst: true)
            model.grow(in: timeline.feedIndex)
            reportLiveEdge(false, to: model)
            let focused = hasFocus ? timeline.feedIndex.id(at: 5) : nil

            timeline.publish(timeline.items + [row(12, live: true, mine: true), row(13, live: true)])
            model.synchronize(with: timeline, protecting: focused)

            XCTAssertEqual(model.window.range, hasFocus ? 2..<14 : 8..<14)
            XCTAssertEqual(model.unseenCount, hasFocus ? 1 : 0)
            XCTAssertEqual(model.scroll?.destination, hasFocus ? nil : .latest)
        }
    }

    func testOwnSendDoesNotSupersedeAQueuedOrInFlightReveal() throws {
        for inFlight in [false, true] {
            let (timeline, model) = makeTimeline()
            reportLiveEdge(false, to: model)
            let target = timeline.feedIndex.id(at: 5)
            model.synchronize(with: timeline, reveal: target)
            let reveal = try XCTUnwrap(model.scroll)
            XCTAssertEqual(reveal.destination, .reveal(target))
            if inFlight { XCTAssertTrue(model.beginScrolling(reveal)) }

            timeline.publish(timeline.items + [row(12, live: true, mine: true)])
            model.synchronize(with: timeline, reveal: inFlight ? nil : target)

            XCTAssertEqual(model.window.range, 2..<13)
            XCTAssertEqual(model.scroll, inFlight ? nil : reveal)
            XCTAssertTrue(model.isScrollPending)
            XCTAssertEqual(model.unseenCount, 0)
        }
    }

    func testRevealIncludesTheTargetAndSupersedesTheUnreadAnchor() throws {
        let (timeline, model) = makeTimeline()
        let unread = timeline.feedIndex.id(at: 7)
        let reveal = timeline.feedIndex.id(at: 5)
        model.synchronize(with: timeline, unread: unread)
        let firstScroll = try XCTUnwrap(model.scroll)
        XCTAssertEqual(firstScroll.destination, .unread(unread))
        XCTAssertEqual(model.window.range, 4..<12)

        model.synchronize(with: timeline, reveal: reveal, unread: unread)
        let secondScroll = try XCTUnwrap(model.scroll)
        XCTAssertEqual(secondScroll.destination, .reveal(reveal))
        XCTAssertEqual(model.window.range, 2..<12)
        XCTAssertFalse(model.beginScrolling(firstScroll))
        XCTAssertTrue(model.beginScrolling(secondScroll))
        model.endScrolling(secondScroll)

        model.synchronize(with: timeline, unread: unread)
        XCTAssertNil(model.scroll)
    }

    func testExplicitJumpSupersedesAQueuedOrInFlightReveal() throws {
        for inFlight in [false, true] {
            let (timeline, model) = makeTimeline()
            let target = timeline.feedIndex.id(at: 5)
            model.synchronize(with: timeline, reveal: target)
            let reveal = try XCTUnwrap(model.scroll)
            if inFlight { XCTAssertTrue(model.beginScrolling(reveal)) }

            model.jumpToLatest(in: timeline.feedIndex)

            XCTAssertEqual(model.scroll?.destination, .latest)
            XCTAssertEqual(model.window.range, 6..<12)
            XCTAssertFalse(model.beginScrolling(reveal))
        }
    }

    func testUnreadAnchorIsConsumedDuringAQueuedOrInFlightReveal() throws {
        for inFlight in [false, true] {
            let (timeline, model) = makeTimeline()
            let target = timeline.feedIndex.id(at: 5)
            let anchor = timeline.feedIndex.id(at: 1)
            model.synchronize(with: timeline, reveal: target)
            let reveal = try XCTUnwrap(model.scroll)
            if inFlight { XCTAssertTrue(model.beginScrolling(reveal)) }

            // The reveal can still own the scroll after the request has been cleared.
            model.synchronize(with: timeline, unread: anchor)
            XCTAssertEqual(model.scroll, inFlight ? nil : reveal)
            XCTAssertEqual(model.window.range, 2..<12)
            if !inFlight { XCTAssertTrue(model.beginScrolling(reveal)) }
            model.endScrolling(reveal)
            model.synchronize(with: timeline, unread: anchor)
            XCTAssertNil(model.scroll)
            XCTAssertEqual(model.window.range, 2..<12)
        }
    }

    func testRevealCompletionRetriesOnlyTheLastKeyboardTargetAndOnlyIfStillFocused() throws {
        let focusedPositions: [Int?] = [nil, 11, 10]
        for focusedPosition in focusedPositions {
            let (timeline, model) = makeTimeline()
            let target = timeline.feedIndex.id(at: 5)
            let first = timeline.feedIndex.id(at: 11)
            let last = timeline.feedIndex.id(at: 10)
            model.synchronize(with: timeline, reveal: target)
            let reveal = try XCTUnwrap(model.scroll)
            model.focus(first, in: timeline.feedIndex)
            XCTAssertEqual(model.scroll, reveal)
            XCTAssertTrue(model.beginScrolling(reveal))
            model.focus(last, in: timeline.feedIndex)
            XCTAssertNil(model.scroll)

            let focused = focusedPosition.map { timeline.feedIndex.id(at: $0) }
            model.endScrolling(reveal, focused: focused)
            XCTAssertEqual(model.scroll?.destination, focused == last ? .keyboard(last) : nil)
        }
    }

    func testRevealWinsWhenAnOwnSendLandsInTheSamePublication() {
        let (timeline, model) = makeTimeline()
        reportLiveEdge(false, to: model)
        let target = timeline.feedIndex.id(at: 5)

        timeline.publish(timeline.items + [row(12, live: true, mine: true)])
        model.synchronize(with: timeline, reveal: target)

        XCTAssertEqual(model.window.range, 2..<13)
        XCTAssertEqual(model.scroll?.destination, .reveal(target))
        XCTAssertEqual(model.unseenCount, 0)
    }

    func testNewerRevealSupersedesAnUnreadScrollAndBothCompletionsAreObserved() throws {
        let (timeline, model) = makeTimeline()
        let unread = timeline.feedIndex.id(at: 7)
        let reveal = timeline.feedIndex.id(at: 8)
        model.synchronize(with: timeline, unread: unread)
        let first = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(first))
        model.synchronize(with: timeline, reveal: reveal, unread: unread)
        let second = try XCTUnwrap(model.scroll)
        XCTAssertEqual(second.destination, .reveal(reveal))
        XCTAssertTrue(model.beginScrolling(second))

        model.endScrolling(second)
        let intermediateGeneration = model.completedScrollGeneration
        XCTAssertTrue(model.isScrollPending)
        XCTAssertTrue(model.isAtLiveEdge)

        model.endScrolling(first)
        XCTAssertGreaterThan(model.completedScrollGeneration, intermediateGeneration)
        XCTAssertFalse(model.isScrollPending)
        XCTAssertTrue(model.isAtLiveEdge)
    }

    func testMissingRevealLeavesTheWindowAndItsQueuedKeepPlaceAlone() {
        let (timeline, model) = makeTimeline()
        model.grow(in: timeline.feedIndex)
        let keepPlace = model.scroll
        XCTAssertNotNil(keepPlace)
        let target = row(-1)
        model.synchronize(with: timeline, reveal: target.presentationID)

        XCTAssertEqual(model.window.range, 2..<12)
        XCTAssertEqual(model.scroll, keepPlace)

        timeline.publish([target] + timeline.items)
        model.synchronize(with: timeline, reveal: target.presentationID)
        XCTAssertEqual(model.window.range, 3..<13)
        XCTAssertEqual(model.scroll, keepPlace)
    }

    func testQueuedScrollsKeepTheLiveEdgeSignalAndPillState() {
        let (timeline, model) = makeTimeline()
        let target = timeline.feedIndex.id(at: 11)

        model.synchronize(with: timeline, unread: target)
        XCTAssertEqual(model.scroll?.destination, .unread(target))
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.showsJump)

        model.synchronize(with: timeline, reveal: target)
        XCTAssertEqual(model.scroll?.destination, .reveal(target))
        XCTAssertTrue(model.isAtLiveEdge)
        XCTAssertFalse(model.showsJump)

        let (otherTimeline, otherModel) = makeTimeline()
        otherModel.focus(target, in: otherTimeline.feedIndex)
        XCTAssertEqual(otherModel.scroll?.destination, .keyboard(target))
        XCTAssertTrue(otherModel.isAtLiveEdge)
        XCTAssertFalse(otherModel.showsJump)
    }

    func testRevealNeedsAFreshExactMarkerReportBeforeTrimming() throws {
        for reportsFreshGeometry in [false, true] {
            let (timeline, model) = makeTimeline(newestFirst: true)
            model.grow(in: timeline.feedIndex)
            let previousGeneration = model.completedScrollGeneration
            let target = timeline.feedIndex.id(at: 11)
            XCTAssertTrue(model.isMarkerOnScreen)
            model.synchronize(with: timeline, reveal: target)
            XCTAssertFalse(model.isMarkerOnScreen)
            let scroll = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(scroll))
            reportMarker(true, to: model)
            model.endScrolling(scroll)
            XCTAssertFalse(model.isMarkerOnScreen)
            XCTAssertNotEqual(model.completedScrollGeneration, previousGeneration)
            model.setMarkerOnScreen(true, generation: previousGeneration)
            if reportsFreshGeometry { reportMarker(true, to: model) }

            timeline.publish(timeline.items + [row(12, live: true)])
            model.synchronize(with: timeline)
            XCTAssertEqual(model.window.range, (reportsFreshGeometry ? 6 : 2)..<13)
            XCTAssertEqual(model.unseenCount, 0)
            XCTAssertFalse(model.showsJump)
            XCTAssertEqual(model.scroll?.destination, .follow(animated: false))
        }
    }

    func testOnlyChatOrderKeepsTheFormerFirstRowAtTheTopAfterGrowing() {
        for newestFirst in [false, true] {
            let (timeline, model) = makeTimeline(newestFirst: newestFirst)
            let formerFirst = timeline.feedIndex.id(at: 6)
            model.grow(in: timeline.feedIndex)

            XCTAssertEqual(model.window.range, 2..<12)
            XCTAssertEqual(model.scroll?.destination, newestFirst ? nil : .keepPlace(formerFirst, atTop: true))
        }
    }

    func testOlderPageKeepsPlaceOnlyInChatOrderAtTheLoadedStartAwayFromLive() {
        for (newestFirst, count, atLiveEdge) in [
            (false, 6, false), (true, 6, false), (false, 12, false), (false, 6, true),
        ] {
            let (timeline, model) = makeTimeline(count: count, newestFirst: newestFirst)
            reportLiveEdge(atLiveEdge, to: model)
            let first = timeline.feedIndex.id(at: 0)

            timeline.publish(((-4)..<0).map { row($0) } + timeline.items)
            model.synchronize(with: timeline)

            let expectsKeepPlace = !newestFirst && count == 6 && !atLiveEdge
            XCTAssertEqual(model.window.range, (count == 6 ? 0 : 10)..<(count + 4))
            XCTAssertEqual(model.scroll?.destination, expectsKeepPlace ? .keepPlace(first, atTop: true) : nil)
            XCTAssertEqual(model.unseenCount, 0)
        }
    }

    func testOlderPagePrefersTheFocusedRowOverTheFormerFirstRow() {
        let (timeline, model) = makeTimeline(count: 6)
        let focused = timeline.feedIndex.id(at: 5)
        reportLiveEdge(false, to: model)

        timeline.publish([row(-1)] + timeline.items)
        model.synchronize(with: timeline, protecting: focused)

        XCTAssertEqual(model.scroll?.destination, .keepPlace(focused, atTop: false))
    }

    func testOlderPageLeavesAnInFlightKeyboardScrollAlone() throws {
        let (timeline, model) = makeTimeline(count: 6)
        let focused = timeline.feedIndex.id(at: 5)
        model.focus(focused, in: timeline.feedIndex)
        let scroll = try XCTUnwrap(model.scroll)
        XCTAssertEqual(scroll.destination, .keyboard(focused))
        XCTAssertTrue(model.beginScrolling(scroll))
        reportLiveEdge(false, to: model)

        timeline.publish([row(-1)] + timeline.items)
        model.synchronize(with: timeline, protecting: focused)

        XCTAssertEqual(model.window.range, 0..<7)
        XCTAssertNil(model.scroll)
        XCTAssertTrue(model.isScrollPending)
    }

    func testJumpTrimsTheSuffixAndClearsUnseen() {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        reportLiveEdge(false, to: model)
        timeline.publish(timeline.items + [row(12, live: true)])
        model.synchronize(with: timeline)
        XCTAssertEqual(model.unseenCount, 1)

        model.jumpToLatest(in: timeline.feedIndex)

        XCTAssertEqual(model.window.range, 7..<13)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.scroll?.destination, .latest)
    }

    func testAfterAJumpOnlyAPressGrowsUntilTheLiveEdgeIsReached() throws {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        reportLiveEdge(false, to: model)
        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(jump))
        model.endScrolling(jump)
        let trimmed = model.window.range

        // The trimmed list can rest with the button on screen before the scroll arrives.
        model.grow(in: timeline.feedIndex)
        XCTAssertEqual(model.window.range, trimmed)

        reportLiveEdge(true, to: model)
        reportLiveEdge(false, to: model)
        model.grow(in: timeline.feedIndex)
        XCTAssertLessThan(model.window.range.lowerBound, trimmed.lowerBound)

        model.jumpToLatest(in: timeline.feedIndex)
        let second = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(second))
        model.endScrolling(second)
        model.grow(in: timeline.feedIndex, explicit: true)
        XCTAssertLessThan(model.window.range.lowerBound, trimmed.lowerBound)
    }

    func testLeavingTheOlderButtonOrSchedulingAnotherDestinationRestoresGrowthAfterAJump() throws {
        for leavesButton in [false, true] {
            let (timeline, model) = makeTimeline(newestFirst: true)
            reportLiveEdge(false, to: model)
            model.jumpToLatest(in: timeline.feedIndex)
            let jump = try XCTUnwrap(model.scroll)
            XCTAssertTrue(model.beginScrolling(jump))
            model.endScrolling(jump)

            if leavesButton {
                model.olderButtonLeftViewport()
            } else {
                let newest = timeline.feedIndex.id(at: 11)
                model.focus(newest, in: timeline.feedIndex)
                let keyboard = try XCTUnwrap(model.scroll)
                XCTAssertTrue(model.beginScrolling(keyboard))
                model.endScrolling(keyboard)
            }
            model.grow(in: timeline.feedIndex)
            XCTAssertEqual(model.window.range, 2..<12)
        }
    }

    func testKeyboardCannotReplaceAQueuedOrInFlightJump() throws {
        let (timeline, model) = makeTimeline(newestFirst: true)
        model.grow(in: timeline.feedIndex)
        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        let oldestAfterTrim = timeline.feedIndex.id(at: model.window.range.lowerBound)

        model.focus(oldestAfterTrim, in: timeline.feedIndex)
        XCTAssertEqual(model.scroll, jump)
        XCTAssertTrue(model.beginScrolling(jump))

        model.focus(oldestAfterTrim, in: timeline.feedIndex)
        XCTAssertNil(model.scroll)
        model.endScrolling(jump, focused: oldestAfterTrim)
        XCTAssertFalse(model.isScrollPending)
    }

    #if os(macOS)
    func testMovingBeyondTheWindowDuringARevealDefersTheKeyboardScroll() throws {
        let (timeline, model) = makeTimeline()
        let target = timeline.feedIndex.id(at: 9)
        model.synchronize(with: timeline, reveal: target)
        let reveal = try XCTUnwrap(model.scroll)
        XCTAssertTrue(model.beginScrolling(reveal))

        let move = try XCTUnwrap(model.moveFocus(in: timeline))
        XCTAssertEqual(move.id, timeline.feedIndex.id(at: 5))
        XCTAssertTrue(move.rows.contains(move.id))
        XCTAssertNil(model.scroll)

        model.endScrolling(reveal, focused: move.id)
        XCTAssertEqual(model.scroll?.destination, .keyboard(move.id))
    }

    func testEitherFirstArrowIncludesTheNewestEligibleRowFromAnAllCallSuffix() {
        let directions: [MessageFocus.Direction] = [.up, .down]
        for newestFirst in [false, true] {
            for direction in directions {
                let timeline = ConversationTimeline(conversation: roomConversation)
                let message = row(0)
                timeline.publish([message] + (1..<13).map { row($0, call: true) })
                let model = TimelineWindowModel(sizes: sizes, newestFirst: newestFirst)
                model.synchronize(with: timeline)
                XCTAssertEqual(model.window.range, 7..<13)
                let keyboardRows = timeline.feedItems(in: model.window.range).compactMap { MessageFocus.rowID(for: $0) }
                XCTAssertTrue(keyboardRows.isEmpty)

                var focus = MessageFocus()
                focus.update(rows: keyboardRows, newestFirst: newestFirst)
                XCTAssertTrue(focus.move(direction) { model.moveFocus(in: timeline) })
                XCTAssertEqual(focus.id, message.presentationID)
                XCTAssertEqual(model.window.range, 0..<13)
                XCTAssertEqual(model.scroll?.destination, .keyboard(message.presentationID))
            }
        }
    }
    #endif

    private let sizes = TimelineWindow.Sizes(size: 6, step: 2, growStep: 4)

    private func reportLiveEdge(_ visible: Bool, to model: TimelineWindowModel) {
        model.setAtLiveEdge(visible)
        if !visible { model.showLeftLiveEdge() }
        reportMarker(visible, to: model)
    }

    private func reportMarker(_ visible: Bool, to model: TimelineWindowModel) {
        model.setMarkerOnScreen(visible, generation: model.completedScrollGeneration)
    }

    private func makeTimeline(count: Int = 12, newestFirst: Bool = false) -> (ConversationTimeline, TimelineWindowModel) {
        let timeline = ConversationTimeline(conversation: roomConversation)
        timeline.publish((0..<count).map { row($0) })
        let model = TimelineWindowModel(sizes: sizes, newestFirst: newestFirst)
        model.synchronize(with: timeline)
        if let initial = model.scroll, model.beginScrolling(initial) { model.endScrolling(initial) }
        reportMarker(count > 0, to: model)
        return (timeline, model)
    }

    private func row(
        _ index: Int, live: Bool = false, mine: Bool = false, call: Bool = false, tombstone: Tombstone? = nil
    ) -> TimelineItem {
        let id = "window-\(index)"
        var message = roomMessage(
            id, from: mine ? me.nick : "bob", stanzaID: id, at: date(Double(index)),
            source: live ? .live : .archive(mamID: id)
        )
        if call {
            message.from = jid(room.description)
            message.thread = id
            message.callThread = CallThreadAnchor(kind: .room, hasVideo: false)
        }
        return TimelineItem(
            id: id, presentationID: id, conversation: roomConversation, isMine: mine,
            message: message, body: id, tombstone: tombstone
        )
    }
}
