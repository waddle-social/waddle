#if os(macOS)
import AppKit
import ImageIO
import SwiftUI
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
        try withLoadedRooms { rooms in
            let first = ConversationID.room(SampleSession.performanceRooms[0])
            let second = ConversationID.room(SampleSession.performanceRooms[1])
            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions()) {
                let selection = rooms.sample.navigation.selection == first ? second : first
                XCTAssertTrue(rooms.selectAndSettle(selection))
            }
        }
    }

    func testAppendingAMessageInTheVisibleRoom() throws {
        try measureRoomFeedChanges { room, iteration in
            [SampleSession.performanceLiveMessage(in: room, index: iteration, body: "Build \(iteration) is green.")]
        }
    }

    func testAppendingAMarkdownMessageInTheVisibleRoom() throws {
        let draft = Draft(text: """
            **Release update**

            The server tests are green. Please check chat history on each device.

            Once the remaining changes land on `main`, we can tag the build and post the notes.
            """)
        let composed = try XCTUnwrap(MessageComposer.compose(draft))
        XCTAssertFalse(composed.options.markupSpans.isEmpty)
        try measureRoomFeedChanges { room, iteration in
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

    func testSlidingTheVisibleRoomWindow() throws {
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
                let start = expectedRange.lowerBound - sizes.step
                expectedRange = start..<(start + sizes.size)

                startMeasuring()
                // Just inside the end, as a reader arrives there, with the top row partly out of
                // view. After a slide the reader is left where they were, so the same offset
                // shows no new row: move a little further until the window slides.
                let third = scroll.contentView.bounds.height / 3
                let before = rooms.renderedTimeline(timeline.conversation)?.state.range
                for inset in [third, third + 13, 0] where rooms.renderedTimeline(timeline.conversation)?.state.range == before {
                    HostedSplitShell.scrollTimeline(scroll, to: olderEdge, inset: inset)
                    _ = HostedSplitShell.settleLayout(of: rooms.content) { true }
                }
                let settled = rooms.settleTimeline(timeline, range: expectedRange, count: count)
                stopMeasuring()

                let rendered = rooms.renderedTimeline(timeline.conversation)
                let actual = rendered?.state.range.description ?? "no range"
                XCTAssertTrue(settled, "Expected one slide to \(expectedRange), got \(actual)")
                guard settled, let rendered else { return }
                guard let anchor = rendered.state.slideAnchor else {
                    XCTFail("The slide to \(expectedRange) did not record a visible anchor")
                    return
                }
                guard let row = rendered.measurements.rows.first(where: { $0.id == anchor.id }) else {
                    XCTFail("Anchor row \(anchor.id) disappeared after the slide to \(expectedRange)")
                    return
                }
                let delta = row.top - anchor.top
                XCTAssertEqual(delta, 0, accuracy: 1, "Anchor row \(anchor.id) moved \(delta) pt")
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

    private func measureRoomFeedChanges(
        prepending: Bool = false, messages: (BareJID, Int) -> [WireMessage]
    ) throws {
        try withLoadedRooms(observeTimeline: true) { rooms in
            let room = SampleSession.performanceRooms[0]
            let timelines = rooms.sample.coordinator.timelines
            let timeline = timelines.timeline(for: .room(room))
            let initialCount = timeline.feedIndex.count
            XCTAssertEqual(initialCount, 2_000)
            let initialStart = initialCount - TimelineWindow.Sizes.standard.size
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
                let frames = rendered.map { HostedSplitShell.timelineRowFrames(in: $0.measurements) } ?? []
                let actual = "\(rendered?.state.range.description ?? "no range"), at live edge \(String(describing: rendered?.state.isAtLiveEdge)), restoring \(String(describing: rendered?.state.isRestoring)), newest on screen \(frames.contains { $0.id == timeline.feedIndex.ids.last }), \(frames.count) rows on screen, revision \(String(describing: rendered?.state.revision)) of \(timeline.revision)"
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

    private func withLoadedRooms(observeTimeline: Bool = false, _ body: (LoadedRooms) throws -> Void) throws {
        let opens = OpenCounter()
        let sample = loadedSample(performanceSignposts: PerformanceSignposts { event in
            if event == .end(.openConversation) { opens.count += 1 }
        })
        let first = ConversationID.room(SampleSession.performanceRooms[0])
        let second = ConversationID.room(SampleSession.performanceRooms[1])
        for conversation in [first, second] {
            XCTAssertEqual(sample.coordinator.timelines.timeline(for: conversation).feedItems.count, 2_000)
        }
        sample.navigation.selection = first

        let configuration = URLSessionConfiguration.ephemeral
        configuration.protocolClasses = [PerformanceImageProtocol.self]
        let imageSession = URLSession(configuration: configuration)
        defer { imageSession.invalidateAndCancel() }
        var renderedSelection: ConversationID?
        var renderedTimelines: [ConversationID: RenderedTimeline] = [:]
        let window = HostedSplitShell.makeWindow(
            for: sample, imageStore: RemoteImageStore(session: imageSession),
            timelineDidRender: observeTimeline ? { conversation, state, measurements, _ in
                renderedTimelines[conversation] = RenderedTimeline(state: state, measurements: measurements)
            } : nil
        ) {
            renderedSelection = $0
        }
        defer { HostedSplitShell.close(window) }
        let content = try XCTUnwrap(window.contentView)
        let rooms = LoadedRooms(
            sample: sample, content: content, opens: opens, renderedSelection: { renderedSelection },
            renderedTimeline: { renderedTimelines[$0] }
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
        let renderedTimeline: (ConversationID) -> RenderedTimeline?

        func selectAndSettle(_ conversation: ConversationID) -> Bool {
            let opened = opens.count
            sample.navigation.selection = conversation
            return HostedSplitShell.settleLayout(of: content) { renderedSelection() == conversation && opens.count > opened }
        }

        func settleTimeline(
            _ timeline: ConversationTimeline, range: Range<Int>, count: Int, requiresLiveEdge: Bool = false
        ) -> Bool {
            var previousFrames: [ThreadViewport.Row] = []
            return HostedSplitShell.settleLayout(of: content) {
                guard let rendered = renderedTimeline(timeline.conversation) else { return false }
                let state = rendered.state
                let frames = HostedSplitShell.timelineRowFrames(in: rendered.measurements)
                defer { previousFrames = frames }

                let newestVisible = frames.contains { $0.id == timeline.feedIndex.ids.last }
                return state.range == range && state.entryCount == range.count
                    && state.revision == timeline.revision && timeline.feedIndex.count == count
                    && !state.isRestoring && !frames.isEmpty && frames == previousFrames
                    && (!requiresLiveEdge || (state.isAtLiveEdge && newestVisible))
            }
        }
    }

    private struct RenderedTimeline {
        let state: TimelineRenderState
        let measurements: ThreadViewportMeasurements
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

/// Conversations the session finished opening. Written and read on the main actor.
private final class OpenCounter: @unchecked Sendable {
    var count = 0
}

/// Lets rows decode a small still image through the normal preview loader without network traffic.
final class PerformanceImageProtocol: URLProtocol {
    static let file = SharedFile(
        url: URL(string: "https://media.waddle.test/performance.png")!,
        mediaType: "image/png", width: 96, height: 64, disposition: .inline
    )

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
        guard let url = request.url, url == Self.file.url else {
            client?.urlProtocol(self, didFailWithError: URLError(.resourceUnavailable))
            return
        }
        let data = Self.imageData
        let response = HTTPURLResponse(
            url: url, statusCode: 200, httpVersion: nil,
            headerFields: ["Content-Type": "image/png", "Content-Length": "\(data.count)"]
        )!
        client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
        client?.urlProtocol(self, didLoad: data)
        client?.urlProtocolDidFinishLoading(self)
    }

    override func stopLoading() {}
}
#endif
