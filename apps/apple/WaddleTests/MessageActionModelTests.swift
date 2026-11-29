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
    func testArrowsKeepDraftFocusThenAnnounceEachMessageWhenTheComposerIsEmpty() async throws {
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
        var announcements: [String] = []
        let host = NSHostingView(rootView: sample.host(VStack {
            ScrollView {
                ForEach(entries) { entry in
                    MessageRow(entry: entry) { _ in }
                }
            }
            .modifier(MessageTimelineKeyboard(entries: entries, newestFirst: false) { _ in })
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
        }
        .environment(actions)
        .environment(\.announceMessageFocus) { announcements.append($0) }))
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
        try await settle()
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)

        composer.clearText()
        composer.beginReply(to: root)
        XCTAssertNotNil(composer.reply)
        try await settle()
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)
        composer.cancelReply()
        actions.focusComposer()

        composer.addAttachment(
            AttachmentPayload(data: Data("draft".utf8), filename: "draft.txt", mediaType: "text/plain", width: nil, height: nil),
            thumbnail: nil, uploader: AttachmentUploader(session: sample.coordinator, protection: .encrypted)
        )
        let attachment = try XCTUnwrap(composer.attachments.first)
        try await settle()
        press(NSDownArrowFunctionKey, code: 125, in: window)
        try await settle()
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)
        composer.removeAttachment(attachment.id)
        actions.focusComposer()

        try await settle()
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, reply.presentationID)
        XCTAssertFalse(window.firstResponder === field)
        XCTAssertEqual(announcements.count, 1)
        XCTAssertTrue(announcements.last?.contains("Jo,") == true)
        XCTAssertTrue(announcements.last?.contains("Thursday works for me.") == true)

        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, root.presentationID)
        XCTAssertEqual(announcements.count, 2)
        XCTAssertTrue(announcements.last?.contains("Priya,") == true)
        XCTAssertTrue(announcements.last?.contains("Shall we move the release to Thursday?") == true)
        press(NSDownArrowFunctionKey, code: 125, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, reply.presentationID)
        XCTAssertEqual(announcements.count, 3)
        XCTAssertEqual(announcements.last, announcements.first)

        press(27, code: 53, in: window)
        try await settle()
        XCTAssertNil(actions.keyboard.id)
        XCTAssertTrue(window.firstResponder === field)
    }

    func testOlderHistoryKeepsTheKeyboardTargetInView() async throws {
        let sample = SampleSession()
        let previousOrder = sample.app.preferences.messageOrder
        sample.app.preferences.messageOrder = .chat
        defer { sample.app.preferences.messageOrder = previousOrder }
        let room = SampleSession.releaseTrain
        let conversation = ConversationID.room(room)
        let composer = ComposerModel()
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        let header = ConversationHeaderText.make(for: conversation, session: sample.coordinator)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        func load(_ range: Range<Int>) {
            sample.coordinator.timelines.ingest(contentsOf: range.map { index in
                let id = "history-\(index)"
                let stanza = StanzaID(id: id, by: room)
                return WireMessage(
                    source: .archive(mamID: id), type: .groupchat, from: room.with(resource: "Jo"), to: nil,
                    identity: MessageIdentity(messageID: nil, originID: nil, stanzaID: stanza, stanzaIDs: [stanza]),
                    timestamp: Date(timeIntervalSince1970: TimeInterval(1_800_000_000 + index)),
                    body: "Message number \(index) is in the timeline"
                )
            })
        }
        load(20..<60)
        let newest = try XCTUnwrap(timeline.items.last)
        let host = NSHostingView(rootView: sample.host(VStack {
            ConversationTimelineList(conversation: conversation, header: header, unreadAnchorID: nil)
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
        }.environment(actions)))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 450, height: 340), styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        try await settle()
        actions.focusComposer()
        try await settle()
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, newest.presentationID)
        let scroll = try XCTUnwrap(scrollView(in: host))
        let before = try distanceFromBottom(of: scroll)
        XCTAssertLessThan(before, 60, "The test must start at the newest end")

        load(0..<20)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, newest.presentationID)
        XCTAssertLessThan(try distanceFromBottom(of: scroll), 60, "Prepending history scrolled the keyboard target out of view")

        let reactionTarget = try XCTUnwrap(timeline.item(withID: "history-40"))
        actions.keyboard.beginReactions(at: reactionTarget.presentationID)
        try await settle()
        let reactionPosition = try distanceFromBottom(of: scroll)
        XCTAssertGreaterThan(reactionPosition, 150)
        load(-20..<0)
        try await settle()
        XCTAssertEqual(actions.keyboard.reactions.selectedID, reactionTarget.presentationID)
        let afterPrepend = try distanceFromBottom(of: scroll)
        XCTAssertGreaterThan(afterPrepend, 150, "Prepending history returned to the ordinary keyboard focus")
        XCTAssertEqual(afterPrepend, reactionPosition, accuracy: scroll.documentVisibleRect.height)
    }

    func testScrollingAFocusedRowAwayAndBackDoesNotRepeatItsAnnouncement() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        let item = try XCTUnwrap(timeline.item(withID: "reply-1"))
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
        )
        let composer = ComposerModel()
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        var announcements: [String] = []
        var rowIsVisible = false
        var scrollTo: ((String) -> Void)?
        let host = NSHostingView(rootView: sample.host(VStack {
            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack {
                        Color.clear.frame(height: 1).id("older")
                        ForEach(0..<200) { _ in Color.clear.frame(height: 44) }
                        MessageRow(entry: entry) { _ in }
                            .id(entry.id)
                            .onAppear { rowIsVisible = true }
                            .onDisappear { rowIsVisible = false }
                    }
                }
                .defaultScrollAnchor(.bottom)
                .messageTimelineKeyboard(entries: [entry], newestFirst: false) { proxy.scrollTo($0) }
                .onAppear { scrollTo = { proxy.scrollTo($0) } }
            }
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
        }
        .environment(actions)
        .environment(\.announceMessageFocus) { announcements.append($0) }))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 450, height: 340), styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        try await settle()
        actions.focusComposer()
        try await settle()
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, entry.id)
        let label = try XCTUnwrap(announcements.first)
        XCTAssertEqual(announcements, [label])
        XCTAssertTrue(rowIsVisible)

        let scroll = try XCTUnwrap(scrollTo)
        scroll("older")
        try await settle()
        XCTAssertFalse(rowIsVisible, "The focused row must leave the lazy stack's visible range")
        XCTAssertEqual(actions.keyboard.id, entry.id)
        scroll(entry.id)
        try await settle()
        XCTAssertTrue(rowIsVisible, "The focused row must return")
        XCTAssertEqual(actions.keyboard.id, entry.id)
        XCTAssertEqual(announcements, [label])

        press(27, code: 53, in: window)
        try await settle()
        XCTAssertNil(actions.keyboard.id)
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await settle()
        XCTAssertEqual(actions.keyboard.id, entry.id)
        XCTAssertEqual(announcements, [label, label])
    }

    private func scrollView(in view: NSView) -> NSScrollView? {
        if let scroll = view as? NSScrollView { return scroll }
        return view.subviews.lazy.compactMap { self.scrollView(in: $0) }.first
    }

    private func distanceFromBottom(of scroll: NSScrollView) throws -> CGFloat {
        let document = try XCTUnwrap(scroll.documentView)
        let visible = scroll.documentVisibleRect
        return document.isFlipped ? document.bounds.maxY - visible.maxY : visible.minY - document.bounds.minY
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
        NSApp.postEvent(event, atStart: false)
    }
}
#endif
