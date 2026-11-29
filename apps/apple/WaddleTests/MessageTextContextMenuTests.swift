#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageTextContextMenuTests: XCTestCase {
    func testSecondaryClickBuildsTheMessageMenuOverWords() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            XCTAssertTrue(window.makeFirstResponder(nil))
            for _ in 0..<2 {
                let menu = try messageMenu(in: host, window: window, x: 96)
                XCTAssertNil(menu.item(withTitle: "Copy"))
            }
            let outside = try click(in: host, x: host.bounds.maxX - 20, type: .rightMouseDown)
            XCTAssertFalse(MessageTextContextMenu.Region.hitView(for: outside, in: window) is MessageTextContextMenu.Region)
        }
    }

    func testDispatchedSecondaryClicksPresentTheMessageMenu() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            let region = try XCTUnwrap(descendants(MessageTextContextMenu.Region.self, of: host).first)
            var presented: [(NSMenu, NSEvent)] = []
            region.presentMenu = { menu, event, _ in presented.append((menu, event)) }

            for type: NSEvent.EventType in [.rightMouseDown, .leftMouseDown] {
                let event = try click(in: host, x: 96, type: type, modifiers: type == .leftMouseDown ? .control : [])
                let queued = try dequeue(event)
                XCTAssertTrue(queued.window === window)
                NSApp.sendEvent(queued)

                XCTAssertEqual(presented.count, 1, "\(type)")
                if let (menu, handled) = presented.first {
                    XCTAssertEqual(handled.eventNumber, queued.eventNumber)
                    XCTAssertEqual(handled.type, queued.type)
                    XCTAssertTrue(menu.item(withTitle: "Reply")?.isEnabled == true)
                }
                presented.removeAll()
            }
        }
    }

    func testCurrentSecondaryClickDoesNotClaimAnUnrelatedRow() async throws {
        try await withMessage("Thursday works for me.", secondBody: "Friday works as well.") { host, window in
            let regions = descendants(MessageTextContextMenu.Region.self, of: host)
            XCTAssertEqual(regions.count, 2)
            let first = try XCTUnwrap(regions.first)
            let second = try XCTUnwrap(regions.dropFirst().first)
            var presentations: [ObjectIdentifier] = []
            for region in regions {
                region.presentMenu = { _, _, view in presentations.append(ObjectIdentifier(view)) }
            }
            let event = try click(in: first, x: first.bounds.midX, type: .rightMouseDown)
            let queued = try dequeue(event)
            XCTAssertEqual(window.currentEvent?.eventNumber, queued.eventNumber)

            let content = try XCTUnwrap(window.contentView)
            for region in [second, first] {
                let center = CGPoint(x: region.bounds.midX, y: region.bounds.midY)
                XCTAssertFalse(content.hitTest(region.convert(center, to: content.superview)) is MessageTextContextMenu.Region)
            }
            NSApp.sendEvent(queued)
            XCTAssertEqual(presentations, [ObjectIdentifier(first)])
        }
    }

    func testCoveringViewReceivesControlClick() async throws {
        let cover = NSView()
        let coverMenu = NSMenu()
        cover.menu = coverMenu
        try await withMessage("Thursday works for me.", cover: cover) { host, window in
            let event = try click(in: host, x: 96, type: .leftMouseDown, modifiers: .control)
            let hit = MessageTextContextMenu.Region.hitView(for: event, in: window)
            XCTAssertTrue(hit === cover)
            XCTAssertTrue(hit?.menu(for: event) === coverMenu)
        }
    }

    func testTextInASheetReceivesControlClick() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            let editor = SheetTextView()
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
            try await waitForHostedCondition("The sheet is attached") { window.attachedSheet === sheet }

            let region = try XCTUnwrap(descendants(MessageTextContextMenu.Region.self, of: host).first)
            region.presentMenu = { _, _, _ in XCTFail("A sheet blocks the parent message menu") }
            let parentClick = try click(in: host, x: 96, type: .leftMouseDown, modifiers: .control)
            NSApp.sendEvent(try dequeue(parentClick))

            let editorMenu = NSMenu()
            editor.menu = editorMenu
            let event = try click(in: editor, x: 96, type: .leftMouseDown, modifiers: .control)
            XCTAssertFalse(MessageTextContextMenu.Region.hitView(for: event, in: window) is MessageTextContextMenu.Region)
            let hit = MessageTextContextMenu.Region.hitView(for: event, in: sheet)
            XCTAssertTrue(hit === editor)
            XCTAssertTrue(hit?.menu(for: event) === editorMenu)
        }
    }

    func testOrdinaryMouseEventsPassThroughTheOverlay() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            for type: NSEvent.EventType in [.leftMouseDown, .leftMouseDragged, .leftMouseUp, .mouseMoved] {
                let event = try click(in: host, x: 96, type: type)
                let hit = try XCTUnwrap(MessageTextContextMenu.Region.hitView(for: event, in: window))
                XCTAssertFalse(hit is MessageTextContextMenu.Region, "\(type)")
            }
        }
    }

    func testControlClickBuildsTheMessageMenuOverALink() async throws {
        let url = try XCTUnwrap(URL(string: "https://example.com/handbook"))
        try await withMessage(url.absoluteString, markup: .link(url)) { host, window in
            _ = try messageMenu(in: host, window: window, x: 108, controlClick: true)
        }
    }

    func testQuotedTextHasTheMessageMenu() async throws {
        try await withMessage("Thursday works for me.", markup: .blockquote) { host, window in
            _ = try messageMenu(in: host, window: window, x: 108)
        }
    }

    func testControlClickBuildsTheMessageMenuInHorizontallyScrolledCode() async throws {
        let code = "let release = Thursday // " + String(repeating: "wide ", count: 40)
        try await withMessage(code, markup: .codeBlock) { host, window in
            let scroll = try XCTUnwrap(descendants(NSScrollView.self, of: host).first)
            let clip = scroll.contentView
            clip.scroll(to: NSPoint(x: 120, y: clip.bounds.minY))
            scroll.reflectScrolledClipView(clip)
            try await waitForHostedCondition("The code block has scrolled horizontally") {
                scroll.documentVisibleRect.minX > 0
            }
            _ = try messageMenu(in: host, window: window, x: 108, controlClick: true)
        }
    }

    func testSecondaryClickKeepsUnrelatedSelectionOutOfTheMessageMenu() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            let text = NSTextView(frame: NSRect(x: 300, y: 0, width: 140, height: host.bounds.height))
            text.string = "Other text"
            window.contentView?.addSubview(text)
            XCTAssertTrue(window.makeFirstResponder(text))
            let selection = NSRange(location: 0, length: 5)

            for isEditable in [false, true] {
                text.isEditable = isEditable
                text.setSelectedRange(selection)
                for controlClick in [false, true] {
                    let menu = try messageMenu(in: host, window: window, x: 100, controlClick: controlClick)
                    XCTAssertTrue(window.firstResponder === text)
                    XCTAssertEqual(text.selectedRange(), selection)
                    XCTAssertNil(menu.item(withTitle: "Copy"))
                    XCTAssertNil(menu.item(withTitle: "Look Up"))
                }
            }
        }
    }

    private func messageMenu(
        in host: NSView, window: NSWindow, x: CGFloat, controlClick: Bool = false
    ) throws -> NSMenu {
        let event = try click(
            in: host, x: x, type: controlClick ? .leftMouseDown : .rightMouseDown,
            modifiers: controlClick ? .control : []
        )
        let region = try XCTUnwrap(MessageTextContextMenu.Region.hitView(for: event, in: window) as? MessageTextContextMenu.Region)
        XCTAssertFalse(region.acceptsFirstResponder)
        let menu = try XCTUnwrap(region.menu(for: event))
        for title in ["Reply", "Copy text"] {
            let actions = menu.items.filter { $0.title == title }
            XCTAssertEqual(actions.count, 1, title)
            XCTAssertTrue(actions.first?.isEnabled == true, title)
        }
        return menu
    }

    private func withMessage(
        _ body: String, markup: MarkupSpan.Kind? = nil, cover: NSView? = nil, secondBody: String? = nil,
        _ test: (NSView, NSWindow) async throws -> Void
    ) async throws {
        let sample = SampleSession()
        let room = SampleSession.releaseTrain
        let conversation = ConversationID.room(room)
        func row(_ text: String, id: String, markup: MarkupSpan.Kind?) -> MessageRow {
            let stanza = StanzaID(id: id, by: room)
            var wire = WireMessage(
                type: .groupchat, from: room.with(resource: "Jo"), to: nil,
                identity: MessageIdentity(messageID: nil, originID: nil, stanzaID: stanza, stanzaIDs: [stanza]),
                body: text
            )
            if let markup {
                wire.markupSpans = [MarkupSpan(kind: markup, start: 0, end: text.unicodeScalars.count)]
            }
            let item = TimelineItem(id: id, conversation: conversation, isMine: false, message: wire, body: text)
            return MessageRow(entry: TimelineFeedEntry(
                item: item, daySeparator: nil, unreadDivider: nil, startsGroup: false, thread: nil, replyParent: nil
            )) { _ in }
        }
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: nil)
        let host = NSHostingView(rootView: sample.host(VStack(spacing: 0) {
            row(body, id: "first", markup: markup)
            if let secondBody { row(secondBody, id: "second", markup: nil) }
        }
        .frame(width: 440)
        .environment(actions)
        .overlay {
            if let cover { CoveringView(view: cover) }
        }))
        let window = NSWindow(contentRect: .zero, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let size = host.fittingSize
        let container = NSView(frame: NSRect(origin: .zero, size: size))
        host.frame = container.bounds
        container.addSubview(host)
        window.contentView = container
        window.setContentSize(size)
        try await waitForHostedCondition("The message's text menu overlay is laid out") {
            host.layoutSubtreeIfNeeded()
            let regions = descendants(MessageTextContextMenu.Region.self, of: host)
            return regions.count == (secondBody == nil ? 1 : 2) && regions.allSatisfy { !$0.bounds.isEmpty }
        }
        try await test(host, window)
    }

    private func click(
        in host: NSView, x: CGFloat, type: NSEvent.EventType, modifiers: NSEvent.ModifierFlags = []
    ) throws -> NSEvent {
        let window = try XCTUnwrap(host.window)
        let point = host.convert(CGPoint(x: x, y: host.bounds.midY), to: nil)
        return try XCTUnwrap(NSEvent.mouseEvent(
            with: type, location: point, modifierFlags: modifiers,
            timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
            context: nil, eventNumber: 42, clickCount: 1, pressure: 1
        ))
    }

    private func dequeue(_ event: NSEvent) throws -> NSEvent {
        NSApp.postEvent(event, atStart: true)
        let queued = try XCTUnwrap(NSApp.nextEvent(
            matching: [.rightMouseDown, .leftMouseDown], until: Date().addingTimeInterval(10),
            inMode: .default, dequeue: true
        ))
        XCTAssertEqual(queued.eventNumber, event.eventNumber)
        XCTAssertEqual(queued.type, event.type)
        XCTAssertEqual(queued.locationInWindow, event.locationInWindow)
        XCTAssertEqual(queued.modifierFlags, event.modifierFlags)
        return queued
    }

    private func descendants<View: NSView>(_ type: View.Type, of view: NSView) -> [View] {
        if let match = view as? View { return [match] }
        return view.subviews.flatMap { descendants(type, of: $0) }
    }
}

private struct CoveringView: NSViewRepresentable {
    let view: NSView

    func makeNSView(context: Context) -> NSView { view }
    func updateNSView(_ nsView: NSView, context: Context) {}
}

private final class SheetTextView: NSTextView {
    override func menu(for event: NSEvent) -> NSMenu? { menu }
}

@MainActor
func waitForHostedCondition(
    _ description: String, file: StaticString = #filePath, line: UInt = #line, _ condition: () -> Bool
) async throws {
    let deadline = ContinuousClock.now + .seconds(10)
    while !condition(), ContinuousClock.now < deadline {
        try await Task.sleep(for: .milliseconds(20))
    }
    _ = try XCTUnwrap(condition() ? true : nil, description, file: file, line: line)
}
#endif
