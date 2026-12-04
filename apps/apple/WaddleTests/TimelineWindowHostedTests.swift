#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineWindowHostedTests: XCTestCase {
    func testChatOrderSlidesThroughLoadedHistoryAndBackToLiveEdge() throws {
        try checkLoadedHistoryRoundTrip(order: .chat)
    }

    func testSocialOrderSlidesThroughLoadedHistoryAndBackToLiveEdge() throws {
        try checkLoadedHistoryRoundTrip(order: .social)
    }

    private func checkLoadedHistoryRoundTrip(order: Preferences.MessageOrder) throws {
        try withRoom(order: order) { room in
            let size = TimelineWindow.Sizes.standard.size
            XCTAssertEqual(room.state?.range, (2_000 - size)..<2_000)
            XCTAssertEqual(room.state?.reachesOldest, false)

            var sawClippedAnchor = false
            while let state = room.state, !state.reachesOldest {
                let anchor = try room.slide(.older)
                sawClippedAnchor = sawClippedAnchor || anchor.top < 0
                if let update = room.state {
                    XCTAssertEqual(update.reachesOldest, update.range.lowerBound == 0)
                }
            }
            XCTAssertTrue(sawClippedAnchor, "No older slide began with a partly clipped top row")
            XCTAssertEqual(room.state?.range, 0..<size)
            let oldestEdge: VerticalEdge = order == .chat ? .top : .bottom
            // The header at the older end is taller than its estimate: arrive, let it lay out, arrive again.
            HostedSplitShell.scrollTimeline(room.scrollView, to: oldestEdge)
            _ = room.settle { room.state?.reachesOldest == true }
            HostedSplitShell.scrollTimeline(room.scrollView, to: oldestEdge)
            // The off-screen window leaves the header out of its accessibility tree, so check
            // what puts it in the list: the window starts at the oldest loaded row, and the
            // scroll to the older end held.
            XCTAssertTrue(room.settle { room.state?.reachesOldest == true }, "The window did not settle at the oldest loaded row")
            let clip = room.scrollView.contentView
            let insets = room.scrollView.contentInsets
            let expectedOldestOffset = (oldestEdge == .top) == clip.isFlipped
                ? clip.documentRect.minY - (clip.isFlipped ? insets.top : insets.bottom)
                : clip.documentRect.maxY + (clip.isFlipped ? insets.bottom : insets.top) - clip.bounds.height
            XCTAssertEqual(clip.bounds.minY, expectedOldestOffset, accuracy: 1,
                           "The scroll to the oldest loaded row did not hold")

            while room.state?.isFollowingLatest == false { _ = try room.slide(.newer) }
            XCTAssertEqual(room.state?.range, (2_000 - size)..<2_000)
            HostedSplitShell.scrollTimeline(room.scrollView, to: order == .chat ? .bottom : .top)
            XCTAssertTrue(room.settle { room.state?.isAtLiveEdge == true })
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty, "Scrolling within loaded history fetched an archive page")
        }
    }

    func testDetachedWindowKeepsItsRowsUntilJumpToLatest() throws {
        try withRoom(order: .chat, hasOlderArchive: true) { room in
            _ = try room.slide(.older)
            let detached = try XCTUnwrap(room.state)
            XCTAssertFalse(detached.isFollowingLatest)
            XCTAssertTrue(room.sample.port.historyRequests.isEmpty, "A local slide requested an available archive page")
            let incoming = SampleSession.performanceLiveMessage(
                in: room.timeline.conversation.jid, index: 2_000, body: "An update while reading the loaded history."
            )
            room.sample.coordinator.timelines.ingest(incoming)
            XCTAssertTrue(room.settle { room.timeline.feedIndex.count == 2_001 && room.state?.unseenCount == 1 })
            XCTAssertEqual(room.state?.range, detached.range)
            XCTAssertEqual(room.state?.rowIDs, detached.rowIDs)

            // The off-screen window may omit the SwiftUI overlay from its accessibility tree.
            XCTAssertEqual(room.state?.showsJump, true, "The detached timeline did not show the jump pill")
            let jump = try XCTUnwrap(room.render.jump)
            jump()
            let newest = try XCTUnwrap(room.timeline.feedIndex.ids.last)
            XCTAssertTrue(room.settle {
                room.state?.isFollowingLatest == true && room.state?.isAtLiveEdge == true
                    && room.state?.showsJump == false && room.rowFrames.contains { $0.id == newest }
            }, "Jump to latest did not reveal \(newest): following \(String(describing: room.state?.isFollowingLatest)), at edge \(String(describing: room.state?.isAtLiveEdge)), pill \(String(describing: room.state?.showsJump)), restoring \(String(describing: room.state?.isRestoring)), range \(String(describing: room.state?.range)), newest on screen \(room.rowFrames.contains { $0.id == newest }), clip \(room.scrollView.contentView.bounds.minY) of \(room.scrollView.contentView.documentRect.height)")
            let size = TimelineWindow.Sizes.standard.size
            XCTAssertEqual(room.state?.range, (2_001 - size)..<2_001)
            XCTAssertEqual(room.state?.unseenCount, 0)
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
        let newest = try XCTUnwrap(timeline.feedIndex.ids.last)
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
        let window = HostedSplitShell.makeWindow(
            for: sample, imageStore: RemoteImageStore(session: imageSession),
            timelineDidRender: { id, state, measurements, jump in
                if id == conversation { render.update(state, measurements: measurements, jump: jump) }
            }
        ) { _ in }
        defer { HostedSplitShell.close(window) }
        let content = try XCTUnwrap(window.contentView)
        guard HostedSplitShell.settleLayout(of: content, until: {
            render.state?.isAtLiveEdge == true && render.state?.isFollowingLatest == true
                && render.rowFrames.contains { $0.id == newest }
        }) else {
            XCTFail("The room did not open at the live edge with \(newest) visible")
            return
        }

        let scrollView = try XCTUnwrap(HostedSplitShell.timelineScrollView(in: content))
        let room = Room(sample: sample, timeline: timeline, content: content, scrollView: scrollView, order: order, render: render)
        let sizes = TimelineWindow.Sizes.standard
        defer { XCTAssertLessThanOrEqual(render.largestEntryCount, sizes.size + sizes.step) }
        try check(room)
    }
}

