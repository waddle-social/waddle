#if os(macOS)
import AppKit
import ImageIO
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class ConversationPerformanceTests: XCTestCase {
    func testSwitchingBetweenLoadedRooms() throws {
        let opens = OpenCounter()
        let sample = SampleSession(performanceSignposts: PerformanceSignposts { event in
            if event == .end(.openConversation) { opens.count += 1 }
        })
        sample.seedPerformanceRooms(image: PerformanceImageProtocol.file)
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
        let size = CGSize.desktop
        var renderedSelection: ConversationID?
        let view = sample.host(ObservedSplitShell { renderedSelection = $0 })
            .environment(\.remoteImageStore, RemoteImageStore(session: imageSession))
            .frame(width: size.width, height: size.height)
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size), styleMask: [.titled, .fullSizeContentView],
            backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: view)
        window.setContentSize(size)
        placeOffScreen(window)
        defer { window.close() }
        let content = try XCTUnwrap(window.contentView)
        guard settleLayout(of: content, until: { renderedSelection == first && opens.count >= 1 }) else {
            XCTFail("The initial conversation did not finish mounting: opens \(opens.count), rendered \(renderedSelection == first), pending layout \(hasPendingLayout(content))")
            return
        }
        // Each room's first visit also loads its history; the measured switches are all return visits.
        for conversation in [second, first] {
            let opened = opens.count
            sample.navigation.selection = conversation
            XCTAssertTrue(settleLayout(of: content, until: { renderedSelection == conversation && opens.count > opened }))
        }

        let options = XCTMeasureOptions()
        options.iterationCount = 3
        measure(metrics: [XCTClockMetric()], options: options) {
            let selection = sample.navigation.selection == first ? second : first
            let opened = opens.count
            sample.navigation.selection = selection
            XCTAssertTrue(settleLayout(of: content, until: { renderedSelection == selection && opens.count > opened }))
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

    /// The new screen opens its conversation once it is mounted, so a finished open
    /// says the switch reached the screen and not only the shell. A second quiet pass catches layout invalidated by SwiftUI after the first pass.
    private func settleLayout(of view: NSView, until didRender: () -> Bool) -> Bool {
        let deadline = ContinuousClock.now + .seconds(30)
        var wasSettled = false
        repeat {
            view.layoutSubtreeIfNeeded()
            view.displayIfNeeded()
            CATransaction.flush()
            _ = RunLoop.current.run(mode: .default, before: Date(timeIntervalSinceNow: 0.001))
            let isSettled = didRender() && !hasPendingLayout(view)
            if isSettled && wasSettled { return true }
            wasSettled = isSettled
        } while ContinuousClock.now < deadline
        return false
    }

    private func hasPendingLayout(_ view: NSView) -> Bool {
        view.needsLayout || view.subviews.contains(where: hasPendingLayout)
    }
}

/// Conversations the session finished opening. Written and read on the main actor.
private final class OpenCounter: @unchecked Sendable {
    var count = 0
}

/// Confirms the shell saw the selection before the test checks for quiet layout.
private struct ObservedSplitShell: View {
    @Environment(NavigationModel.self) private var navigation
    let didRender: (ConversationID?) -> Void

    var body: some View {
        SplitShell()
            .onChange(of: navigation.selection, initial: true) { _, selection in didRender(selection) }
    }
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
