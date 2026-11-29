#if os(macOS)
import AppKit
import SwiftUI
import WebKit
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class MessageReactionKeyboardTests: XCTestCase {
    func testAddReactionShortcutTargetsTheHighlightedRow() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.focusMessage()
        fixture.press(NSUpArrowFunctionKey, code: 126)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.id, fixture.root.id)

        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.selectedID, fixture.entry.id)
        XCTAssertTrue(fixture.pressAddReactionShortcut())
        XCTAssertEqual(fixture.actions.reactionTarget?.presentationID, fixture.entry.id)
    }

    func testDigitDoesNotReactToANewlyRetractedTimelineRow() async throws {
        try await assertRetractedRowCannotReact(fetchedReply: false)
    }

    func testDigitDoesNotReactToANewlyRetractedFetchedThreadReply() async throws {
        try await assertRetractedRowCannotReact(fetchedReply: true)
    }

    private func assertRetractedRowCannotReact(fetchedReply: Bool) async throws {
        let fixture = try Fixture(socialOrderThread: fetchedReply, fetchedReply: fetchedReply)
        defer { fixture.window.close() }
        try await fixture.settle()
        fixture.window.makeFirstResponder(nil)
        fixture.press("+", code: 69)
        try await fixture.settle()
        let item = fixture.entry.item
        XCTAssertEqual(fixture.actions.keyboard.selectedID, item.presentationID)

        let retraction = WireMessage(
            type: .groupchat, from: item.from, to: nil, identity: MessageIdentity(messageID: "retract"),
            retractsID: try XCTUnwrap(item.actionTargetID)
        )
        XCTAssertEqual(fixture.sample.coordinator.timelines.ingest(retraction), .mutation)
        fixture.press("1", code: 18)
        try await fixture.settle()
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)
    }

    func testDigitYieldsToASameWindowWebPlayerDescendant() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.focusMessage()
        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.selectedID, fixture.entry.id)

        let control = fixture.focusWebPlayer()
        fixture.press("1", code: 18)
        try await fixture.settle()
        XCTAssertEqual(control.received, ["1"])
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
    }

    func testAddReactionShortcutYieldsToWebPlayerBeforeSwiftUIUpdatesFocus() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.focusMessage()
        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(fixture.actions.keyboard.selectedID, fixture.entry.id)

        _ = fixture.focusWebPlayer()
        XCTAssertFalse(fixture.canOpenReactionPicker)
        _ = fixture.pressAddReactionShortcut()
        XCTAssertNil(fixture.actions.reactionTarget)
    }

    func testShiftUsesTheProducedDigitAndIgnoresExclamationMark() async throws {
        let fixture = try Fixture()
        defer { fixture.window.close() }
        try await fixture.focusMessage()
        fixture.press("+", code: 69)
        try await fixture.settle()

        fixture.press("!", ignoringModifiers: "1", code: 18, modifiers: .shift)
        try await fixture.settle()
        XCTAssertTrue(fixture.sample.port.reactions.isEmpty)
        XCTAssertEqual(fixture.actions.keyboard.reactions.selectedID, fixture.entry.id)

        fixture.press("1", ignoringModifiers: "&", code: 18, modifiers: .shift)
        try await fixture.settle()
        XCTAssertEqual(fixture.sample.port.reactions.first?.emojis, ["👍"])
        XCTAssertNil(fixture.actions.keyboard.reactions.selectedID)
    }

    func testEnteringReactionModeAnnouncesBindingsOnceOnTheAlreadyFocusedRow() async throws {
        var announcements: [String] = []
        let fixture = try Fixture(announce: { announcements.append($0) })
        defer { fixture.window.close() }
        try await fixture.focusMessage()
        let rowAnnouncement = try XCTUnwrap(announcements.first)
        XCTAssertEqual(announcements, [rowAnnouncement])

        fixture.press("+", code: 69)
        try await fixture.settle()
        fixture.press("+", code: 69)
        try await fixture.settle()
        XCTAssertEqual(announcements.count, 2)
        XCTAssertTrue(announcements.last?.contains("Reaction mode") == true)
        XCTAssertTrue(announcements.last?.contains("1 👍") == true)
        XCTAssertTrue(announcements.last?.contains("5 👀") == true)
    }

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
        private let shortcut: TestMessageShortcut

        init(
            socialOrderThread: Bool = false, timelineEnabled: Bool = true, fetchedReply: Bool = false,
            announce: @escaping @MainActor (String) -> Void = { _ in }
        ) throws {
            let sample = SampleSession()
            sample.seedThreadWithSubThread()
            let conversation = ConversationID.room(SampleSession.releaseTrain)
            sample.navigation.open(conversation)
            let thread = socialOrderThread ? "root" : nil
            if let thread { sample.navigation.inspector = .thread(rootID: thread) }
            let timeline = sample.coordinator.timelines.timeline(for: conversation)
            let root = try XCTUnwrap(timeline.item(withID: "root"))
            let item: TimelineItem
            if fetchedReply {
                let id = "fetched-reply"
                let room = conversation.jid
                let stanza = StanzaID(id: id, by: room)
                let message = WireMessage(
                    source: .archive(mamID: id), type: .groupchat, from: room.with(resource: "Jo"), to: nil,
                    identity: MessageIdentity(messageID: nil, originID: nil, stanzaID: stanza, stanzaIDs: [stanza]),
                    timestamp: date(-800), body: "Loaded only for the thread", thread: "root"
                )
                item = TimelineItem(
                    id: id, conversation: conversation, isMine: false, message: message, body: "Loaded only for the thread"
                )
                sample.coordinator.threadHistory.store(
                    ThreadHistory(root: root, replies: [item]), for: ThreadKey(room: room, threadID: "root")
                )
                XCTAssertNil(timeline.item(withPresentationID: item.presentationID))
            } else {
                item = try XCTUnwrap(timeline.item(withID: "reply-1"))
            }
            let rootEntry = TimelineFeedEntry(
                item: root, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
            )
            let entry = TimelineFeedEntry(
                item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
            )
            let entries = socialOrderThread ? [entry, rootEntry] : [rootEntry, entry]
            let composer = ComposerModel()
            let actions = MessageActionModel(conversation: conversation, composer: composer, thread: thread)
            let shortcut = TestMessageShortcut()
            let host = NSHostingView(rootView: sample.host(VStack {
                ScrollView {
                    ForEach(entries) { entry in MessageRow(entry: entry) { _ in } }
                }
                .messageTimelineKeyboard(entries: entries, newestFirst: socialOrderThread) { _ in }
                .disabled(!timelineEnabled)
                ConversationComposer(model: composer, conversation: conversation, thread: thread, placeholder: "Message")
            }
            .background { TestFocusedCommands(shortcut: shortcut) }
            .environment(actions)
            .environment(\.announceMessageFocus, announce)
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
            self.shortcut = shortcut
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

        func focusWebPlayer() -> KeyReceiver {
            let webView = WKWebView(frame: NSRect(x: 0, y: 0, width: 100, height: 100))
            let control = KeyReceiver(frame: webView.bounds)
            webView.addSubview(control)
            window.contentView?.addSubview(webView)
            XCTAssertTrue(window.makeFirstResponder(control))
            return control
        }

        func press(_ scalar: Int, code: UInt16) {
            press(String(UnicodeScalar(scalar)!), code: code)
        }

        func press(
            _ characters: String, ignoringModifiers: String? = nil, code: UInt16, modifiers: NSEvent.ModifierFlags = []
        ) {
            NSApp.postEvent(keyEvent(characters, ignoringModifiers: ignoringModifiers, code: code, modifiers: modifiers), atStart: false)
        }

        func pressAddReactionShortcut() -> Bool {
            // The fixture's AppKit window has no SwiftUI scene command menu.
            // Run its native key equivalent with the timeline's actual focused command value.
            let menu = NSMenu()
            menu.autoenablesItems = false
            let item = menu.addItem(withTitle: "Add reaction", action: #selector(TestMessageShortcut.pick(_:)), keyEquivalent: "a")
            item.keyEquivalentModifierMask = [.shift, .command]
            item.target = shortcut
            item.isEnabled = canOpenReactionPicker
            return menu.performKeyEquivalent(with: keyEvent("A", ignoringModifiers: "a", code: 0, modifiers: [.shift, .command]))
        }

        var canOpenReactionPicker: Bool { shortcut.commands?.available.contains(.addReaction) == true }

        private func keyEvent(
            _ characters: String, ignoringModifiers: String? = nil, code: UInt16, modifiers: NSEvent.ModifierFlags
        ) -> NSEvent {
            NSEvent.keyEvent(
                with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: ProcessInfo.processInfo.systemUptime,
                windowNumber: window.windowNumber, context: nil, characters: characters,
                charactersIgnoringModifiers: ignoringModifiers ?? characters, isARepeat: false, keyCode: code
            )!
        }
    }

    private struct TestFocusedCommands: View {
        @FocusedValue(\.messageCommands) private var commands
        let shortcut: TestMessageShortcut

        var body: some View {
            Color.clear.onChange(of: commands?.text, initial: true) { _, _ in
                shortcut.commands = commands
            }
        }
    }

    private final class TestMessageShortcut: NSObject {
        var commands: FocusedMessageCommands?
        @objc func pick(_: NSMenuItem) { commands?.perform(.addReaction) }
    }

    private final class KeyReceiver: NSView {
        var received: [String] = []
        override var acceptsFirstResponder: Bool { true }
        override func keyDown(with event: NSEvent) {
            if let characters = event.characters { received.append(characters) }
        }
    }
}
#endif
