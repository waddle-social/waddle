#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class ThreadViewportTests: XCTestCase {
    func testChatOrderKeepsTheViewportWhenOlderAndNewerRepliesArrive() async throws {
        try await checkViewport(order: .chat)
    }

    func testSocialOrderKeepsTheViewportWhenOlderAndNewerRepliesArrive() async throws {
        try await checkViewport(order: .social)
    }

    func testChatOrderKeepsTheVisiblePartOfATallRootWhenAnOlderPageArrives() async throws {
        let sample = SampleSession()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        sample.coordinator.timelines.ingest(tallRoot(lines: 32))
        sample.coordinator.timelines.ingest(reply(1))
        sample.coordinator.timelines.ingest(reply(2))
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        let root = try XCTUnwrap(timeline.item(withID: "viewport"))
        let older = try XCTUnwrap(timeline.item(withID: "reply-1"))
        let known = try XCTUnwrap(timeline.item(withID: "reply-2"))
        let fixture = HostedReplyTimeline(root: root, latest: known)
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: "viewport")

        try await withWindow(sample.host(fixture.view.environment(actions))) { view, window, scroll in
            try scrollBy(500, in: scroll)
            try await settle()
            if fixture.history != .loadingOlder {
                let frame = view.convert(view.bounds, to: nil)
                try click(at: CGPoint(x: frame.midX, y: frame.maxY - scroll.contentInsets.top - 38), in: window)
                try await settle()
            }
            if fixture.history != .loadingOlder {
                let attachment = XCTAttachment(
                    data: try viewportPixels(in: view, rect: view.bounds), uniformTypeIdentifier: "public.png"
                )
                attachment.name = "Older control and root"
                attachment.lifetime = .keepAlways
                add(attachment)
            }
            XCTAssertEqual(fixture.history, .loadingOlder)
            XCTAssertEqual(scroll.documentVisibleRect.minY + scroll.contentInsets.top, 0, accuracy: 8)
            let visibleRoot = try viewportPixels(in: view)

            fixture.finishOlderPage(with: older)
            try await settle()

            XCTAssertEqual(try viewportPixels(in: view), visibleRoot)
        }
    }

    func testFirstLiveReplyKeepsTheViewportInARootOnlyThread() async throws {
        try await checkFirstReply(archived: false)
    }

    func testInitialArchivePageKeepsTheViewportAfterTheReaderScrollsTheRoot() async throws {
        try await checkFirstReply(archived: true)
    }

    private func checkFirstReply(archived: Bool) async throws {
        let sample = SampleSession()
        sample.coordinator.timelines.ingest(tallRoot())
        let (waitForPage, releasePage) = AsyncStream<Void>.makeStream()
        if archived {
            let page = ArchivePage(messages: [reply(1)], first: "reply-1", isComplete: true)
            sample.port.threadHistoryResponse = { _, _ in
                for await _ in waitForPage {}
                return page
            }
        }
        defer { releasePage.finish() }

        try await withThread(sample, order: .chat) { view, window, scroll in
            try scrollBy(900, in: scroll)
            try await settle()
            XCTAssertGreaterThan(distanceFromLatest(scroll, newestFirst: false), 200)
            let visibleRoot = try viewportPixels(in: view)

            if archived {
                releasePage.finish()
            } else {
                var live = reply(1)
                live.source = .live
                sample.coordinator.timelines.ingest(live)
            }
            try await settle()

            XCTAssertEqual(try viewportPixels(in: view), visibleRoot)
            XCTAssertGreaterThan(distanceFromLatest(scroll, newestFirst: false), 200)
            try clickJumpToLatest(in: view, window: window, scroll: scroll, newestFirst: false)
            try await settle()
            XCTAssertEqual(distanceFromLatest(scroll, newestFirst: false), 0, accuracy: 8)
        }
    }

    func testSocialOrderLoadsOlderRepliesBeforeCrossingATallRoot() async throws {
        let sample = SampleSession()
        sample.coordinator.timelines.ingest(tallRoot())
        let latest = ArchivePage(messages: [reply(2)], first: "reply-2", isComplete: false)
        let older = ArchivePage(messages: [reply(1)], first: "reply-1", isComplete: true)
        sample.port.threadHistoryResponse = { _, cursor in cursor == nil ? latest : older }

        try await withThread(sample, order: .social) { _, _, scroll in
            XCTAssertEqual(sample.port.threadRequests.map(\.cursor), [nil, "reply-2"])
            XCTAssertLessThanOrEqual(distanceFromLatest(scroll, newestFirst: true), Theme.Spacing.l)
        }
    }

    private func checkViewport(order: Preferences.MessageOrder) async throws {
        let sample = SampleSession()
        let thread = ThreadKey(room: SampleSession.releaseTrain, threadID: "viewport")
        let latest = ArchivePage(messages: (21...70).map(reply), first: "reply-21", isComplete: false)
        let older = ArchivePage(messages: (1...20).map(reply), first: "reply-1", isComplete: true)
        sample.port.threadHistoryResponse = { _, cursor in cursor == nil ? latest : older }

        try await withThread(sample, order: order) { view, window, scroll in
            let newestFirst = order.isNewestFirst
            await waitForLayout(in: view, "Initial page is at the latest edge") {
                sample.coordinator.threadHistory.state(for: thread) == .ready(hasOlder: true)
                    && abs(self.distanceFromLatest(scroll, newestFirst: newestFirst)) <= 8
            }

            try scrollBy(newestFirst ? -900 : 900, in: scroll)
            await waitForLayout(in: view, "Reader has scrolled away from the latest edge") {
                self.distanceFromLatest(scroll, newestFirst: newestFirst) > 200
            }
            let beforeOlder = try viewportPixels(in: view)
            let heightBeforeOlder = scroll.contentView.documentRect.height

            await sample.coordinator.loadOlderThreadHistory(thread)
            // The 20 additional rows occupy more than one viewport.
            await waitForLayout(in: view, "Older page is in the scroll layout") {
                scroll.contentView.documentRect.height > heightBeforeOlder + scroll.documentVisibleRect.height
            }
            XCTAssertEqual(sample.port.threadRequests.map(\.cursor), [nil, "reply-21"])
            try assertViewport(in: view, matches: beforeOlder, after: "an older page arrived")

            let beforeNewer = try viewportPixels(in: view)
            let heightBeforeNewer = scroll.contentView.documentRect.height
            var live = reply(71)
            live.source = .live
            sample.coordinator.timelines.ingest(live)
            await waitForLayout(in: view, "Live reply is in the scroll layout") {
                scroll.contentView.documentRect.height != heightBeforeNewer
            }
            try assertViewport(in: view, matches: beforeNewer, after: "a live reply arrived")

            try clickJumpToLatest(in: view, window: window, scroll: scroll, newestFirst: newestFirst)
            await waitForLayout(in: view, "Jump to latest reached the latest edge") {
                abs(self.distanceFromLatest(scroll, newestFirst: newestFirst)) <= 8
            }
        }
    }

    private func withThread(
        _ sample: SampleSession,
        order: Preferences.MessageOrder,
        check: (NSView, NSWindow, NSScrollView) async throws -> Void
    ) async throws {
        let priorOrder = sample.app.preferences.messageOrder
        sample.app.preferences.messageOrder = order
        defer { sample.app.preferences.messageOrder = priorOrder }

        try await withWindow(sample.host(
            ThreadScreen(conversation: .room(SampleSession.releaseTrain), rootID: "viewport", clock: date(0))
                .environment(\.isInInspector, true)
        ), check: check)
    }

    private func withWindow(
        _ content: some View,
        check: (NSView, NSWindow, NSScrollView) async throws -> Void
    ) async throws {
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: CGSize(width: 420, height: 620)),
            styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        let host = NSHostingController(rootView: content
            .dynamicTypeSize(.accessibility1)
            .frame(width: 420, height: 620)
        )
        window.contentViewController = host
        window.setFrameOrigin(CGPoint(x: -20_000, y: -20_000))
        window.makeKeyAndOrderFront(nil)
        defer { window.close() }

        try await settle()
        let scroll = try XCTUnwrap(scrollViews(in: host.view).max { $0.frame.height < $1.frame.height })
        try await check(host.view, window, scroll)
    }

    private func scrollBy(_ delta: Int32, in scroll: NSScrollView) throws {
        let wheel = try XCTUnwrap(CGEvent(
            scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
            wheel1: delta, wheel2: 0, wheel3: 0
        ))
        scroll.scrollWheel(with: try XCTUnwrap(NSEvent(cgEvent: wheel)))
    }

    private func clickJumpToLatest(
        in view: NSView, window: NSWindow, scroll: NSScrollView, newestFirst: Bool
    ) throws {
        let frame = view.convert(view.bounds, to: nil)
        let y = newestFirst ? frame.maxY - scroll.contentInsets.top - 28 : frame.minY + scroll.contentInsets.bottom + 28
        try click(at: CGPoint(x: frame.midX, y: y), in: window)
    }

    private func viewportPixels(in view: NSView, rect: CGRect? = nil) throws -> Data {
        // The center contains only message rows in either order. The lazy
        // stack estimates offscreen heights, so document length can change
        // even when the messages on screen hold still.
        let rect = rect ?? view.bounds.insetBy(dx: 48, dy: 245)
        let bitmap = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: rect))
        view.cacheDisplay(in: rect, to: bitmap)
        return try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
    }

    private func assertViewport(in view: NSView, matches before: Data, after update: String) throws {
        let after = try viewportPixels(in: view)
        guard after != before else { return }
        for (name, data) in [("Before", before), ("After", after)] {
            let attachment = XCTAttachment(data: data, uniformTypeIdentifier: "public.png")
            attachment.name = name
            add(attachment)
        }
        XCTFail("The rows in view moved after \(update).")
    }

    private func waitForLayout(
        in view: NSView, _ description: String, until ready: @escaping @MainActor () -> Bool
    ) async {
        let predicate = NSPredicate { _, _ in
            MainActor.assumeIsolated {
                view.layoutSubtreeIfNeeded()
                return ready()
            }
        }
        let expectation = XCTNSPredicateExpectation(predicate: predicate, object: nil)
        expectation.expectationDescription = description
        await fulfillment(of: [expectation], timeout: 5)
    }

    private func click(at point: CGPoint, in window: NSWindow) throws {
        for type in [NSEvent.EventType.leftMouseDown, .leftMouseUp] {
            let event = try XCTUnwrap(NSEvent.mouseEvent(
                with: type, location: point, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil, eventNumber: 0, clickCount: 1, pressure: 1
            ))
            window.sendEvent(event)
        }
    }

    private func distanceFromLatest(_ scroll: NSScrollView, newestFirst: Bool) -> CGFloat {
        let visible = scroll.documentVisibleRect
        return newestFirst
            ? visible.minY + scroll.contentInsets.top
            : scroll.contentView.documentRect.maxY - visible.maxY + scroll.contentInsets.bottom
    }

    private func settle() async throws {
        try await Task.sleep(for: .milliseconds(350))
    }

    private func scrollViews(in view: NSView) -> [NSScrollView] {
        (view as? NSScrollView).map { [$0] } ?? view.subviews.flatMap(scrollViews(in:))
    }

    private func reply(_ number: Int) -> WireMessage {
        let id = "reply-\(number)"
        let room = SampleSession.releaseTrain
        return WireMessage(
            source: .archive(mamID: id), type: .groupchat, from: room.with(resource: number.isMultiple(of: 2) ? "Jo" : "Mika"),
            to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(stanzaIDs: [StanzaID(id: id, by: room)]),
            timestamp: date(-1_000 + Double(number)), body: "Reply \(number)", thread: "viewport"
        )
    }

    private func tallRoot(lines: Int = 50) -> WireMessage {
        let room = SampleSession.releaseTrain
        return WireMessage(
            source: .archive(mamID: "viewport"), type: .groupchat, from: room.with(resource: "Priya"),
            to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(stanzaIDs: [StanzaID(id: "viewport", by: room)]),
            timestamp: date(-2_000), body: (1...lines).map { "Release note \($0)" }.joined(separator: "\n")
        )
    }
}

@MainActor
@Observable
private final class HostedReplyTimeline {
    let root: TimelineItem
    private(set) var replies: [TimelineItem]
    private(set) var history = ThreadHistoryStore.State.ready(hasOlder: true)

    init(root: TimelineItem, latest: TimelineItem) {
        self.root = root
        replies = [latest]
    }

    var view: some View { Content(fixture: self) }

    private struct Content: View {
        let fixture: HostedReplyTimeline

        var body: some View {
            ThreadReplyTimeline(
                entries: TimelineFeedLayout.entries(
                    for: [fixture.root] + fixture.replies, unreadAnchorID: nil, groupingWindow: Theme.groupingWindow
                ),
                replies: fixture.replies, root: .row(id: fixture.root.presentationID), replyCount: fixture.replies.count,
                newestFirst: false, history: fixture.history,
                loadOlder: { fixture.history = .loadingOlder }, openGallery: { _ in }
            )
        }
    }

    func finishOlderPage(with reply: TimelineItem) {
        replies.insert(reply, at: 0)
        history = .ready(hasOlder: true)
    }
}
#endif
