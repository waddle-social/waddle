import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineWindowModelTests: XCTestCase {
    func testKeepsAVisibleRowNearTheOlderEnd() {
        let (_, timeline, model) = makeTimeline()
        let anchor = row(at: 6, in: timeline)
        model.keepVisibleRows([anchor], in: timeline.feedIndex)

        XCTAssertEqual(model.window.range, 4..<10)
        XCTAssertFalse(model.window.isFollowingLatest)
        XCTAssertEqual(model.take(model.scroll), .restore([anchor]))
    }

    func testDoesNotSlideForRowsAwayFromAnEnd() {
        let (_, timeline, model) = makeTimeline()
        model.keepVisibleRows([row(at: 7, in: timeline)], in: timeline.feedIndex)

        XCTAssertEqual(model.window.range, 6..<12)
        XCTAssertNil(model.scroll)
    }

    func testFocusNearTheOlderEndKeepsTheFocusedRowInTheWindow() {
        let (_, timeline, model) = makeTimeline()
        let focused = timeline.feedIndex.id(at: 6)

        model.focus(focused, in: timeline.feedIndex, visibleRows: [])

        XCTAssertEqual(model.window.range, 4..<10)
        XCTAssertEqual(model.take(model.scroll), .keyboard(focused))
    }

    func testPrependingPagesChecksTheAlreadyVisibleRows() {
        let (store, timeline, model) = makeTimeline(count: 6)
        let anchor = row(at: 0, in: timeline)
        model.setLiveEdgeVisible(false)

        store.ingest(contentsOf: (-4..<0).map { message($0) })
        model.synchronize(with: timeline, visibleRows: [anchor])

        XCTAssertEqual(model.window.range, 2..<8)
        XCTAssertFalse(model.window.isFollowingLatest)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.take(model.scroll), .restore([anchor]))
    }

    func testJumpToLatestRestoresFollowingAndClearsUnseen() {
        let (store, timeline, model) = makeTimeline()
        model.slide(.older, in: timeline.feedIndex, visibleRows: [])
        store.ingest(message(12, live: true))
        model.synchronize(with: timeline)
        XCTAssertEqual(model.unseenCount, 1)

        model.jumpToLatest(in: timeline.feedIndex)

        XCTAssertEqual(model.window.range, 7..<13)
        XCTAssertTrue(model.window.isFollowingLatest)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.take(model.scroll), .latest(animated: true))
    }

    func testJumpIgnoresIntermediateVisibilityUntilTheScrollFinishes() throws {
        let (_, timeline, model) = makeTimeline()
        model.slide(.older, in: timeline.feedIndex, visibleRows: [])
        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        XCTAssertEqual(model.take(jump), .latest(animated: true))
        model.beginScrolling(jump)

        let oldestVisible = row(at: 6, in: timeline)
        model.keepVisibleRows([oldestVisible], in: timeline.feedIndex)
        model.slide(.older, in: timeline.feedIndex, visibleRows: [oldestVisible])
        XCTAssertTrue(model.window.isFollowingLatest)

        model.endScrolling(jump) {
            model.keepVisibleRows([oldestVisible], in: timeline.feedIndex)
        }
        XCTAssertFalse(model.window.isFollowingLatest)
    }

    func testVisibleEdgeRetriesAfterScrollingFinishes() throws {
        let (_, timeline, model) = makeTimeline()
        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        _ = model.take(jump)
        model.beginScrolling(jump)

        model.setWindowEdgeVisible(true, direction: .older)
        model.keepVisibleRows([], in: timeline.feedIndex)
        XCTAssertEqual(model.window.range, 6..<12)
        model.endScrolling(jump) {
            model.keepVisibleRows([], in: timeline.feedIndex)
        }
        XCTAssertEqual(model.window.range, 4..<10)
    }

    func testVisibleEdgeRemainsASlideRequestAfterAQueuedRestore() {
        let (_, timeline, model) = makeTimeline()
        let anchor = row(at: 6, in: timeline)
        model.keepVisibleRows([anchor], in: timeline.feedIndex)
        model.setWindowEdgeVisible(true, direction: .older)

        model.keepVisibleRows([anchor], in: timeline.feedIndex)
        XCTAssertEqual(model.window.range, 4..<10)
        XCTAssertEqual(model.take(model.scroll), .restore([anchor]))

        model.keepVisibleRows([anchor], in: timeline.feedIndex)
        XCTAssertEqual(model.window.range, 2..<8)
        XCTAssertEqual(model.take(model.scroll), .restore([anchor]))
    }

    func testJumpCompletionIsSkippedWhenARevealIsQueued() throws {
        let (_, timeline, model) = makeTimeline()
        model.jumpToLatest(in: timeline.feedIndex)
        let jump = try XCTUnwrap(model.scroll)
        _ = model.take(jump)
        model.beginScrolling(jump)

        let target = timeline.feedIndex.id(at: 2)
        model.synchronize(with: timeline, reveal: target)
        model.endScrolling(jump) { XCTFail("The superseded jump tried to pin the viewport") }
        XCTAssertEqual(model.take(model.scroll), .reveal(target))
    }

    func testKeyboardRevealSupersedesARestoreEvenForAVisibleRow() {
        let (_, timeline, model) = makeTimeline()
        let anchor = row(at: 6, in: timeline)
        model.keepVisibleRows([anchor], in: timeline.feedIndex)
        XCTAssertEqual(model.scroll?.destination, .restore([anchor]))

        model.focus(anchor.id, in: timeline.feedIndex, visibleRows: [anchor], replacingRestore: true)

        XCTAssertEqual(model.take(model.scroll), .keyboard(anchor.id))
    }

    func testOwnSendJumpsOnlyWithoutMessageFocus() {
        for hasFocus in [false, true] {
            let (store, timeline, model) = makeTimeline()
            model.slide(.older, in: timeline.feedIndex, visibleRows: [])
            let focus = hasFocus ? timeline.feedIndex.id(at: 5) : nil

            store.ingest(message(12, live: true, nick: me.nick))
            model.synchronize(with: timeline, protecting: focus)

            XCTAssertEqual(model.window.range, hasFocus ? 4..<10 : 7..<13)
            XCTAssertEqual(model.window.isFollowingLatest, !hasFocus)
            XCTAssertEqual(model.take(model.scroll), hasFocus ? nil : .latest(animated: true))
        }
    }

    func testOwnSendWithANewerReplySupersedesAQueuedRestore() {
        let (store, timeline, model) = makeTimeline()
        let anchor = row(at: 6, in: timeline)
        model.slide(.older, in: timeline.feedIndex, visibleRows: [anchor])
        XCTAssertEqual(model.scroll?.destination, .restore([anchor]))

        store.ingest(contentsOf: [message(12, live: true, nick: me.nick), message(13, live: true)])
        model.synchronize(with: timeline, visibleRows: [anchor])

        XCTAssertEqual(model.window.range, 8..<14)
        XCTAssertEqual(model.unseenCount, 0)
        XCTAssertEqual(model.take(model.scroll), .latest(animated: true))
    }

    func testOwnSendDoesNotSupersedeAQueuedReveal() {
        let (store, timeline, model) = makeTimeline()
        let target = timeline.feedIndex.id(at: 2)
        model.synchronize(with: timeline, reveal: target)
        let reveal = model.scroll

        store.ingest(message(12, live: true, nick: me.nick))
        model.synchronize(with: timeline, reveal: target)

        XCTAssertFalse(model.window.isFollowingLatest)
        XCTAssertEqual(model.take(reveal), .reveal(target))
    }

    func testReorderingTheNewestRowDoesNotCountExistingRowsAsUnseen() throws {
        let (_, timeline, model) = makeTimeline()
        model.slide(.older, in: timeline.feedIndex, visibleRows: [])
        var rows = timeline.items
        let newest = try XCTUnwrap(rows.popLast())
        rows.insert(newest, at: 9)
        timeline.publish(rows)
        model.synchronize(with: timeline)

        XCTAssertEqual(model.unseenCount, 0)
    }

    func testRevealCentersAndSupersedesTheUnreadAnchor() {
        let (_, timeline, model) = makeTimeline(count: 20)
        let target = timeline.feedIndex.id(at: 5)
        let unread = timeline.feedIndex.id(at: 10)
        model.synchronize(with: timeline, reveal: target, unread: unread)

        XCTAssertEqual(model.window.range, 2..<8)
        XCTAssertEqual(model.take(model.scroll), .reveal(target))
        model.synchronize(with: timeline, unread: unread)
        XCTAssertNil(model.scroll)
    }

    func testUnreadAnchorCentersBeforeScrollingToTop() {
        let (_, timeline, model) = makeTimeline(count: 20)
        let unread = timeline.feedIndex.id(at: 10)
        model.synchronize(with: timeline, unread: unread)

        XCTAssertEqual(model.window.range, 7..<13)
        XCTAssertEqual(model.take(model.scroll), .unread(unread))
    }

    func testRevealOutsideTheIndexLeavesAQueuedRestoreAndDoesNotWaitForAnotherPublication() throws {
        let (_, timeline, model) = makeTimeline()
        let anchor = row(at: 6, in: timeline)
        model.keepVisibleRows([anchor], in: timeline.feedIndex)
        let restore = model.scroll
        let target = "window-12"
        var wire = message(12)
        wire.thread = "thread-root"
        let reply = TimelineItem(id: target, presentationID: target, conversation: roomConversation,
                                 isMine: false, message: wire, body: "Thread reply")
        timeline.publish(timeline.items + [reply])
        XCTAssertNotNil(timeline.item(withID: target))
        XCTAssertNil(timeline.feedIndex.position(of: target))
        model.synchronize(with: timeline, reveal: target)

        XCTAssertEqual(model.window.range, 4..<10)
        XCTAssertEqual(model.take(restore), .restore([anchor]))
        var laterRow = try XCTUnwrap(timeline.item(withID: target))
        laterRow.message.thread = nil
        timeline.publish(Array(timeline.items.dropLast()) + [laterRow])
        model.synchronize(with: timeline, reveal: target)
        XCTAssertNotEqual(model.scroll?.destination, .reveal(target))
    }

    func testNewerRevealSupersedesPendingScrollAndIsNotClearedByIt() {
        let (_, timeline, model) = makeTimeline()
        let first = timeline.feedIndex.id(at: 2)
        let second = timeline.feedIndex.id(at: 4)
        model.synchronize(with: timeline, reveal: first)
        let supersededScroll = model.scroll
        model.synchronize(with: timeline, reveal: second)

        XCTAssertNil(model.take(supersededScroll))
        XCTAssertEqual(model.take(model.scroll), .reveal(second))
        XCTAssertEqual(TimelineWindowModel.requestAfterHandling(first, current: second), second)
        XCTAssertNil(TimelineWindowModel.requestAfterHandling(second, current: second))
    }

    func testHoldingKeepsPreBatchRowsBoundedAndCountsFullFeedArrivals() {
        let (store, timeline, model) = makeTimeline()
        model.setLiveEdgeVisible(false)
        let protected = timeline.feedIndex.id(at: 6)
        store.ingest(contentsOf: (12..<14).map { message($0, live: true) })
        model.synchronize(with: timeline, protecting: protected)
        let heldRange = model.window.range
        XCTAssertEqual(heldRange, 6..<14)

        for end in stride(from: 22, through: 62, by: 8) {
            store.ingest(contentsOf: ((end - 8)..<end).map { message($0, live: true) })
            model.synchronize(with: timeline, protecting: protected)
            XCTAssertEqual(model.window.range, heldRange)
            XCTAssertLessThanOrEqual(model.window.range.count, sizes.size + sizes.step)
            XCTAssertTrue(model.window.isHeld)
            XCTAssertTrue(model.showsJump)
            XCTAssertEqual(model.unseenCount, end - 12)
        }
        model.synchronize(with: timeline)
        XCTAssertTrue(model.window.isHeld)
        XCTAssertEqual(model.window.range, heldRange)
        XCTAssertEqual(model.unseenCount, 50)
    }

    func testArrivalsProtectVisibleRowsUntilTheReaderReturnsToTheEdgeOrJumps() {
        for jump in [false, true] {
            let (store, timeline, model) = makeTimeline()
            let visible = row(at: 7, in: timeline)
            model.setLiveEdgeVisible(false)

            store.ingest(contentsOf: (12..<16).map { message($0, live: true) })
            model.synchronize(with: timeline, visibleRows: [visible])

            XCTAssertTrue(model.window.isHeld)
            XCTAssertEqual(model.window.range, 6..<12)
            XCTAssertEqual(model.unseenCount, 4)
            XCTAssertEqual(model.take(model.scroll), .restore([visible]))

            if jump {
                model.jumpToLatest(in: timeline.feedIndex)
            } else {
                model.setWindowEdgeVisible(true, direction: .newer)
                model.keepVisibleRows([], in: timeline.feedIndex)
            }
            XCTAssertEqual(model.window.range, 10..<16)
            XCTAssertTrue(model.window.isFollowingLatest)
            XCTAssertEqual(model.unseenCount, 0)
            XCTAssertEqual(model.take(model.scroll), .latest(animated: true))
            model.setLiveEdgeVisible(true)
            XCTAssertFalse(model.showsJump)
        }
    }

    func testArrivalsProtectCurrentMeasurementsWhileRestoringAnOlderSample() {
        let (store, timeline, model) = makeTimeline()
        model.setLiveEdgeVisible(false)
        let visible = row(at: 7, in: timeline)
        let saved = row(at: 10, in: timeline)

        store.ingest(contentsOf: (12..<16).map { message($0, live: true) })
        model.synchronize(with: timeline, visibleRows: [visible], restoring: [saved])

        XCTAssertTrue(model.window.isHeld)
        XCTAssertEqual(model.window.range, 6..<12)
        XCTAssertEqual(model.take(model.scroll), .restore([saved]))
    }

    func testDetachedWindowAtTheIndexEndLeavesTheLiveEdgeInactive() {
        let (_, timeline, model) = makeTimeline()
        model.slide(.older, in: timeline.feedIndex, visibleRows: [])
        let survivors = Array(timeline.items[5..<10])

        timeline.publish(Array(timeline.items.prefix(4)) + survivors)
        model.synchronize(with: timeline)

        XCTAssertEqual(Array(timeline.feedIndex.ids[model.window.range]), survivors.map(\.presentationID))
        XCTAssertTrue(model.window.reachesLatest)
        XCTAssertFalse(model.window.isFollowingLatest)
        XCTAssertFalse(model.isAtLiveEdge)
        XCTAssertTrue(model.showsJump)
    }

    func testResetClearsTheWindowAndNewRowsResolveAgainstTheNewFeed() {
        let (store, timeline, model) = makeTimeline()
        model.slide(.older, in: timeline.feedIndex, visibleRows: [])
        store.clear()
        model.synchronize(with: timeline)
        XCTAssertTrue(model.window.isEmpty)

        store.ingest(contentsOf: (18..<28).map { message($0) })
        model.synchronize(with: timeline)

        XCTAssertTrue(model.window.isFollowingLatest)
        XCTAssertEqual(model.window.range, 4..<10)
    }

    private let sizes = TimelineWindow.Sizes(size: 6, step: 2, threshold: 1)

    private func makeTimeline(count: Int = 12) -> (TimelineStore, ConversationTimeline, TimelineWindowModel) {
        let store = TimelineStore()
        store.account = me
        store.ingest(contentsOf: (0..<count).map { message($0) })
        let timeline = store.timeline(for: roomConversation)
        let model = TimelineWindowModel(sizes: sizes)
        model.synchronize(with: timeline)
        _ = model.take(model.scroll)
        return (store, timeline, model)
    }

    private func message(_ index: Int, live: Bool = false, nick: String = "bob") -> WireMessage {
        let id = "window-\(index)"
        return roomMessage(id, from: nick, stanzaID: id, at: date(Double(index)), source: live ? .live : .archive(mamID: id))
    }

    private func row(at position: Int, in timeline: ConversationTimeline) -> ThreadViewport.Row {
        ThreadViewport.Row(id: timeline.feedIndex.id(at: position), top: -10, height: 45, viewportHeight: 350)
    }
}
