#if os(macOS)
import AppKit
import ImageIO
import SwiftUI
import UniformTypeIdentifiers
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class ConversationPerformanceTests: XCTestCase {
    func testHiddenPerformanceRoomsKeepTheirSeededRowsOnLiveInsert() throws {
        let sample = loadedSample()
        for room in SampleSession.performanceRooms {
            let timeline = sample.coordinator.timelines.timeline(for: .room(room))
            let originalIDs = timeline.feedItems.map(\.presentationID)
            let messages = SampleSession.performanceMessages(
                in: room, indices: 2_000..<2_001, image: PerformanceImageProtocol.file
            )
            var live = try XCTUnwrap(messages.first)
            live.source = .live
            live.timestamp = nil

            sample.coordinator.timelines.ingest(live)

            XCTAssertEqual(originalIDs.count, 2_000)
            XCTAssertEqual(timeline.feedItems.count, 2_001)
            XCTAssertEqual(timeline.feedItems.dropLast().map(\.presentationID), originalIDs)
        }
    }

    func testSwitchingBetweenLoadedRooms() throws {
        // Measured exactly as on `main`, so the two can be compared.
        try withLoadedRooms { rooms in
            let first = ConversationID.room(SampleSession.performanceRooms[0])
            let second = ConversationID.room(SampleSession.performanceRooms[1])
            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions()) {
                let selection = rooms.sample.navigation.selection == first ? second : first
                XCTAssertTrue(rooms.selectAndSettle(selection))
            }
        }
    }

    func testSwitchingBetweenLoadedRoomsWithLiveRowsToFirstScreen() throws {
        let rows = TimelineRowProbe()
        // Do not measure the geometry of all the alive rows.
        rows.onlyRowID = ""
        try withLoadedRooms(observeTimeline: true, liveRows: true, rowProbe: rows) { rooms in
            let first = ConversationID.room(SampleSession.performanceRooms[0])
            let second = ConversationID.room(SampleSession.performanceRooms[1])
            let timeline = rooms.sample.coordinator.timelines.timeline(for: first)
            let newest = try XCTUnwrap(timeline.feedIndex.ids.last)
            let count = timeline.feedIndex.count
            let range = (count - TimelineListMode.liveWindow.size)..<count

            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions(manual: true)) {
                // Reset the other room before each sample, rather than timing a previous fill.
                guard rooms.selectAndSettle(second) else {
                    XCTFail("The preparation room did not finish reopening")
                    return
                }
                let otherTimeline = rooms.sample.coordinator.timelines.timeline(for: second)
                guard rooms.settleTimeline(otherTimeline, range: range, count: count, requiresLiveEdge: true) else {
                    XCTFail("The preparation room did not finish filling")
                    return
                }
                // The probe must describe the newly mounted row, not the previous visit.
                guard !rows.frames.contains(where: { $0.id == newest }) else {
                    XCTFail("The first room's previous row is still reported visible")
                    return
                }
                rows.onlyRowID = newest
                startMeasuring()
                let opened = rooms.selectAndWaitForFirstScreen(first, newest: newest, rows: rows)
                stopMeasuring()

                XCTAssertTrue(opened, "The newest row did not appear on the first screen")
                // Complete the fill outside the measurement.
                XCTAssertTrue(rooms.settleTimeline(timeline, range: range, count: count, requiresLiveEdge: true))
            }
        }
    }

    func testScrollingUpThroughUnbuiltRows() throws {
        try measureTimelineScrolling(.up)
    }

    func testScrollingBackDownThroughBuiltRows() throws {
        try measureTimelineScrolling(.down, after: [.up])
    }

    func testScrollingUpThroughBuiltRows() throws {
        try measureTimelineScrolling(.up, after: [.up, .down])
    }

    func testScrollingUpWithLiveRows() throws {
        try measureTimelineScrolling(.up, liveRows: true)
    }

    /// GIFs arrive as bare links with no dimensions. The offscreen host
    /// measures scrolling and image realization. Playback needs a visible window.
    func testScrollingThroughInlineGIFsWithLiveRows() throws {
        let gif = try XCTUnwrap(PerformanceImageProtocol.gifData)
        XCTAssertTrue(AnimatedImageMedia.isAnimated(data: gif))
        try withTimelineHostedRoom(keepsRowsLive: true, rowCount: 64) { room in
            let directory = PerformanceImageProtocol.file.url.deletingLastPathComponent()
            let urls = (0..<24).map { directory.appendingPathComponent("motion-\($0).gif") }
            let messages = urls.enumerated().map { index, url in
                SampleSession.performanceLiveMessage(in: room.timeline.conversation.jid, index: index, body: url.absoluteString)
            }
            room.sample.coordinator.timelines.ingest(contentsOf: messages)
            // Position the sweep after the burst has been published. As
            // each URL acquires dimensions, the document's end can move
            // past the offset reached by the automatic arrival scroll.
            let revision = room.timeline.revision
            XCTAssertTrue(room.settle { room.state?.revision == revision })
            let newest = try XCTUnwrap(urls.last)
            for _ in 0..<4 {
                room.scroll(to: .bottom)
                room.rest()
                if room.newestIsVisible && room.imageStore.cached(newest) == gif { break }
            }
            let height = room.scrollView.contentView.documentRect.height
            XCTAssertTrue(room.newestIsVisible, "Expected the last row at offset \(room.offset) of \(height)")
            XCTAssertEqual(room.imageStore.cached(newest), gif, "The newest GIF did not load")

            let sweep = TimelineScrollSweep(scrollView: room.scrollView, hostView: room.content)
            let result = sweep.run(.up, steps: 9)
            recordScrollSweep(result)
            XCTAssertTrue(result.checkNotClamped("Inline GIFs", allowingTheEnd: false))
            XCTAssertTrue(
                room.settle {
                    !room.newestIsVisible
                        && room.rowFrames.contains { frame in
                            guard let position = room.timeline.feedIndex.position(of: frame.id),
                                let url = MessageMedia.inlineImageURL(of: room.timeline.feedItem(at: position))
                            else { return false }
                            return room.imageStore.cached(url) == gif
                        }
                })
            XCTAssertEqual(room.state?.mode, .live)
        }
    }

    func testScrollingBackDownWithLiveRows() throws {
        try measureTimelineScrolling(.down, after: [.up], liveRows: true)
    }

    func testScrollingBackUpWithLiveRows() throws {
        try measureTimelineScrolling(.up, after: [.up, .down], liveRows: true)
    }

    func testAppendingAMessageInTheVisibleRoom() throws {
        try measurePlainArrival()
    }

    func testAppendingAMessageInTheVisibleRoomWithLiveRows() throws {
        try measurePlainArrival(liveRows: true)
    }

    private func measurePlainArrival(liveRows: Bool = false) throws {
        try measureRoomFeedChanges(liveRows: liveRows) { room, iteration in
            [SampleSession.performanceLiveMessage(in: room, index: iteration, body: "Build \(iteration) is green.")]
        }
    }

    func testAppendingAMarkdownMessageInTheVisibleRoom() throws {
        try measureMarkdownArrival()
    }

    func testAppendingAMarkdownMessageInTheVisibleRoomWithLiveRows() throws {
        try measureMarkdownArrival(liveRows: true)
    }

    private func measureMarkdownArrival(liveRows: Bool = false) throws {
        let draft = Draft(text: """
            **Release update**

            The server tests are green. Please check chat history on each device.

            Once the remaining changes land on `main`, we can tag the build and post the notes.
            """)
        let composed = try XCTUnwrap(MessageComposer.compose(draft))
        XCTAssertFalse(composed.options.markupSpans.isEmpty)
        try measureRoomFeedChanges(liveRows: liveRows) { room, iteration in
            [SampleSession.performanceLiveMessage(
                in: room, index: iteration, body: composed.body, markupSpans: composed.options.markupSpans
            )]
        }
    }

    func testPrependingAnOlderPageInTheVisibleRoom() throws {
        try measureRoomFeedChanges(prepending: true) { room, iteration in
            let end = -50 * iteration
            return SampleSession.performanceMessages(
                in: room, indices: (end - 50)..<end, image: PerformanceImageProtocol.file
            )
        }
    }

    func testGrowingTheVisibleRoomWindow() throws {
        try withLoadedRooms(observeTimeline: true) { rooms in
            let timeline = rooms.sample.coordinator.timelines.timeline(for: .room(SampleSession.performanceRooms[0]))
            let scroll = try XCTUnwrap(HostedSplitShell.timelineScrollView(in: rooms.content))
            let olderEdge: VerticalEdge = rooms.sample.app.preferences.messageOrder.isNewestFirst ? .bottom : .top
            let sizes = TimelineWindow.Sizes.standard
            let count = timeline.feedIndex.count
            var expectedRange = (count - sizes.size)..<count
            guard rooms.settleTimeline(timeline, range: expectedRange, count: count, requiresLiveEdge: true) else {
                XCTFail("The timeline did not settle at its initial live edge")
                return
            }

            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions(manual: true)) {
                let before = expectedRange
                expectedRange = max(0, before.lowerBound - sizes.growStep)..<count

                startMeasuring()
                // The lazy stack can revise its estimate of the end as it lays out the button.
                for _ in 0..<3 where rooms.renderedTimeline(timeline.conversation)?.range == before {
                    HostedSplitShell.scrollTimeline(scroll, to: olderEdge)
                    _ = HostedSplitShell.settleLayout(of: rooms.content) { true }
                }
                let settled = rooms.settleTimeline(timeline, range: expectedRange, count: count)
                stopMeasuring()

                let actual = rooms.renderedTimeline(timeline.conversation)?.range.description ?? "no range"
                XCTAssertTrue(settled, "Expected one grow to \(expectedRange), got \(actual)")
            }
        }
    }

    func testPresenceChangingInAnotherRoom() throws {
        try withLoadedRooms { rooms in
            let first = ConversationID.room(SampleSession.performanceRooms[0])
            let other = SampleSession.performanceRooms[1]
            var iteration = 0
            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions()) {
                let nick = "mika-\(iteration)"
                iteration += 1
                rooms.sample.occupy(other, nick: nick, jid: SampleSession.mika, affiliation: .member)
                XCTAssertTrue(HostedSplitShell.settleLayout(of: rooms.content) {
                    rooms.renderedSelection() == first && rooms.sample.coordinator.presence.occupant(named: nick, in: other) != nil
                })
            }
        }
    }

    /// Someone who wrote none of the loaded messages: every row on screen
    /// reads the room's occupants, and none has anything new to show.
    func testPresenceChangingInTheVisibleRoom() throws {
        try withLoadedRooms { rooms in
            let first = SampleSession.performanceRooms[0]
            var iteration = 0
            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions()) {
                let nick = "theo-\(iteration)"
                iteration += 1
                rooms.sample.occupy(first, nick: nick, jid: SampleSession.theo, affiliation: .member)
                XCTAssertTrue(HostedSplitShell.settleLayout(of: rooms.content) {
                    rooms.renderedSelection() == .room(first) && rooms.sample.coordinator.presence.occupant(named: nick, in: first) != nil
                })
            }
        }
    }

    private func measureTimelineScrolling(
        _ direction: TimelineScrollSweep.Direction, after preparation: [TimelineScrollSweep.Direction] = [],
        liveRows: Bool = false
    ) throws {
        // Use the same ten screens in either mode. The sweep checks that
        // it never clamps at the older end or leaves the measured mode.
        let stepCount = 30
        try withLoadedRooms(observeTimeline: true, liveRows: liveRows) { rooms in
            let preferences = rooms.sample.app.preferences
            let previousOrder = preferences.messageOrder
            let wasCompact = preferences.compactMessages
            preferences.messageOrder = .chat
            preferences.compactMessages = false
            defer {
                preferences.messageOrder = previousOrder
                preferences.compactMessages = wasCompact
            }

            let conversation = ConversationID.room(SampleSession.performanceRooms[0])
            let other = ConversationID.room(SampleSession.performanceRooms[1])
            let timeline = rooms.sample.coordinator.timelines.timeline(for: conversation)
            let count = timeline.feedIndex.count
            let sizes: TimelineWindow.Sizes = liveRows ? TimelineListMode.liveWindow : .standard
            let range = (count - sizes.size)..<count

            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions(manual: true)) {
                // Switching away destroys the list so each iteration starts with fresh rows.
                guard rooms.selectAndSettle(other), rooms.selectAndSettle(conversation) else {
                    XCTFail("The performance room did not finish reopening")
                    return
                }
                guard rooms.settleTimeline(timeline, range: range, count: count, requiresLiveEdge: true) else {
                    XCTFail("The reopened timeline did not settle at its live edge with rows \(range)")
                    return
                }
                guard let scrollView = HostedSplitShell.timelineScrollView(in: rooms.content) else {
                    XCTFail("The reopened timeline has no scroll view")
                    return
                }
                let sweep = TimelineScrollSweep(scrollView: scrollView, hostView: rooms.content)
                guard sweep.stepDistance > 1 else {
                    XCTFail("The reopened timeline's readable viewport is too short to scroll in measurable steps")
                    return
                }

                for leg in preparation {
                    guard sweep.run(leg, steps: stepCount)
                        .checkNotClamped("Preparation \(leg)", allowingTheEnd: leg == .down) else { return }
                    let state = rooms.renderedTimeline(conversation)
                    guard state?.range == range, !liveRows || state?.mode == .live else {
                        XCTFail("Preparation \(leg) left the newest \(range.count) rows or the measured mode")
                        return
                    }
                }
                startMeasuring()
                let result = sweep.run(direction, steps: stepCount)
                stopMeasuring()

                _ = result.checkNotClamped("Measured sweep \(direction)", allowingTheEnd: direction == .down)
                XCTAssertEqual(rooms.renderedTimeline(conversation)?.range, range)
                if liveRows { XCTAssertEqual(rooms.renderedTimeline(conversation)?.mode, .live) }
                recordScrollSweep(result)
            }
        }
    }

    private func recordScrollSweep(_ result: TimelineScrollSweep.Result) {
        let times = result.steps.map(\.milliseconds)
        let total = times.reduce(0, +)
        let shifts = result.layoutShifts
        let summary = String(
            format: "%ld steps, %.2f ms total, %.2f ms mean per screen, %.2f ms worst step, %ld over 16 ms; "
                + "layout moved the list in %ld steps, %.0f pt at worst",
            times.count, total, total * 3 / Double(times.count), times.max() ?? 0, times.count(where: { $0 > 16 }),
            shifts.count(where: { $0 > 1 }), shifts.max() ?? 0
        )
        let stepTimes = times.map { String(format: "%.2f", $0) }.joined(separator: ", ")
        let attachment = XCTAttachment(string: "\(summary)\nStep times in order (ms)\n\(stepTimes)")
        attachment.name = "Timeline scroll sweep"
        attachment.lifetime = .keepAlways
        add(attachment)
        print(summary)
    }

    private func measureRoomFeedChanges(
        prepending: Bool = false, liveRows: Bool = false, messages: (BareJID, Int) -> [WireMessage]
    ) throws {
        try withLoadedRooms(observeTimeline: true, liveRows: liveRows) { rooms in
            let room = SampleSession.performanceRooms[0]
            let timelines = rooms.sample.coordinator.timelines
            let timeline = timelines.timeline(for: .room(room))
            let initialCount = timeline.feedIndex.count
            XCTAssertEqual(initialCount, 2_000)
            let sizes: TimelineWindow.Sizes = liveRows ? TimelineListMode.liveWindow : .standard
            let initialStart = initialCount - sizes.size
            guard rooms.settleTimeline(
                timeline, range: initialStart..<initialCount, count: initialCount, requiresLiveEdge: true
            ) else {
                XCTFail("The timeline did not settle at its initial live edge")
                return
            }

            var expectedStart = initialStart
            var iteration = 0
            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions(manual: true)) {
                let batch = messages(room, iteration)
                iteration += 1
                let expectedCount = timeline.feedIndex.count + batch.count
                if prepending { expectedStart += batch.count }
                let expectedRange = expectedStart..<expectedCount

                startMeasuring()
                if let message = batch.first, message.isLive, batch.count == 1 {
                    timelines.ingest(message)
                } else {
                    timelines.ingest(contentsOf: batch)
                }
                let settled = rooms.settleTimeline(
                    timeline, range: expectedRange, count: expectedCount, requiresLiveEdge: true
                )
                stopMeasuring()

                let rendered = rooms.renderedTimeline(timeline.conversation)
                let actual = "\(rendered?.range.description ?? "no range"), at live edge \(String(describing: rendered?.isAtLiveEdge)), scroll pending \(String(describing: rendered?.isScrollPending)), revision \(String(describing: rendered?.revision)) of \(timeline.revision)"
                XCTAssertTrue(
                    settled,
                    "Expected \(expectedRange) of \(expectedCount) rows, got \(actual) of \(timeline.feedIndex.count)"
                )
            }
        }
    }

    private static func layoutOptions(manual: Bool = false) -> XCTMeasureOptions {
        let options = XCTMeasureOptions()
        options.iterationCount = 3
        if manual { options.invocationOptions = [.manuallyStart, .manuallyStop] }
        return options
    }

    private func loadedSample(performanceSignposts: PerformanceSignposts = PerformanceSignposts()) -> SampleSession {
        let sample = SampleSession(timelineCapacity: 4_000, performanceSignposts: performanceSignposts)
        sample.seedPerformanceRooms(image: PerformanceImageProtocol.file)
        return sample
    }

    private func withLoadedRooms(
        observeTimeline: Bool = false, liveRows: Bool = false, rowProbe: TimelineRowProbe? = nil,
        _ body: (LoadedRooms) throws -> Void
    ) throws {
        let opens = OpenCounter()
        let sample = loadedSample(performanceSignposts: PerformanceSignposts { event in
            if event == .end(.openConversation) { opens.count += 1 }
        })
        let first = ConversationID.room(SampleSession.performanceRooms[0])
        let second = ConversationID.room(SampleSession.performanceRooms[1])
        for conversation in [first, second] {
            XCTAssertEqual(sample.coordinator.timelines.timeline(for: conversation).feedItems.count, 2_000)
        }
        let previousOrder = sample.app.preferences.messageOrder
        if liveRows { sample.app.preferences.messageOrder = .chat }
        defer { if liveRows { sample.app.preferences.messageOrder = previousOrder } }
        sample.navigation.selection = first

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [PerformanceImageProtocol.self]
        let imageSession = URLSession(configuration: configuration)
        defer { imageSession.invalidateAndCancel() }
        var renderedSelection: ConversationID?
        var renderedTimeline: (conversation: ConversationID, state: TimelineRenderState)?
        let window = HostedSplitShell.makeWindow(
            for: sample, imageStore: RemoteImageStore(session: imageSession),
            timelineKeepsNewestRowsLive: liveRows, timelineRowProbe: rowProbe,
            timelineDidRender: observeTimeline ? { conversation, state, _ in
                renderedTimeline = (conversation, state)
            } : nil
        ) {
            renderedSelection = $0
        }
        defer { HostedSplitShell.close(window) }
        let content = try XCTUnwrap(window.contentView)
        let rooms = LoadedRooms(
            sample: sample, content: content, opens: opens, renderedSelection: { renderedSelection },
            observesTimeline: observeTimeline, liveRows: liveRows, renderedTimeline: { conversation in
                guard let renderedTimeline, renderedTimeline.conversation == conversation else { return nil }
                return renderedTimeline.state
            }
        )
        // A finished open confirms the screen mounted beyond the shell seeing the selection.
        guard HostedSplitShell.settleLayout(of: content, until: { renderedSelection == first && opens.count > 0 }) else {
            XCTFail("The initial conversation did not finish mounting: opens \(opens.count), rendered \(renderedSelection == first), pending layout \(HostedSplitShell.hasPendingLayout(content))")
            return
        }
        // Each room's first visit also loads its history outside the measurements.
        for conversation in [second, first] {
            guard rooms.selectAndSettle(conversation) else {
                XCTFail("The conversation did not finish mounting")
                return
            }
        }
        try body(rooms)
    }

    @MainActor
    private struct LoadedRooms {
        let sample: SampleSession
        let content: NSView
        let opens: OpenCounter
        let renderedSelection: () -> ConversationID?
        let observesTimeline: Bool
        let liveRows: Bool
        let renderedTimeline: (ConversationID) -> TimelineRenderState?

        func selectAndSettle(_ conversation: ConversationID) -> Bool {
            let opened = opens.count
            sample.navigation.selection = conversation
            return HostedSplitShell.settleLayout(of: content) {
                guard renderedSelection() == conversation, opens.count > opened else { return false }
                guard observesTimeline else { return true }
                guard let state = renderedTimeline(conversation), !state.isScrollPending else { return false }
                return state.revision == sample.coordinator.timelines.timeline(for: conversation).revision
            }
        }

        func selectAndWaitForFirstScreen(
            _ conversation: ConversationID, newest: String, rows: TimelineRowProbe
        ) -> Bool {
            sample.navigation.selection = conversation
            let deadline = ContinuousClock.now + .seconds(30)
            // Unlike settleLayout, do not wait for quiet layout: older chunks are
            // deliberately still being inserted after the first screen appears.
            repeat {
                HostedSplitShell.flushLayout(of: content)
                if renderedSelection() == conversation,
                   let state = renderedTimeline(conversation), state.mode == .live,
                   state.renderedRange.upperBound == state.range.upperBound,
                   state.rowIDs.last == newest,
                   rows.frames.contains(where: { $0.id == newest }) {
                    return true
                }
            } while ContinuousClock.now < deadline
            return false
        }

        func settleTimeline(
            _ timeline: ConversationTimeline, range: Range<Int>, count: Int, requiresLiveEdge: Bool = false
        ) -> Bool {
            HostedSplitShell.settleLayout(of: content) {
                guard let state = renderedTimeline(timeline.conversation) else { return false }
                if liveRows, state.mode != .live || state.renderedRange != range { return false }
                return state.range == range && state.entryCount == range.count
                    && state.revision == timeline.revision && timeline.feedIndex.count == count
                    && !state.isScrollPending && (!requiresLiveEdge || state.isAtLiveEdge)
            }
        }
    }

    func testPrependingAnOlderHistoryPage() {
        let room = SampleSession.performanceRooms[0]
        let conversation = ConversationID.room(room)
        let image = PerformanceImageProtocol.file
        let retained = SampleSession.performanceMessages(in: room, indices: 0..<2_000, image: image)
        let page = SampleSession.performanceMessages(in: room, indices: -50..<0, image: image)

        let options = XCTMeasureOptions()
        options.iterationCount = 3
        options.invocationOptions = [.manuallyStart, .manuallyStop]
        measure(metrics: [XCTClockMetric()], options: options) {
            let store = TimelineStore()
            store.account = SampleSession.ana
            store.ingest(contentsOf: retained)
            let timeline = store.timeline(for: conversation)
            XCTAssertEqual(timeline.items.count, 2_000)

            startMeasuring()
            store.ingest(contentsOf: page)
            stopMeasuring()

            XCTAssertEqual(timeline.items.count, 2_050)
            XCTAssertEqual(timeline.items.prefix(50).map(\.id), page.compactMap { $0.identity.stanzaID?.id })
        }
    }

    func testOpeningAndPublishingEmitSignpostIntervals() async {
        let (events, recorder) = AsyncStream<PerformanceSignposts.Event>.makeStream()
        let coordinator = SessionCoordinator(
            account: me, port: FakePort(),
            performanceSignposts: PerformanceSignposts(recorder: { recorder.yield($0) })
        )
        let message = roomMessage("A room update", from: "mika", stanzaID: "performance-signpost")
        coordinator.timelines.ingest(contentsOf: [message])
        await coordinator.open(roomConversation, screen: ConversationScreenID())
        recorder.finish()

        var recorded: [PerformanceSignposts.Event] = []
        for await event in events { recorded.append(event) }
        XCTAssertEqual(recorded, [
            .begin(.timelinePublish), .end(.timelinePublish),
            .begin(.openConversation), .end(.openConversation),
        ])
    }
}

