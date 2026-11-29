#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageTextContextMenuTests: XCTestCase {
    func testSecondaryClickMergesTextAndMessageActionsOnlyOverWords() async throws {
        try await withMessage("Thursday works for me.") { host, _ in
            let words = try click(in: host, x: 96)
            for _ in 0..<2 {
                let menu = try XCTUnwrap(MessageTextContextMenu.withMergedMenu(for: words) { menu, _ in
                    Self.assertMessageActions(in: menu)
                    return menu
                })

                XCTAssertTrue(menu.items.contains { $0.action == #selector(NSText.copy(_:)) })
                XCTAssertNil(menu.item(withTitle: "Reply"))
                XCTAssertNil(menu.item(withTitle: "Copy text"))
            }

            let space = try click(in: host, x: host.bounds.maxX - 20)
            XCTAssertNil(MessageTextContextMenu.withMergedMenu(for: space) { menu, _ in menu })
        }
    }

    func testCoveringTextViewKeepsItsOwnControlClick() async throws {
        let cover = CoveringTextView()
        try await withMessage("Thursday works for me.", coveringTextView: cover) { host, window in
            let event = try click(in: host, x: 96, type: .leftMouseDown, modifiers: .control)
            XCTAssertTrue(hitView(for: event, in: host) === cover)
            let merged = MessageTextContextMenu.withMergedMenu(for: event) { _, _ in true }
            XCTAssertNil(merged)
            guard merged == nil else { return }
            await assertPassedThrough(event, window: window)
            XCTAssertEqual(cover.menu(for: event)?.items.map(\.title), ["Copy"])
        }
    }

    func testTextInASheetKeepsItsOwnContextMenu() async throws {
        try await withMessage("Thursday works for me.") { _, window in
            let editor = CoveringTextView()
            let sheet = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 260, height: 160),
                styleMask: [.titled], backing: .buffered, defer: false
            )
            sheet.isReleasedWhenClosed = false
            sheet.contentView = editor
            window.beginSheet(sheet, completionHandler: nil)
            defer {
                window.endSheet(sheet)
                sheet.close()
            }
            try await settle()
            let event = try click(in: editor, x: 96, type: .leftMouseDown, modifiers: .control)
            XCTAssertTrue(event.window === sheet)
            XCTAssertNil(MessageTextContextMenu.withMergedMenu(for: event) { _, _ in true })
            XCTAssertEqual(editor.menu(for: event)?.items.map(\.title), ["Copy"])
        }
    }

    func testOrdinaryClickIsNotSwallowedOverSelectableText() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            let event = try click(in: host, x: 96, type: .leftMouseDown)
            XCTAssertTrue(try XCTUnwrap(hitView(for: event, in: host)).responds(to: #selector(NSText.copy(_:))))
            await assertPassedThrough(event, window: window)
        }
    }

    func testControlClickOpensTheMergedLinkMenu() async throws {
        let url = try XCTUnwrap(URL(string: "https://example.com/handbook"))
        try await withMessage(url.absoluteString, markup: .link(url)) { host, _ in
            try await assertControlClickOpensMenu(in: host)
        }
    }

    func testQuotedTextHasAMergedMenu() async throws {
        try await withMessage("Thursday works for me.", markup: .blockquote) { host, _ in
            let event = try click(in: host, x: 108, type: .leftMouseDown, modifiers: .control)
            let merged = MessageTextContextMenu.withMergedMenu(for: event) { menu, _ in
                Self.assertMessageActions(in: menu)
                return true
            }
            XCTAssertEqual(merged, true)
        }
    }

    func testControlClickOpensTheMergedMenuInHorizontallyScrolledCode() async throws {
        let code = "let release = Thursday // " + String(repeating: "wide ", count: 40)
        try await withMessage(code, markup: .codeBlock) { host, _ in
            let scroll = try XCTUnwrap(scrollView(in: host))
            let clip = scroll.contentView
            clip.scroll(to: NSPoint(x: 120, y: clip.bounds.minY))
            scroll.reflectScrolledClipView(clip)
            try await settle()
            XCTAssertGreaterThan(scroll.documentVisibleRect.minX, 0)
            try await assertControlClickOpensMenu(in: host)
        }
    }

    private func assertPassedThrough(_ event: NSEvent, window: EventObservingWindow) async {
        let delivered = expectation(description: "Mouse down passed the app's menu monitor and reached the window")
        window.observeEvent = { incoming in
            guard incoming.type == event.type, incoming.locationInWindow == event.locationInWindow else { return false }
            delivered.fulfill()
            return true
        }
        defer { window.observeEvent = nil }
        NSApp.postEvent(event, atStart: false)
        await fulfillment(of: [delivered], timeout: 2)
    }

    private func assertControlClickOpensMenu(in host: NSView) async throws {
        let event = try click(in: host, x: 108, type: .leftMouseDown, modifiers: .control)
        let mouseUp = try click(in: host, x: 108, type: .leftMouseUp, modifiers: .control)
        let opened = expectation(description: "The merged menu began tracking")
        let observer = NotificationCenter.default.addObserver(
            forName: NSMenu.didBeginTrackingNotification, object: nil, queue: nil
        ) { notification in
            MainActor.assumeIsolated {
                guard let menu = notification.object as? NSMenu else { return }
                Self.assertMessageActions(in: menu)
                opened.fulfill()
                // Cancel once AppKit has entered the menu's tracking loop.
                let cancel = Timer(timeInterval: 0.01, repeats: false) { _ in
                    MainActor.assumeIsolated { menu.cancelTrackingWithoutAnimation() }
                }
                RunLoop.main.add(cancel, forMode: .eventTracking)
            }
        }
        defer { NotificationCenter.default.removeObserver(observer) }
        NSApp.postEvent(event, atStart: false)
        await fulfillment(of: [opened], timeout: 2)
        NSApp.postEvent(mouseUp, atStart: false)
        try await settle()
    }

    private static func assertMessageActions(in menu: NSMenu) {
        XCTAssertTrue(menu.items.contains { $0.action == #selector(NSText.copy(_:)) })
        for title in ["Reply", "Copy text"] {
            XCTAssertEqual(menu.items.filter { $0.title == title }.count, 1, title)
        }
    }

    private func withMessage(
        _ body: String, markup: MarkupSpan.Kind? = nil, coveringTextView: CoveringTextView? = nil,
        _ test: (NSView, EventObservingWindow) async throws -> Void
    ) async throws {
        let sample = SampleSession()
        let room = SampleSession.releaseTrain
        let conversation = ConversationID.room(room)
        let stanza = StanzaID(id: "test", by: room)
        var wire = WireMessage(
            type: .groupchat, from: room.with(resource: "Jo"), to: nil,
            identity: MessageIdentity(messageID: nil, originID: nil, stanzaID: stanza, stanzaIDs: [stanza]),
            body: body
        )
        if let markup {
            wire.markupSpans = [MarkupSpan(kind: markup, start: 0, end: body.unicodeScalars.count)]
        }
        let item = TimelineItem(id: "test", conversation: conversation, isMine: false, message: wire, body: body)
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: false, thread: nil, replyParent: nil
        )
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: nil)
        let host = NSHostingView(rootView: sample.host(
            MessageRow(entry: entry) { _ in }
                .frame(width: 440)
                .environment(actions)
                .overlay {
                    if let coveringTextView { CoveringTextViewHost(textView: coveringTextView) }
                }
        ))
        let window = EventObservingWindow(contentRect: .zero, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.setContentSize(host.fittingSize)
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        try await settle()
        try await test(host, window)
    }

    private func click(
        in host: NSView, x: CGFloat, type: NSEvent.EventType = .rightMouseDown, modifiers: NSEvent.ModifierFlags = []
    ) throws -> NSEvent {
        let window = try XCTUnwrap(host.window)
        let point = host.convert(CGPoint(x: x, y: host.bounds.midY), to: nil)
        return try XCTUnwrap(NSEvent.mouseEvent(
            with: type, location: point, modifierFlags: modifiers,
            timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
            context: nil, eventNumber: 0, clickCount: 1, pressure: 1
        ))
    }

    private func hitView(for event: NSEvent, in host: NSView) -> NSView? {
        host.hitTest(host.superview?.convert(event.locationInWindow, from: nil) ?? event.locationInWindow)
    }

    private func scrollView(in view: NSView) -> NSScrollView? {
        if let scroll = view as? NSScrollView { return scroll }
        return view.subviews.lazy.compactMap { self.scrollView(in: $0) }.first
    }

    private func settle() async throws {
        try await Task.sleep(for: .milliseconds(100))
    }
}

private final class EventObservingWindow: NSWindow {
    var observeEvent: ((NSEvent) -> Bool)?

    override func sendEvent(_ event: NSEvent) {
        if observeEvent?(event) != true { super.sendEvent(event) }
    }
}

private struct CoveringTextViewHost: NSViewRepresentable {
    let textView: CoveringTextView

    func makeNSView(context: Context) -> CoveringTextView { textView }
    func updateNSView(_ nsView: CoveringTextView, context: Context) {}
}

private final class CoveringTextView: NSTextView {
    override func menu(for event: NSEvent) -> NSMenu? {
        let menu = NSMenu()
        menu.addItem(withTitle: "Copy", action: #selector(NSText.copy(_:)), keyEquivalent: "")
        return menu
    }
}
#endif
