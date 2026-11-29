import WaddleKit
import XCTest
@testable import Waddle
#if os(macOS)
import AppKit
import SwiftUI
#endif

/// Which row shows its hover toolbar.
@MainActor
final class MessageActionModelTests: XCTestCase {
    private func model() -> MessageActionModel {
        MessageActionModel(
            conversation: .room(BareJID(parsing: "lobby@muc.waddle.test")!),
            composer: ComposerModel(),
            thread: nil
        )
    }

    func testAHoveredRowShowsItsToolbar() {
        let actions = model()
        XCTAssertTrue(actions.showsToolbar(of: "a", isRowHovered: true))
        XCTAssertFalse(actions.showsToolbar(of: "a", isRowHovered: false))
    }

    /// A toolbar floats over the row above its own: while the pointer is
    /// on it, that row does not show a second one.
    func testAHeldToolbarIsTheOnlyOne() {
        let actions = model()
        actions.holdToolbar(of: "b")
        XCTAssertTrue(actions.showsToolbar(of: "b", isRowHovered: false))
        XCTAssertFalse(actions.showsToolbar(of: "a", isRowHovered: true))

        actions.releaseToolbar(of: "b")
        XCTAssertTrue(actions.showsToolbar(of: "a", isRowHovered: true))
    }

    /// A row scrolled away or removed while its toolbar was held releases
    /// it; a release for another row changes nothing.
    func testOnlyTheHolderReleases() {
        let actions = model()
        actions.holdToolbar(of: "b")
        actions.releaseToolbar(of: "a")
        XCTAssertEqual(actions.heldToolbarRow, "b")
        actions.releaseToolbar(of: "b")
        XCTAssertNil(actions.heldToolbarRow)
    }
}

#if os(macOS)
/// Exercises the hand-off between the actual native composer and the SwiftUI scroll view.
@MainActor
final class MessageTimelineKeyboardTests: XCTestCase {
    func testArrowsLeaveTheEmptyComposerAndEscapeReturnsToIt() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        let root = try XCTUnwrap(timeline.item(withID: "root"))
        let reply = try XCTUnwrap(timeline.item(withID: "reply-1"))
        let entries = [root, reply].map {
            TimelineFeedEntry(
                item: $0, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
            )
        }
        let composer = ComposerModel()
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        let host = NSHostingView(rootView: sample.host(VStack {
            ScrollView {
                ForEach(entries) { entry in
                    MessageRow(entry: entry) { _ in }
                }
            }
            .modifier(MessageTimelineKeyboard(entries: entries, newestFirst: false) { _ in })
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
        }.environment(actions)))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 450, height: 400), styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        try await settle()
        actions.focusComposer()
        try await settle()
        let field = try XCTUnwrap(window.firstResponder as? ComposerNSTextView)

        composer.replaceText(ComposerTextReplacement("draft"))
        try await settle()
        press(NSUpArrowFunctionKey, code: 126, in: window)
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)

        composer.clearText()
        try await settle()
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, reply.presentationID)
        XCTAssertFalse(window.firstResponder === field)

        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, root.presentationID)
        press(NSDownArrowFunctionKey, code: 125, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, reply.presentationID)

        press(27, code: 53, in: window)
        try await settle()
        XCTAssertNil(actions.keyboard.id)
        XCTAssertTrue(window.firstResponder === field)
    }

    private func settle() async throws {
        try await Task.sleep(for: .milliseconds(100))
    }

    private func press(_ scalar: Int, code: UInt16, in window: NSWindow) {
        let characters = String(UnicodeScalar(scalar)!)
        let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber, context: nil, characters: characters, charactersIgnoringModifiers: characters,
            isARepeat: false, keyCode: code
        )!
        NSApp.sendEvent(event)
    }
}
#endif