@MainActor
private struct TimelineScrollSweep {
    enum Direction { case up, down }

    struct Step {
        let requestedOffset: CGFloat
        let scrolledOffset: CGFloat
        let laidOutOffset: CGFloat
        let milliseconds: Double
    }

    struct Result {
        let steps: [Step]

        /// How far layout moved the list after a step put it where it was asked to be. A lazy
        /// stack does this when rows it had only estimated turn out a different height.
        var layoutShifts: [CGFloat] { steps.map { abs($0.laidOutOffset - $0.scrolledOffset) } }

        /// A step that could not go the whole distance did less work, so it must not pass as
        /// cheap. Toward the newest rows the list may end early if layout shortened it.
        func checkNotClamped(_ label: String, allowingTheEnd: Bool) -> Bool {
            for (index, step) in steps.enumerated() where abs(step.scrolledOffset - step.requestedOffset) > 1 {
                if allowingTheEnd { return true }
                XCTFail("\(label) was stopped at step \(index + 1): asked for \(step.requestedOffset), got \(step.scrolledOffset)")
                return false
            }
            return true
        }
    }

    let scrollView: NSScrollView
    let hostView: NSView
    let stepDistance: CGFloat

    init(scrollView: NSScrollView, hostView: NSView) {
        self.scrollView = scrollView
        self.hostView = hostView
        let insets = scrollView.contentInsets
        stepDistance = (scrollView.contentView.bounds.height - insets.top - insets.bottom) / 3
    }