@MainActor
private final class RenderProbe {
    private(set) var state: TimelineRenderState?
    private(set) var largestEntryCount = 0
    private(set) var jump: (() -> Void)?
    private var measurements: ThreadViewportMeasurements?
    var rowFrames: [ThreadViewport.Row] {
        measurements.map { HostedSplitShell.timelineRowFrames(in: $0) } ?? []
    }

    func update(_ state: TimelineRenderState, measurements: ThreadViewportMeasurements, jump: @escaping () -> Void) {
        self.state = state
        self.measurements = measurements
        self.jump = jump
        largestEntryCount = max(largestEntryCount, state.entryCount)
    }
}

@MainActor
private struct Room {
    nonisolated(unsafe) static var dbgWhy = ""
    let sample: SampleSession
    let timeline: ConversationTimeline
    let content: NSView
    let scrollView: NSScrollView
    let order: Preferences.MessageOrder
    let render: RenderProbe

    var state: TimelineRenderState? { render.state }
    var rowFrames: [ThreadViewport.Row] { render.rowFrames }

    func accessibilityElement(_ identifier: String) -> (any NSAccessibilityProtocol)? {
        HostedSplitShell.accessibilityElement(identifier, in: content)
    }

    func settle(until condition: () -> Bool) -> Bool {
        var previous: [ThreadViewport.Row] = []
        return HostedSplitShell.settleLayout(of: content) {
            let frames = rowFrames
            defer { previous = frames }
            let ok = state?.isRestoring == false && !frames.isEmpty && frames == previous && condition()
            if !ok { Room.dbgWhy = "restoring=\(String(describing: state?.isRestoring)) frames=\(frames.count) stable=\(frames == previous) pendingLayout=\(HostedSplitShell.hasPendingLayout(content)) cond=\(condition())" }
            else { Room.dbgWhy = "ok but pendingLayout=\(HostedSplitShell.hasPendingLayout(content))" }
            return ok
        }
    }

    func slide(_ direction: TimelineWindow.Direction) throws -> ThreadViewport.Row {
        let before = try XCTUnwrap(state)
        let sizes = TimelineWindow.Sizes.standard
        let expected: Range<Int>
        switch direction {
        case .older:
            let start = max(0, before.range.lowerBound - sizes.step)
            expected = start..<(start + sizes.size)
        case .newer:
            let end = min(timeline.feedIndex.count, before.range.upperBound + sizes.step)
            expected = (end - sizes.size)..<end
        }
        let edge: VerticalEdge = (direction == .older) == (order == .chat) ? .top : .bottom
        // Land just inside the boundary so the top row can be partway out of view.
        let inset = scrollView.contentView.bounds.height / 3
        for offset in [inset, inset + 13, 0] where state?.range == before.range {
            HostedSplitShell.scrollTimeline(scrollView, to: edge, inset: offset)
            XCTAssertTrue(settle { true }, "Layout stayed busy scrolling \(direction) from \(before.range): \(Room.dbgWhy)")
        }
        XCTAssertTrue(settle { state?.range != before.range }, "No slide occurred scrolling \(direction) from \(before.range)")
        let after = try XCTUnwrap(state)
        XCTAssertEqual(after.range, expected, "Scrolling \(direction) from \(before.range) did not render its adjacent window")
        let anchor = try XCTUnwrap(after.range == expected ? after.slideAnchor : nil,
                                  "No pre-slide row was captured for \(before.range) to \(expected)")
        let result = try XCTUnwrap(rowFrames.first { $0.id == anchor.id }, "Row \(anchor.id) at top \(anchor.top) disappeared sliding \(direction) from \(before.range) to \(expected)")
        let movement = result.top - anchor.top
        XCTAssertEqual(movement, 0, accuracy: 1,
                       "Row \(anchor.id) moved \(movement) pt (\(anchor.top) to \(result.top)) sliding \(direction) from \(before.range) to \(expected)")
        return anchor
    }
}
#endif
