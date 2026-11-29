#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageReactionKeyboardTests: XCTestCase {
    func testPlusSelectsNewestArrowsMoveAndNumberTogglesImmediately() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.focusMessage()
        fixture.press(NSUpArrowFunctionKey, code: 126)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.id, fixture.root.id)

        fixture.press("+", code: 24, modifiers: .shift)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)
        fixture.press(NSDownArrowFunctionKey, code: 125)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)
        fixture.press(NSUpArrowFunctionKey, code: 126)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.root.id)
        fixture.press("+", code: 69)
        fixture.press("\r", code: 36)
        fixture.press("6", code: 22)
        fixture.press("a", code: 0)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.root.id)
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)

        fixture.press(NSDownArrowFunctionKey, code: 125)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)
        fixture.press("4", code: 21)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertEqual(fixture.actions.keyboard.id, fixture.root.id)
        XCTAssertEqual(fixture.sample.port.reactions.count, 1)
        XCTAssertEqual(fixture.sample.port.reactions.first?.target, "reply-1")
        XCTAssertEqual(fixture.sample.port.reactions.first?.emojis, ["🎉"])
    }

    func testEscapeLeavesReactionModeThenMessageFocusThenTheInspector() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        fixture.sample.navigation.inspector = .pins
        try await fixture.focusMessage()
        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)

        fixture.press("\u{1b}", code: 53)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertEqual(fixture.actions.keyboard.id, fixture.entry.id)
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)
        XCTAssertEqual(fixture.sample.navigation.inspector, .pins)

        fixture.press("\u{1b}", code: 53)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.id)
        XCTAssertTrue(fixture.window.firstResponder is ComposerNSTextView)
        XCTAssertEqual(fixture.sample.navigation.inspector, .pins)

        fixture.press("\u{1b}", code: 53)
        try await fixture.settle()
        XCTAssertNil(fixture.sample.navigation.inspector)
    }

    func testBothDeleteKeysCancelAndNumberRemovesAnOwnedReaction() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        let actor = try XCTUnwrap(SampleSession.releaseTrain.with(resource: SampleSession.ana.nick))
        fixture.sample.coordinator.timelines.applyLocalMutation(
            .reaction(targetID: "reply-1", from: actor, senderKey: actor.description, isMine: true, emojis: ["👍", "🎉"]),
            in: fixture.entry.item.conversation
        )
        try await fixture.focusMessage()
        fixture.press("+", code: 69)
        try await fixture.settle()
        fixture.press("\u{7f}", code: 51)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)

        fixture.press("+", code: 69)
        try await fixture.settle()
        fixture.press(NSDeleteFunctionKey, code: 117)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)

        fixture.press("+", code: 69)
        try await fixture.settle()
        fixture.press("1", code: 18)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertEqual(fixture.sample.port.reactions.count, 1)
        XCTAssertEqual(fixture.sample.port.reactions.first?.emojis, ["🎉"])
    }

    func testPlusInAnEmptyComposerStartsAndTheNextBoundKeyYieldsToEditing() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.settle()
        fixture.actions.focusComposer()
        try await fixture.settle()
        let field = try XCTUnwrap(fixture.window.firstResponder as? ComposerNSTextView)

        fixture.press("+", code: 24, modifiers: .shift)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)
        XCTAssertTrue(fixture.window.firstResponder === field)
        XCTAssertEqual(field.string, "")
        fixture.press("1", code: 18)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertTrue(fixture.window.firstResponder === field)
        XCTAssertEqual(field.string, "1")
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)

        fixture.press("+", code: 24, modifiers: .shift)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertEqual(field.string, "1+")
    }

    func testPlusStartsWithoutExistingMessageFocus() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.settle()
        fixture.window.makeFirstResponder(nil)
        XCTAssertNil(fixture.actions.keyboard.id)

        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)
        fixture.press("2", code: 19)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertNil(fixture.actions.keyboard.id)
        XCTAssertEqual(fixture.sample.port.reactions.first?.emojis, ["❤️"])
    }

    func testSocialOrderThreadMovesFromNewestReplyToTheRootFirst() async throws {
        let fixture = try Fixture(socialOrderThread: true)
        defer { fixture.window.close() }
        try await fixture.settle()
        fixture.window.makeFirstResponder(nil)
        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)

        fixture.press(NSUpArrowFunctionKey, code: 126)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.root.id)
        fixture.press("3", code: 20)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
        XCTAssertEqual(fixture.sample.port.reactions.first?.target, "root")
        XCTAssertEqual(fixture.sample.port.reactions.first?.emojis, ["😂"])
    }

    func testDisabledTimelineDoesNotClaimReactionShortcuts() async throws {
        let fixture = try Fixture(timelineEnabled: false)
        defer { fixture.window.close() }
        try await fixture.settle()
        fixture.window.makeFirstResponder(nil)
        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
    }

    @MainActor
    private final class Fixture {
        let sample: SampleSession
        let actions: MessageActionModel
        let root: TimelineFeedEntry
        let entry: TimelineFeedEntry
        let window: NSWindow

        init(socialOrderThread: Bool = false, timelineEnabled: Bool = true) throws {
            let sample = SampleSession()
            sample.seedThreadWithSubThread()
            let conversation = ConversationID.room(SampleSession.releaseTrain)
            sample.navigation.open(conversation)
            let thread = socialOrderThread ? "root" : nil
            if let thread { sample.navigation.inspector = .thread(rootID: thread) }
            let timeline = sample.coordinator.timelines.timeline(for: conversation)
            let root = try XCTUnwrap(timeline.item(withID: "root"))
            let item = try XCTUnwrap(timeline.item(withID: "reply-1"))
            let rootEntry = TimelineFeedEntry(
                item: root, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
            )
            let entry = TimelineFeedEntry(
                item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
            )
            let entries = socialOrderThread ? [entry, rootEntry] : [rootEntry, entry]
            let composer = ComposerModel()
            let actions = MessageActionModel(conversation: conversation, composer: composer, thread: thread)
            let host = NSHostingView(rootView: sample.host(VStack {
                ScrollView {
                    ForEach(entries) { entry in MessageRow(entry: entry) { _ in } }
                }
                .messageTimelineKeyboard(entries: entries, newestFirst: socialOrderThread) { _ in }
                .disabled(!timelineEnabled)
                ConversationComposer(model: composer, conversation: conversation, thread: thread, placeholder: "Message")
            }
            .environment(actions)
            .modifier(InspectorEscapeShortcut(inspectorIsVisible: true))))
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 450, height: 400), styleMask: [.titled], backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = host
            self.sample = sample
            self.actions = actions
            self.root = rootEntry
            self.entry = entry
            self.window = window
            window.makeKeyAndOrderFront(nil)
            host.layoutSubtreeIfNeeded()
        }

        func focusMessage() async throws {
            try await settle()
            actions.focusComposer()
            try await settle()
            press(NSUpArrowFunctionKey, code: 126)
            try await settle()
            XCTAssertEqual(actions.keyboard.id, entry.id)
        }

        func settle() async throws {
            try await Task.sleep(for: .milliseconds(100))
        }

        func press(_ scalar: Int, code: UInt16) {
            press(String(UnicodeScalar(scalar)!), code: code)
        }

        func press(_ characters: String, code: UInt16, modifiers: NSEvent.ModifierFlags = []) {
            let event = NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil, characters: characters,
                charactersIgnoringModifiers: characters, isARepeat: false, keyCode: code
            )!
            NSApp.postEvent(event, atStart: false)
        }
    }
}
#endif
