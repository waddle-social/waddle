#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineWindowHostedTests: XCTestCase {
    func testChatOrderGrowsToTheHistoryHeaderAndFollowsAnArrival() throws {
        try checkLoadedHistory(order: .chat)
    }

    func testSocialOrderGrowsToTheHistoryHeaderAndFollowsAnArrival() throws {
        try checkLoadedHistory(order: .social)
    }

    private func checkLoadedHistory(order: Preferences.MessageOrder) throws {
        try withRoom(order: order, hasOlderArchive: true) { room in
            let initial = try XCTUnwrap(room.state)
            XCTAssertEqual(initial.range, 1_850..<2_000)
            XCTAssertEqual(initial.entryCount, 150)
            XCTAssertFalse(initial.reachesOldest)
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty)

            // Let the lazy stack lay out its older end before placing the button at the boundary.
            room.scroll(to: room.olderEdge, inset: room.scrollView.contentView.bounds.height / 3)
            XCTAssertTrue(room.settle { true })
            room.scroll(to: room.olderEdge)
            try room.finishGrow(from: initial.range)
            XCTAssertEqual(room.state?.range, 1_700..<2_000)
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty)

            if order == .chat {
                let previousFirst = room.timeline.feedIndex.id(at: initial.range.lowerBound)
                let frame = try XCTUnwrap(room.frame(of: previousFirst))
                XCTAssertEqual(frame.top, 0, accuracy: 1)
            } else {
                // Older rows go in below the reader: every row that stays on screen stays put.
                let before = room.render.framesBeforeRangeChange
                let kept = room.rowFrames.compactMap { now in before.first { $0.id == now.id }.map { ($0, now) } }
                XCTAssertFalse(kept.isEmpty)
                for (was, now) in kept { XCTAssertEqual(now.top, was.top, accuracy: 1) }
            }

            try room.growToOldest()
            room.requestOlderPage()
            XCTAssertEqual(room.sample.port.historyRequests.map(\.1), ["before-performance-room"])
            XCTAssertTrue(room.settle { !room.history.isLoading })

            room.returnToLiveEdge()
            room.ingestArrival()
            room.rest()
            XCTAssertTrue(room.settle {
                room.state?.range == 1_850..<2_001 && room.state?.isAtLiveEdge == true && room.newestIsVisible
            })
            XCTAssertEqual(room.state?.entryCount, 151)
            XCTAssertEqual(room.state?.unseenCount, 0)
        }
    }

    func testJumpToLatestFromSixHundredRowsUpInChatOrder() throws { try checkJumpToLatestFromSixHundredRowsUp(order: .chat) }

    func testJumpToLatestFromSixHundredRowsUpInSocialOrder() throws { try checkJumpToLatestFromSixHundredRowsUp(order: .social) }

    private func checkJumpToLatestFromSixHundredRowsUp(order: Preferences.MessageOrder) throws {
        do {
            try withRoom(order: order) { room in
                for _ in 0..<4 { try room.grow() }
                try room.reveal(position: 1_399)
                XCTAssertFalse(room.newestIsVisible)
                XCTAssertEqual(room.state?.showsJump, true)

                let jump = try XCTUnwrap(room.render.jump)
                jump()
                room.rest()
                XCTAssertTrue(room.settle {
                    room.state?.range == 1_850..<2_000 && room.state?.isAtLiveEdge == true
                        && room.state?.showsJump == false && room.newestIsVisible
                })
                XCTAssertEqual(room.state?.entryCount, 150)

                room.ingestArrival()
                room.rest()
                XCTAssertTrue(room.settle { room.state?.range == 1_850..<2_001 && room.newestIsVisible })
                XCTAssertEqual(room.state?.isAtLiveEdge, true)
                XCTAssertEqual(room.state?.showsJump, false)
                XCTAssertEqual(room.state?.unseenCount, 0)
            }
        }
    }

    func testArrowAtTheLiveEdgeDoesNotShowTheJumpPillInChatOrder() throws { try checkArrowAtTheLiveEdgeDoesNotShowTheJumpPill(order: .chat) }

    func testArrowAtTheLiveEdgeDoesNotShowTheJumpPillInSocialOrder() throws { try checkArrowAtTheLiveEdgeDoesNotShowTheJumpPill(order: .social) }

    private func checkArrowAtTheLiveEdgeDoesNotShowTheJumpPill(order: Preferences.MessageOrder) throws {
        do {
            try withRoom(order: order) { room in
                let composer = try XCTUnwrap(room.composer(in: room.content))
                let window = try XCTUnwrap(room.content.window)
                window.makeKey()
                XCTAssertTrue(window.makeFirstResponder(composer))
                XCTAssertTrue(room.settle { room.state?.isAtLiveEdge == true && room.newestIsVisible })
                let firstRender = room.render.states.count
                let firstScroll = room.render.scrolls.count

                try room.pressArrow(toward: .top, in: window)
                let newest = try XCTUnwrap(room.timeline.feedIndex.ids.last)
                XCTAssertTrue(room.settle {
                    room.render.scrolls.dropFirst(firstScroll).contains(.keyboard(newest))
                        && window.firstResponder !== composer && window.firstResponder !== window
                })
                room.rest()
                XCTAssertTrue(room.newestIsVisible)
                XCTAssertEqual(room.state?.isAtLiveEdge, true)
                XCTAssertEqual(room.state?.showsJump, false)
                XCTAssertTrue(room.render.states.dropFirst(firstRender).allSatisfy { $0.isAtLiveEdge && !$0.showsJump })
            }
        }
    }

    func testArrivalIsFollowedFromJustShortOfTheLiveEdgeInChatOrder() throws { try checkArrivalIsFollowedFromJustShortOfTheLiveEdge(order: .chat) }

    func testArrivalIsFollowedFromJustShortOfTheLiveEdgeInSocialOrder() throws { try checkArrivalIsFollowedFromJustShortOfTheLiveEdge(order: .social) }

    private func checkArrivalIsFollowedFromJustShortOfTheLiveEdge(order: Preferences.MessageOrder) throws {
        do {
            try withRoom(order: order) { room in
                // Half a screen away the lazy marker is gone, as on `main`: that reader is away.
                room.scroll(to: room.liveEdge, inset: 40)
                XCTAssertTrue(room.settle { true })
                XCTAssertEqual(room.state?.isAtLiveEdge, true)
                let firstScroll = room.render.scrolls.count

                room.ingestArrival()
                room.rest()
                XCTAssertTrue(room.settle { room.state?.range == 1_850..<2_001 && room.newestIsVisible })
                XCTAssertTrue(room.render.scrolls.dropFirst(firstScroll).contains(.follow(animated: false)))
                XCTAssertEqual(room.state?.showsJump, false)
                XCTAssertEqual(room.state?.unseenCount, 0)
            }
        }
    }

    func testRevealOneThousandRowsBackInChatOrder() throws { try checkRevealOneThousandRowsBack(order: .chat) }

    func testRevealOneThousandRowsBackInSocialOrder() throws { try checkRevealOneThousandRowsBack(order: .social) }

    private func checkRevealOneThousandRowsBack(order: Preferences.MessageOrder) throws {
        do {
            try withRoom(order: order) { room in
                try room.reveal(position: 999)
                XCTAssertNotNil(room.frame(of: room.timeline.feedIndex.id(at: 999)))
                XCTAssertEqual(room.state?.range, 924..<2_000)
                XCTAssertTrue(room.sample.port.historyRequests.isEmpty)
            }
        }
    }

    func testRevealingTheFirstRenderedRowStaysCentredWithoutAKeepPlaceScrollInChatOrder() throws { try checkRevealingTheFirstRenderedRowStaysCentredWithoutAKeepPlaceScroll(order: .chat) }

    func testRevealingTheFirstRenderedRowStaysCentredWithoutAKeepPlaceScrollInSocialOrder() throws { try checkRevealingTheFirstRenderedRowStaysCentredWithoutAKeepPlaceScroll(order: .social) }

    private func checkRevealingTheFirstRenderedRowStaysCentredWithoutAKeepPlaceScroll(order: Preferences.MessageOrder) throws {
        do {
            try withRoom(order: order) { room in
                let firstScroll = room.render.scrolls.count
                try room.reveal(position: 1_850)
                XCTAssertEqual(room.state?.range, 1_775..<2_000)
                let id = room.timeline.feedIndex.id(at: 1_850)
                let frame = try XCTUnwrap(room.frame(of: id))
                XCTAssertEqual(frame.top + frame.height / 2, room.viewportHeight / 2, accuracy: 2)
                XCTAssertEqual(Array(room.render.scrolls.dropFirst(firstScroll)), [.reveal(id)])
            }
        }
    }

    func testEditingWhileReadingTenRowsFromTheLiveEdgeKeepsTheWindowAndOffset() throws {
        for order in [Preferences.MessageOrder.chat, .social] {
            try withRoom(order: order) { room in
                try room.grow()
                try room.reveal(position: 1_989)
                let range = try XCTUnwrap(room.state?.range)
                XCTAssertEqual(range, 1_700..<2_000)
                XCTAssertEqual(room.state?.isAtLiveEdge, false)
                let offset = room.offset

                // Publish the edited row directly. The performance fixture's room
                // stanzas only have server IDs, and corrections address a sender ID.
                let position = 1_990
                var row = room.timeline.feedItem(at: position)
                XCTAssertNotNil(room.frame(of: row.presentationID))
                row.body = "I have checked the latest build. This is the revised update."
                row.isEdited = true
                XCTAssertTrue(room.timeline.publishAlone(row, at: position))
                XCTAssertTrue(room.settle { room.state?.revision == room.timeline.revision })
                XCTAssertEqual(room.state?.range, range)
                XCTAssertEqual(room.offset, offset, accuracy: 1)
            }
        }
    }

    func testAnOlderPageKeepsTheKeyboardTargetVisibleAfterMovingTwoScreensNewer() throws {
        try withRoom(order: .chat, hasOlderArchive: true) { room in
            let port = room.sample.port
            port.holdsHistory = true
            defer {
                port.holdsHistory = false
                port.releaseHistory()
            }
            let page = SampleSession.performanceMessages(
                in: room.timeline.conversation.jid, indices: -50..<0, image: PerformanceImageProtocol.file
            )
            port.historyPages = [ArchivePage(messages: page, first: "performance--50", isComplete: true)]
            try room.growToOldest()
            room.requestOlderPage()
            XCTAssertEqual(port.heldHistory.count, 1)

            let composer = try XCTUnwrap(room.composer(in: room.content))
            let window = try XCTUnwrap(room.content.window)
            window.makeKey()
            XCTAssertTrue(window.makeFirstResponder(composer))
            try room.pressArrow(toward: .top, in: window)
            guard room.settle(until: {
                room.newestIsVisible && window.firstResponder !== composer && window.firstResponder !== window
            }) else {
                XCTFail("The keyboard cursor did not move from the composer to the newest row")
                return
            }
            let keyboardResponder = try XCTUnwrap(window.firstResponder)

            // The first arrow starts at the newest row. Set up the cursor at the
            // header using repeat events in one layout pass, while the page waits.
            try room.pressArrow(toward: .top, times: 1_999, in: window)
            let first = room.timeline.feedIndex.id(at: 0)
            guard room.settle(until: { room.frame(of: first) != nil }) else {
                XCTFail("The keyboard cursor did not reach the oldest row")
                return
            }
            let olderOffset = room.offset
            let viewportHeight = room.viewportHeight

            var position = 0
            while abs(room.offset - olderOffset) < 2 * viewportHeight, position < 100 {
                position += 5
                try room.pressArrow(toward: .bottom, times: 5, in: window)
                let candidate = room.timeline.feedIndex.id(at: position)
                guard room.settle(until: { room.frame(of: candidate) != nil }) else {
                    XCTFail("The keyboard cursor did not reach \(candidate)")
                    return
                }
            }
            XCTAssertGreaterThanOrEqual(abs(room.offset - olderOffset), 2 * viewportHeight)
            let focused = room.timeline.feedIndex.id(at: position)
            XCTAssertNotNil(room.frame(of: focused))
            XCTAssertTrue(window.firstResponder === keyboardResponder)
            XCTAssertTrue(room.history.isLoading)

            port.holdsHistory = false
            port.releaseHistory()
            XCTAssertTrue(room.settle {
                room.state?.range == 0..<2_050 && room.state?.revision == room.timeline.revision
                    && !room.history.isLoading && room.frame(of: focused) != nil
            })
            XCTAssertTrue(window.firstResponder === keyboardResponder)
        }
    }

    private func withRoom(order: Preferences.MessageOrder, hasOlderArchive: Bool = false, check: (TimelineHostedRoom) throws -> Void) throws {
        try withTimelineHostedRoom(order: order, hasOlderArchive: hasOlderArchive, check: check)
    }
}
#endif
