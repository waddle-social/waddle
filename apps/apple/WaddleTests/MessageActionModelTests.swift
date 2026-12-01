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
        let feed = TimelineFeed(
            items: [root, reply],
            layout: .init(unreadAnchorID: nil, groupingWindow: Theme.groupingWindow, newestFirst: false, calendar: .current)
        )
        let composer = ComposerModel()
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        var announcements: [String] = []
        let host = NSHostingView(rootView: sample.host(VStack {
            ScrollView {
                ForEach(feed.entries) { entry in
                    MessageRow(entry: entry) { _ in
                        // The gallery is not under test.
                    }
                }
            }
            .scrollIndicators(.hidden)
            .modifier(MessageTimelineKeyboard(feed: feed) { _ in
                // Nothing scrolls in this fixture.
            })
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
        host.layoutSubtreeIfNeeded()
        actions.focusComposer()
        try await waitForHostedCondition("The composer has focus") { window.firstResponder is ComposerNSTextView }
        let field = try XCTUnwrap(window.firstResponder as? ComposerNSTextView)

        composer.replaceText(ComposerTextReplacement("draft"))
        try await waitForHostedCondition("The draft reached the composer field") { field.string == "draft" }
        press(NSUpArrowFunctionKey, code: 126, in: window)
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)

        composer.clearText()
        composer.beginReply(to: root)
        XCTAssertNotNil(composer.reply)
        try await waitForHostedCondition("The composer field is empty") { field.string.isEmpty }
        press(NSUpArrowFunctionKey, code: 126, in: window)
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)
        composer.cancelReply()
        actions.focusComposer()

        composer.addAttachment(
            AttachmentPayload(data: Data("draft".utf8), filename: "draft.txt", mediaType: "text/plain", width: nil, height: nil),
            thumbnail: nil, uploader: AttachmentUploader(session: sample.coordinator, protection: .encrypted)
        )
        let attachment = try XCTUnwrap(composer.attachments.first)
        press(NSDownArrowFunctionKey, code: 125, in: window)
        XCTAssertTrue(window.firstResponder === field)
        XCTAssertNil(actions.keyboard.id)
        composer.removeAttachment(attachment.id)
        actions.focusComposer()

        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await waitForHostedCondition("Focus and announcement reached the reply") {
            actions.keyboard.id == reply.presentationID && window.firstResponder !== field
                && window.firstResponder !== window && announcements.count == 1
        }
        XCTAssertTrue(announcements.last?.contains("Jo,") == true)
        XCTAssertTrue(announcements.last?.contains("Thursday works for me.") == true)

        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await waitForHostedCondition("Focus and announcement reached the thread root") {
            actions.keyboard.id == root.presentationID && announcements.count == 2
        }
        XCTAssertTrue(announcements.last?.contains("Priya,") == true)
        XCTAssertTrue(announcements.last?.contains("Shall we move the release to Thursday?") == true)
        press(NSDownArrowFunctionKey, code: 125, in: window)
        try await waitForHostedCondition("Focus and announcement returned to the reply") {
            actions.keyboard.id == reply.presentationID && announcements.count == 3
        }
        XCTAssertEqual(announcements.last, announcements.first)

        press(27, code: 53, in: window)
        try await waitForHostedCondition("Escape returned focus to the composer") { window.firstResponder === field }
        XCTAssertNil(actions.keyboard.id)
    }

    func testOlderHistoryKeepsTheKeyboardTargetInView() async throws {
        let sample = SampleSession()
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
            ConversationTimelineList(conversation: conversation, header: header, unreadAnchorID: nil, newestFirst: false)
                .scrollIndicators(.hidden)
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
        }.environment(actions)))
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 450, height: 340), styleMask: [.titled], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        actions.focusComposer()
        try await waitForHostedCondition("The composer has focus") { window.firstResponder is ComposerNSTextView }
        press(NSUpArrowFunctionKey, code: 126, in: window)
        try await waitForHostedCondition("Message focus is at the newest message") {
            actions.keyboard.id == newest.presentationID
        }
        let scroll = try XCTUnwrap(scrollView(in: host))
        let document = try XCTUnwrap(scroll.documentView)
        try await waitForHostedCondition("The test starts at the newest end") {
            distanceFromBottom(of: scroll, document: document) < 60
        }
        let originalHeight = document.bounds.height

        load(0..<20)
        try await waitForHostedCondition("The older page is laid out and the keyboard target stays visible") {
            document.bounds.height > originalHeight
                && distanceFromBottom(of: scroll, document: document) < 60
        }
        XCTAssertEqual(actions.keyboard.id, newest.presentationID)
    }

    private func scrollView(in view: NSView) -> NSScrollView? {
        if let scroll = view as? NSScrollView { return scroll }
        return view.subviews.lazy.compactMap { self.scrollView(in: $0) }.first
    }

    private func distanceFromBottom(of scroll: NSScrollView, document: NSView) -> CGFloat {
        let visible = scroll.documentVisibleRect
        return document.isFlipped ? document.bounds.maxY - visible.maxY : visible.minY - document.bounds.minY
    }

    private func press(_ scalar: Int, code: UInt16, in window: NSWindow) {
        let characters = String(UnicodeScalar(scalar)!)
        let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber, context: nil, characters: characters, charactersIgnoringModifiers: characters,
            isARepeat: false, keyCode: code
        )!
        window.sendEvent(event)
    }
}
#endif
