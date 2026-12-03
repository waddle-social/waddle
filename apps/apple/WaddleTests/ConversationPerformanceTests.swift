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
        try measureRoomFeedChanges { iteration in
            let index = 2_001 + iteration
            return index..<(index + 1)
        }
    }

    func testPrependingAnOlderPageInTheVisibleRoom() throws {
        try measureRoomFeedChanges { iteration in
            let end = -50 * iteration
            return (end - 50)..<end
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

    private func measureRoomFeedChanges(indices: (Int) -> Range<Int>) throws {
        try withLoadedRooms { rooms in
            let room = SampleSession.performanceRooms[0]
            let timelines = rooms.sample.coordinator.timelines
            let timeline = timelines.timeline(for: .room(room))
            XCTAssertEqual(timeline.feedItems.count, 2_000)
            let document = try XCTUnwrap(HostedSplitShell.timelineDocument(in: rooms.content))
            var iteration = 0
            measure(metrics: [XCTClockMetric()], options: Self.layoutOptions(manual: true)) {
                let range = indices(iteration)
                iteration += 1
                let messages = SampleSession.performanceMessages(in: room, indices: range, image: PerformanceImageProtocol.file)
                let expectedCount = timeline.feedItems.count + range.count
                let originalHeight = document.bounds.height

                startMeasuring()
                timelines.ingest(contentsOf: messages)
                let settled = HostedSplitShell.settleLayout(of: rooms.content) {
                    timeline.items.count == expectedCount && document.bounds.height != originalHeight
                }
                stopMeasuring()

                XCTAssertTrue(settled, "The visible timeline did not settle at \(expectedCount) rows")
                XCTAssertEqual(timeline.feedItems.count, expectedCount)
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

    private func withLoadedRooms(_ body: (LoadedRooms) throws -> Void) throws {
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
        let window = HostedSplitShell.makeWindow(for: sample, imageStore: RemoteImageStore(session: imageSession)) {
            renderedSelection = $0
        }
        defer { HostedSplitShell.close(window) }
        let content = try XCTUnwrap(window.contentView)
        let rooms = LoadedRooms(sample: sample, content: content, opens: opens, renderedSelection: { renderedSelection })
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

        func selectAndSettle(_ conversation: ConversationID) -> Bool {
            let opened = opens.count
            sample.navigation.selection = conversation
            return HostedSplitShell.settleLayout(of: content) { renderedSelection() == conversation && opens.count > opened }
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

/// Conversations the session finished opening. Written and read on the main actor.
private final class OpenCounter: @unchecked Sendable {
    var count = 0
}

/// Lets rows decode a small still image through the normal preview loader without network traffic.
private final class PerformanceImageProtocol: URLProtocol {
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
