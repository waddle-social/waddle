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

    private func checkViewport(order: Preferences.MessageOrder) async throws {
        let sample = SampleSession()
        let priorOrder = sample.app.preferences.messageOrder
        sample.app.preferences.messageOrder = order
        defer { sample.app.preferences.messageOrder = priorOrder }

        let thread = ThreadKey(room: SampleSession.releaseTrain, threadID: "viewport")
        let conversation = ConversationID.room(thread.room)
        let latest = ArchivePage(messages: (21...70).map(reply), first: "reply-21", isComplete: false)
        let older = ArchivePage(messages: (1...20).map(reply), first: "reply-1", isComplete: true)
        sample.port.threadHistoryResponse = { _, cursor in cursor == nil ? latest : older }

        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: CGSize(width: 420, height: 620)),
            styleMask: [.titled, .fullSizeContentView], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        let host = NSHostingController(rootView: sample.host(
            ThreadScreen(conversation: conversation, rootID: thread.threadID, clock: date(0))
                .environment(\.isInInspector, true)
                .frame(width: 420, height: 620)
        ))
        window.contentViewController = host
        window.setFrameOrigin(CGPoint(x: -20_000, y: -20_000))
        window.makeKeyAndOrderFront(nil)
        defer { window.close() }

        try await settle()
        let scroll = try XCTUnwrap(scrollViews(in: host.view).max { $0.frame.height < $1.frame.height })
        let newestFirst = order.isNewestFirst
        XCTAssertEqual(distanceFromLatest(scroll, newestFirst: newestFirst), 0, accuracy: 8)

        let wheel = try XCTUnwrap(CGEvent(
            scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1,
            wheel1: newestFirst ? -900 : 900, wheel2: 0, wheel3: 0
        ))
        scroll.scrollWheel(with: try XCTUnwrap(NSEvent(cgEvent: wheel)))
        try await settle()
        XCTAssertGreaterThan(distanceFromLatest(scroll, newestFirst: newestFirst), 200)
        let beforeOlder = distanceFromLatest(scroll, newestFirst: newestFirst)

        await sample.coordinator.loadOlderThreadHistory(thread)
        try await settle()
        XCTAssertEqual(sample.port.threadRequests.map(\.cursor), [nil, "reply-21"])
        XCTAssertEqual(distanceFromLatest(scroll, newestFirst: newestFirst), beforeOlder, accuracy: 8)

        let beforeNewer = try viewportPixels(in: host.view)
        var live = reply(71)
        live.source = .live
        sample.coordinator.timelines.ingest(live)
        try await settle()
        let afterNewer = try viewportPixels(in: host.view)
        if afterNewer != beforeNewer {
            for (name, data) in [("Before reply", beforeNewer), ("After reply", afterNewer)] {
                let attachment = XCTAttachment(data: data, uniformTypeIdentifier: "public.png")
                attachment.name = name
                add(attachment)
            }
            XCTFail("The rows in view moved when another reply arrived.")
        }

        let frame = host.view.convert(host.view.bounds, to: nil)
        let y = newestFirst ? frame.maxY - scroll.contentInsets.top - 28 : frame.minY + scroll.contentInsets.bottom + 28
        try click(at: CGPoint(x: frame.midX, y: y), in: window)
        try await settle()
        XCTAssertEqual(distanceFromLatest(scroll, newestFirst: newestFirst), 0, accuracy: 8)
    }

    private func viewportPixels(in view: NSView) throws -> Data {
        // The center contains only message rows in either order. The lazy
        // stack estimates offscreen heights, so document length can change
        // even when the messages on screen hold still.
        let rect = view.bounds.insetBy(dx: 48, dy: 245)
        let bitmap = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: rect))
        view.cacheDisplay(in: rect, to: bitmap)
        return try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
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
}
#endif