    func run(_ direction: Direction, steps count: Int) -> Result {
        let clip = scrollView.contentView
        let sign: CGFloat = (direction == .up) == clip.isFlipped ? -1 : 1
        var steps: [Step] = []
        steps.reserveCapacity(count)
        for _ in 0..<count {
            let started = ProcessInfo.processInfo.systemUptime
            // From wherever the last step's layout left the list: a lazy stack re-estimates the
            // document as it builds rows, so an offset planned at the start means nothing later.
            let before = clip.bounds.minY
            let target = before + sign * stepDistance
            let limits = HostedSplitShell.timelineScrollLimits(in: scrollView)
            HostedSplitShell.scrollTimeline(scrollView, toOffset: min(max(target, limits.lowerBound), limits.upperBound))
            let scrolled = clip.bounds.minY
            // One pass services the deferred layout work for this step inside the measurement.
            HostedSplitShell.flushLayout(of: hostView)
            let laidOut = clip.bounds.minY
            let milliseconds = (ProcessInfo.processInfo.systemUptime - started) * 1_000
            steps.append(Step(
                requestedOffset: target, scrolledOffset: scrolled, laidOutOffset: laidOut, milliseconds: milliseconds
            ))
        }
        return Result(steps: steps)
    }
}

/// Conversations the session finished opening. Written and read on the main actor.
private final class OpenCounter: @unchecked Sendable {
    var count = 0
}

