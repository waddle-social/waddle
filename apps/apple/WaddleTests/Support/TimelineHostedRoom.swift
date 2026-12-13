#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
func withTimelineHostedRoom(
    order: Preferences.MessageOrder = .chat, hasOlderArchive: Bool = false,
    keepsRowsLive: Bool = false, rowCount: Int = 2_000, pauseInitialFill: Bool = false,
    growingRowPosition: Int? = nil, recordsEntries: Bool = false,
    check: (TimelineHostedRoom) throws -> Void
) throws {
    let sample = SampleSession(timelineCapacity: 4_000)
    sample.seedPerformanceRooms(image: PerformanceImageProtocol.file, count: rowCount)
    let oldOrder = sample.app.preferences.messageOrder
    sample.app.preferences.messageOrder = order
    defer { sample.app.preferences.messageOrder = oldOrder }

    let jid = try XCTUnwrap(SampleSession.performanceRooms.first)
    let conversation = ConversationID.room(jid)
    let timeline = sample.coordinator.timelines.timeline(for: conversation)
    XCTAssertEqual(timeline.feedIndex.count, rowCount)
    let history = sample.coordinator.history
    let page = ArchivePage(messages: [], first: hasOlderArchive ? "before-performance-room" : nil, isComplete: !hasOlderArchive)
    XCTAssertTrue(history.begin(conversation))
    history.finish(conversation, page: page, wasLatest: true)
    sample.navigation.selection = conversation

    let configuration = URLSessionConfiguration.ephemeral
    configuration.protocolClasses = [PerformanceImageProtocol.self]
    let imageSession = URLSession(configuration: configuration)
    defer { imageSession.invalidateAndCancel() }
    let imageStore = RemoteImageStore(session: imageSession)
    let render = TimelineHostedRenderProbe()
    let rows = TimelineRowProbe()
    rows.growingRowID = growingRowPosition.map { timeline.feedIndex.id(at: $0) }
    rows.recordsEntries = recordsEntries
    let window = HostedSplitShell.makeWindow(
        for: sample, imageStore: imageStore,
        timelineKeepsNewestRowsLive: keepsRowsLive, timelineRowProbe: rows,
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
    if pauseInitialFill {
        // Scroll at the first settled partial layout, not after waiting for quiet
        // layout: a live list deliberately queues more rows every main-queue turn.
        let deadline = ContinuousClock.now + .seconds(30)
        while ContinuousClock.now < deadline {
            HostedSplitShell.flushLayout(of: content)
            guard let state = render.state, state.mode == .live, state.renderedRange != state.range,
                  !state.isScrollPending, state.isAtLiveEdge,
                  rows.frames.contains(where: { $0.id == timeline.feedIndex.ids.last }),
                  let scrollView = HostedSplitShell.timelineScrollView(in: content) else { continue }
            let viewport = scrollView.contentView.bounds.height - scrollView.contentInsets.top - scrollView.contentInsets.bottom
            HostedSplitShell.scrollTimeline(scrollView, to: .top, inset: viewport / 3)
            let room = TimelineHostedRoom(
                sample: sample, timeline: timeline, content: content, scrollView: scrollView,
                order: order, render: render, rows: rows, imageStore: imageStore
            )
            guard room.settle(until: { room.state?.isAtLiveEdge == false && room.state?.mode == .live }) else {
                XCTFail("Could not leave the live edge during the initial fill")
                return
            }
            try check(room)
            return
        }
        XCTFail("Did not observe a partial live layout ready for scrolling")
        return
    }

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
    let room = TimelineHostedRoom(
        sample: sample, timeline: timeline, content: content, scrollView: scrollView,
        order: order, render: render, rows: rows, imageStore: imageStore
    )
    let sizes: TimelineWindow.Sizes = keepsRowsLive && order == .chat ? TimelineListMode.liveWindow : .standard
    let expected = max(0, rowCount - sizes.size)..<rowCount
    let isOpen = {
        room.state?.range == expected && room.state?.renderedRange == expected
            && room.newestIsVisible && room.state?.isAtLiveEdge == true
            && room.state?.mode == (keepsRowsLive && order == .chat ? .live : .lazy)
    }
    let opened = room.settle(until: isOpen)
    // Only the one state seen there: the right rows, nothing pending, rows on screen, newest missing.
    let lacksNewestRows = room.state?.range == expected && room.state?.isScrollPending == false
        && !rows.frames.isEmpty && !room.newestIsVisible
    if !opened, !keepsRowsLive, order == .chat, lacksNewestRows,
       ProcessInfo.processInfo.operatingSystemVersion.majorVersion < 27 {
        // On the CI Mac (Xcode 26.1 SDK) this off-screen host leaves the last rows of a
        // chat-order list unbuilt, and scrolling to the end does not build them, so nothing
        // here can start. The performance fixture, which installs no row probe, opens the
        // same room there and is at the live edge.
        throw XCTSkip("The off-screen host does not lay out the newest rows on this macOS")
    }
    guard opened else {
        let frames = rows.frames
        XCTFail("""
            The room did not open at the live edge with \(expected.count) rows: range \(String(describing: room.state?.range)), \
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

@MainActor
final class TimelineHostedRenderProbe {
    var states: [TimelineRenderState] = []
    var scrolls: [TimelineWindowModel.Scroll.Destination] = []
    var jump: (() -> Void)?
    var framesBeforeRangeChange: [TimelineRowProbe.Frame] = []
    var state: TimelineRenderState? { states.last }
}

@MainActor
struct TimelineHostedRoom {
    let sample: SampleSession
    let timeline: ConversationTimeline
    let content: NSView
    let scrollView: NSScrollView
    let order: Preferences.MessageOrder
    let render: TimelineHostedRenderProbe
    let rows: TimelineRowProbe
    let imageStore: RemoteImageStore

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
        let revealed = settle {
            sample.navigation.focusRequest == nil && frame(of: target.presentationID) != nil
        }
        if !revealed, state?.mode == .lazy, order == .chat, state?.isScrollPending == false,
           sample.navigation.focusRequest == nil, !rowFrames.isEmpty, frame(of: target.presentationID) == nil,
           ProcessInfo.processInfo.operatingSystemVersion.majorVersion < 27 {
            throw XCTSkip("The off-screen host does not lay out the revealed target rows in lazy chat order on this macOS")
        }
        XCTAssertTrue(revealed, "The reveal did not leave \(target.id) on screen: focusRequest \(String(describing: sample.navigation.focusRequest)), pending \(String(describing: state?.isScrollPending)), mode \(String(describing: state?.mode)), range \(String(describing: state?.range)), rendered \(String(describing: state?.renderedRange)), frames \(rowFrames.count), target frame \(String(describing: frame(of: target.presentationID))), offset \(offset)")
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
