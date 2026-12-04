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

    private func withRoom(order: Preferences.MessageOrder, hasOlderArchive: Bool = false, check: (Room) throws -> Void) throws {
        let sample = SampleSession(timelineCapacity: 4_000)
        sample.seedPerformanceRooms(image: PerformanceImageProtocol.file)
        let oldOrder = sample.app.preferences.messageOrder
        sample.app.preferences.messageOrder = order
        defer { sample.app.preferences.messageOrder = oldOrder }

        let jid = try XCTUnwrap(SampleSession.performanceRooms.first)
        let conversation = ConversationID.room(jid)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        XCTAssertEqual(timeline.feedIndex.count, 2_000)
        let history = sample.coordinator.history
        let page = ArchivePage(messages: [], first: hasOlderArchive ? "before-performance-room" : nil, isComplete: !hasOlderArchive)
        XCTAssertTrue(history.begin(conversation))
        history.finish(conversation, page: page, wasLatest: true)
        sample.navigation.selection = conversation

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [PerformanceImageProtocol.self]
        let imageSession = URLSession(configuration: configuration)
        defer { imageSession.invalidateAndCancel() }
        let render = RenderProbe()
        let rows = TimelineRowProbe()
        let window = HostedSplitShell.makeWindow(
            for: sample, imageStore: RemoteImageStore(session: imageSession), timelineRowProbe: rows,
            timelineDidRender: { id, state, jump in
                if id == conversation {
                    // The rows are still where the previous window left them when this is reported.
                    if render.state?.range != state.range { render.framesBeforeRangeChange = rows.frames }
                    render.states.append(state)
                    render.jump = jump
                }
            },
            timelineScrollDidRender: { render.scrolls.append($0) }
        ) { _ in }
        defer { HostedSplitShell.close(window) }
        let content = try XCTUnwrap(window.contentView)
        let atLiveEdge = HostedSplitShell.settleLayout(of: content) { render.state?.isAtLiveEdge == true }
        let scrollView = try XCTUnwrap(HostedSplitShell.timelineScrollView(in: content))
        let clip = scrollView.contentView
        // The runner's layout can differ from a developer's Mac; say where the list came to rest.
        XCTAssertTrue(atLiveEdge, """
            Not at the live edge after opening: range \(String(describing: render.state?.range)), \
            offset \(clip.bounds.minY) of document \(clip.documentRect.height), clip \(clip.bounds.height), \
            insets \(scrollView.contentInsets), rows on screen \(rows.frames.count), \
            newest on screen \(rows.frames.contains { $0.id == timeline.feedIndex.ids.last }), \
            scroller style \(NSScroller.preferredScrollerStyle.rawValue)
            """)
        let room = Room(sample: sample, timeline: timeline, content: content, scrollView: scrollView, order: order, render: render, rows: rows)
        let isOpen = { room.state?.range == 1_850..<2_000 && room.newestIsVisible && room.state?.isAtLiveEdge == true }
        var opened = room.settle(until: isOpen)
        // With the older SDK on the runner the lazy stack can leave its last rows unbuilt in this
        // host until the list is scrolled. The tests are about what happens after that.
        for _ in 0..<3 where !opened {
            room.scroll(to: room.liveEdge)
            opened = room.settle(until: isOpen)
        }
        // Only the one state seen there: the right rows, nothing pending, rows on screen, newest missing.
        let lacksNewestRows = room.state?.range == 1_850..<2_000 && room.state?.isScrollPending == false
            && !rows.frames.isEmpty && !room.newestIsVisible
        if !opened, order == .chat, lacksNewestRows,
           ProcessInfo.processInfo.operatingSystemVersion.majorVersion < 27 {
            // On the CI Mac (macOS 26, Xcode 26.1) this off-screen host leaves the last rows of a
            // chat-order list unbuilt even after scrolling to its end, so nothing here can start.
            // The performance fixture opens the same room there and does reach the live edge.
            throw XCTSkip("The off-screen host does not lay out the newest rows on this macOS")
        }
        guard opened else {
            let frames = rows.frames
            XCTFail("""
                The room did not open at the live edge with 150 rows: range \(String(describing: room.state?.range)), \
                at live edge \(String(describing: room.state?.isAtLiveEdge)), \
                scroll pending \(String(describing: room.state?.isScrollPending)), \
                offset \(clip.bounds.minY) of document \(clip.documentRect.height), clip \(clip.bounds.height), \
                insets \(scrollView.contentInsets), \(frames.count) rows on screen, \
                tops \(frames.prefix(3).map(\.top)) to \(frames.suffix(3).map { $0.top + $0.height }), \
                newest on screen \(room.newestIsVisible), \
                newest row index on screen \(frames.compactMap { timeline.feedIndex.position(of: $0.id) }.max() ?? -1)
                """)
            return
        }
        try check(room)
    }
}

@MainActor
private final class RenderProbe {
    var states: [TimelineRenderState] = []
    var scrolls: [TimelineWindowModel.Scroll.Destination] = []
    var jump: (() -> Void)?
    var framesBeforeRangeChange: [TimelineRowProbe.Frame] = []
    var state: TimelineRenderState? { states.last }
}