/// Lets rows decode still and animated images through the normal preview loader without network traffic.
final class PerformanceImageProtocol: URLProtocol {
    static let file = SharedFile(
        url: URL(string: "https://media.waddle.test/performance.png")!,
        mediaType: "image/png", width: 96, height: 64, disposition: .inline
    )

    static let gifData = try? encodedPicture(.gif, size: CGSize(width: 480, height: 360), delays: Array(repeating: 0.04, count: 100))

    private static let imageData: Data = {
        let width = 96
        let height = 64
        let context = CGContext(
            data: nil, width: width, height: height, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpace(name: CGColorSpace.sRGB)!, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        )!
        context.setFillColor(red: 0.15, green: 0.45, blue: 0.7, alpha: 1)
        context.fill(CGRect(x: 0, y: 0, width: width, height: height))
        context.setFillColor(red: 0.95, green: 0.8, blue: 0.4, alpha: 1)
        context.fillEllipse(in: CGRect(x: 30, y: 14, width: 36, height: 36))
        let data = NSMutableData()
        let destination = CGImageDestinationCreateWithData(data, "public.png" as CFString, 1, nil)!
        CGImageDestinationAddImage(destination, context.makeImage()!, nil)
        CGImageDestinationFinalize(destination)
        return data as Data
    }()

    override class func canInit(with request: URLRequest) -> Bool { true }

    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        guard let url = request.url, url.deletingLastPathComponent() == Self.file.url.deletingLastPathComponent() else {
            client?.urlProtocol(self, didFailWithError: URLError(.resourceUnavailable))
            return
        }
        let animated = url.pathExtension == "gif"
        guard let data = animated ? Self.gifData : Self.imageData else {
            client?.urlProtocol(self, didFailWithError: URLError(.cannotDecodeContentData))
            return
        }
        let response = HTTPURLResponse(
            url: url, statusCode: 200, httpVersion: nil,
            headerFields: ["Content-Type": animated ? "image/gif" : "image/png", "Content-Length": "\(data.count)"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
#endif
