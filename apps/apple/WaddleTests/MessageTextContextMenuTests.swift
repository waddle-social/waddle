#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageTextContextMenuTests: XCTestCase {
    func testSecondaryClickMergesTextAndMessageActionsOnlyOverWords() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        let item = try XCTUnwrap(timeline.item(withID: "reply-1"))
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: false, thread: nil, replyParent: nil
        )
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: nil)
        let host = NSHostingView(rootView: sample.host(
            MessageRow(entry: entry) { _ in }
                .frame(width: 440)
                .environment(actions)
        ))
        let window = NSWindow(contentRect: .zero, styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.setContentSize(host.fittingSize)
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        try await Task.sleep(for: .milliseconds(100))

        // This single-line continuation row has its message on the left and empty space on the right.
        let words = try secondaryClick(in: host, x: 96)
        let copy = #selector(NSText.copy(_:))
        let messageTitles = ["Reply", "Copy text"]
        for _ in 0..<2 {
            let menu = try XCTUnwrap(MessageTextContextMenu.withMergedMenu(for: words) { menu, _ in
                XCTAssertTrue(menu.items.contains { $0.action == copy })
                for title in messageTitles {
                    XCTAssertEqual(menu.items.filter { $0.title == title }.count, 1, title)
                }
                return menu
            }, "Expected a native text menu over the message words")

            XCTAssertTrue(menu.items.contains { $0.action == copy })
            for title in messageTitles {
                XCTAssertNil(menu.item(withTitle: title))
            }
        }

        let trailingSpace = try secondaryClick(in: host, x: host.bounds.maxX - 20)
        XCTAssertNil(MessageTextContextMenu.withMergedMenu(for: trailingSpace) { menu, _ in menu })
    }

    private func secondaryClick(in host: NSView, x: CGFloat) throws -> NSEvent {
        let window = try XCTUnwrap(host.window)
        return try XCTUnwrap(NSEvent.mouseEvent(
            with: .rightMouseDown, location: host.convert(NSPoint(x: x, y: host.bounds.midY), to: nil),
            modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime, windowNumber: window.windowNumber,
            context: nil, eventNumber: 0, clickCount: 1, pressure: 1
        ))
    }
}
#endif
