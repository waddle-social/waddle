#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageTextContextMenuTests: XCTestCase {
    func testSecondaryClickOpensTheMessageMenuOverWords() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            XCTAssertTrue(window.makeFirstResponder(nil))
            for _ in 0..<2 {
                let menu = try messageMenu(in: host, window: window, x: 96)
                XCTAssertFalse(try XCTUnwrap(menu.item(withTitle: "Copy")).isEnabled)
            }
            let outside = try click(in: host, x: host.bounds.maxX - 20, type: .rightMouseDown)
            XCTAssertFalse(window.hitView(for: outside) is MessageTextContextMenu.Region)
        }
    }

    func testCoveringViewReceivesControlClick() async throws {
        let cover = NSView()
        let coverMenu = NSMenu()
        cover.menu = coverMenu
        try await withMessage("Thursday works for me.", cover: cover) { host, window in
            let event = try click(in: host, x: 96, type: .leftMouseDown, modifiers: .control)
            let hit = window.hitView(for: event)
            XCTAssertTrue(hit === cover)
            XCTAssertTrue(hit?.menu(for: event) === coverMenu)
        }
    }

    func testTextInASheetReceivesControlClick() async throws {
        try await withMessage("Thursday works for me.") { _, window in
            let editor = SheetTextView()
            let editorMenu = NSMenu()
            editor.menu = editorMenu
            let sheet = HitTestingWindow(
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
            let event = try click(in: editor, x: 96, type: .leftMouseDown, modifiers: .control)
            XCTAssertFalse(window.hitView(for: event) is MessageTextContextMenu.Region)
            let hit = sheet.hitView(for: event)
            XCTAssertTrue(hit === editor)
            XCTAssertTrue(hit?.menu(for: event) === editorMenu)
        }
    }

    func testOrdinaryMouseEventsPassThroughTheOverlay() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            for type: NSEvent.EventType in [.leftMouseDown, .leftMouseDragged, .leftMouseUp, .mouseMoved] {
                let event = try click(in: host, x: 96, type: type)
                let hit = try XCTUnwrap(window.hitView(for: event))
                XCTAssertFalse(hit is MessageTextContextMenu.Region, "\(type)")
            }
        }
    }

    func testControlClickOpensTheMessageMenuOverALink() async throws {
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

    func testControlClickOpensTheMessageMenuInHorizontallyScrolledCode() async throws {
        let code = "let release = Thursday // " + String(repeating: "wide ", count: 40)
        try await withMessage(code, markup: .codeBlock) { host, window in
            let scroll = try XCTUnwrap(descendant(NSScrollView.self, of: host))
            let clip = scroll.contentView
            clip.scroll(to: NSPoint(x: 120, y: clip.bounds.minY))
            scroll.reflectScrolledClipView(clip)
            try await waitForHostedCondition("The code block has scrolled horizontally") {
                scroll.documentVisibleRect.minX > 0
            }
            _ = try messageMenu(in: host, window: window, x: 108, controlClick: true)
        }
    }

    func testSecondaryClickKeepsTheActiveSelectionAndCopyTargetsIt() async throws {
        try await withMessage("Thursday works for me.") { host, window in
            let text = CopyRecordingView(frame: NSRect(x: 300, y: 0, width: 140, height: host.bounds.height))
            text.string = "Other text"
            text.isEditable = false
            window.contentView?.addSubview(text)
            XCTAssertTrue(window.makeFirstResponder(text))
            let selection = NSRange(location: 0, length: 5)
            text.setSelectedRange(selection)

            for controlClick in [false, true] {
                let menu = try messageMenu(in: host, window: window, x: 100, controlClick: controlClick)
                XCTAssertTrue(window.firstResponder === text)
                XCTAssertEqual(text.selectedRange(), selection)
                let copy = try XCTUnwrap(menu.item(withTitle: "Copy"))
                XCTAssertTrue(copy.isEnabled)
                XCTAssertTrue(copy.target === text)
                XCTAssertTrue(NSApp.sendAction(try XCTUnwrap(copy.action), to: copy.target, from: copy))
            }
            XCTAssertEqual(text.copiedRanges, [selection, selection])
        }
    }

    private func messageMenu(
        in host: NSView, window: HitTestingWindow, x: CGFloat, controlClick: Bool = false
    ) throws -> NSMenu {
        let event = try click(
            in: host, x: x, type: controlClick ? .leftMouseDown : .rightMouseDown,
            modifiers: controlClick ? .control : []
        )
        let region = try XCTUnwrap(window.hitView(for: event) as? MessageTextContextMenu.Region)
        XCTAssertFalse(region.acceptsFirstResponder)
        let menu = try XCTUnwrap(region.menu(for: event))
        XCTAssertEqual(menu.items.first?.title, "Copy")
        XCTAssertEqual(menu.items.first?.action, #selector(NSText.copy(_:)))
        for title in ["Reply", "Copy text"] {
            let actions = menu.items.filter { $0.title == title }
            XCTAssertEqual(actions.count, 1, title)
            XCTAssertTrue(actions.first?.isEnabled == true, title)
        }
        return menu
    }

    private func withMessage(
        _ body: String, markup: MarkupSpan.Kind? = nil, cover: NSView? = nil,
        _ test: (NSView, HitTestingWindow) async throws -> Void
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
                    if let cover { CoveringView(view: cover) }
                }
        ))
        let window = HitTestingWindow(contentRect: .zero, styleMask: [.titled], backing: .buffered, defer: false)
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
            return descendant(MessageTextContextMenu.Region.self, of: host)?.bounds.isEmpty == false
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
            context: nil, eventNumber: 0, clickCount: 1, pressure: 1
        ))
    }

    private func descendant<View: NSView>(_ type: View.Type, of view: NSView) -> View? {
        (view as? View) ?? view.subviews.lazy.compactMap { self.descendant(type, of: $0) }.first
    }
}

private final class HitTestingWindow: NSWindow {
    private var hitTestEvent: NSEvent?
    override var currentEvent: NSEvent? { hitTestEvent ?? super.currentEvent }

    // Give the real view hierarchy a window-local event without menu tracking or WindowServer input.
    func hitView(for event: NSEvent) -> NSView? {
        guard let content = contentView else { return nil }
        hitTestEvent = event
        defer { hitTestEvent = nil }
        let point = content.superview?.convert(event.locationInWindow, from: nil) ?? event.locationInWindow
        return content.hitTest(point)
    }
}

private struct CoveringView: NSViewRepresentable {
    let view: NSView

    func makeNSView(context: Context) -> NSView { view }
    func updateNSView(_ nsView: NSView, context: Context) {}
}

private final class CopyRecordingView: NSTextView {
    private(set) var copiedRanges: [NSRange] = []

    override func copy(_ sender: Any?) {
        copiedRanges.append(selectedRange())
    }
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