@MainActor
private struct Room {
    let sample: SampleSession
    let timeline: ConversationTimeline
    let content: NSView
    let scrollView: NSScrollView
    let order: Preferences.MessageOrder
    let render: RenderProbe
    let rows: TimelineRowProbe

    var state: TimelineRenderState? { render.state }
    var rowFrames: [TimelineRowProbe.Frame] { rows.frames }
    var offset: CGFloat { scrollView.contentView.bounds.minY }
    var viewportHeight: CGFloat {
        scrollView.contentView.bounds.height - scrollView.contentInsets.top - scrollView.contentInsets.bottom
    }
    var olderEdge: VerticalEdge { order == .chat ? .top : .bottom }
    var liveEdge: VerticalEdge { order == .chat ? .bottom : .top }
    var newestIsVisible: Bool { rowFrames.contains { $0.id == timeline.feedIndex.ids.last } }
    var history: HistoryState { sample.coordinator.history.state(of: timeline.conversation) }

    func frame(of id: String) -> TimelineRowProbe.Frame? {
        rowFrames.first { $0.id == id }
    }

    func settle(until condition: () -> Bool) -> Bool {
        var previous: [TimelineRowProbe.Frame] = []
        return HostedSplitShell.settleLayout(of: content) {
            let frames = rowFrames
            defer { previous = frames }
            return state?.isScrollPending == false && !frames.isEmpty && frames == previous && condition()
        }
    }

    func scroll(to edge: VerticalEdge, inset: CGFloat = 0) {
        HostedSplitShell.scrollTimeline(scrollView, to: edge, inset: inset)
    }

    /// An animated scroll in the off-screen host advances with the run loop, not the clock.
    func rest() {
        var previous = offset
        for _ in 0..<20 {
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.15))
            _ = settle { true }
            if offset == previous { return }
            previous = offset
        }
    }

    func grow() throws {
        let before = try XCTUnwrap(state?.range)
        XCTAssertGreaterThan(before.lowerBound, 0)
        try finishGrow(from: before)
    }

    func finishGrow(from before: Range<Int>) throws {
        let expected = max(0, before.lowerBound - TimelineWindow.Sizes.standard.growStep)..<before.upperBound
        // Lazy rows that mounted on arrival can change the estimated end.
        for _ in 0..<3 where state?.range == before {
            scroll(to: olderEdge)
            guard settle(until: { true }) else { break }
        }
        let rendered = try XCTUnwrap(state?.range == expected ? state : nil, "Expected a grow to \(expected), got \(String(describing: state?.range))")
        XCTAssertEqual(rendered.reachesOldest, expected.lowerBound == 0)
    }

    func growToOldest() throws {
        while let before = state?.range, before.lowerBound > 0 {
            XCTAssertTrue(sample.port.historyRequests.isEmpty, "Growing loaded rows must not fetch a page")
            try grow()
            if state?.range == before { break }
        }
        XCTAssertEqual(state?.range, 0..<2_000)
        XCTAssertEqual(state?.reachesOldest, true)
        XCTAssertTrue(sample.port.historyRequests.isEmpty, "The last grow must not fetch a page")
    }

    func requestOlderPage() {
        for _ in 0..<3 where sample.port.historyRequests.isEmpty {
            scroll(to: olderEdge)
            XCTAssertTrue(settle { true })
        }
        XCTAssertFalse(sample.port.historyRequests.isEmpty, "The history header did not fetch a page")
    }

    func returnToLiveEdge() {
        for _ in 0..<3 {
            scroll(to: liveEdge)
            XCTAssertTrue(settle { true })
            if state?.isAtLiveEdge == true && newestIsVisible { break }
        }
        XCTAssertEqual(state?.isAtLiveEdge, true)
        XCTAssertTrue(newestIsVisible)
    }

    func ingestArrival() {
        sample.coordinator.timelines.ingest(SampleSession.performanceLiveMessage(
            in: timeline.conversation.jid, index: 2_000, body: "One live arrival."
        ))
    }

    func reveal(position: Int) throws {
        let target = timeline.feedItem(at: position)
        sample.navigation.focus(target.id, in: timeline.conversation)
        XCTAssertTrue(settle {
            sample.navigation.focusRequest == nil && frame(of: target.presentationID) != nil
        }, "The reveal did not leave \(target.id) on screen")
        rest()
    }

    func composer(in view: NSView) -> ComposerNSTextView? {
        if let composer = view as? ComposerNSTextView { return composer }
        return view.subviews.lazy.compactMap { composer(in: $0) }.first
    }

    func pressArrow(toward edge: VerticalEdge, times: Int = 1, in window: NSWindow) throws {
        let key = edge == .top ? NSUpArrowFunctionKey : NSDownArrowFunctionKey
        let characters = String(try XCTUnwrap(UnicodeScalar(key)))
        for index in 0..<times {
            let event = try XCTUnwrap(NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil, characters: characters, charactersIgnoringModifiers: characters,
                isARepeat: index > 0, keyCode: edge == .top ? 126 : 125
            ))
            window.sendEvent(event)
        }
    }
}
#endif
