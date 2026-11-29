#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class InspectorEscapeKeyboardTests: XCTestCase {
    func testEscapeClosesADirectlyOpenedNestedThread() async throws {
        let sample = SampleSession()
        let room = ConversationID.room(SampleSession.releaseTrain)
        sample.seedThreadWithSubThread()
        sample.navigation.open(room)
        sample.navigation.openThread("reply-2", in: room, usesInspector: true)
        let window = host(sample.host(SplitShell()))
        defer { window.close() }
        try await settle()

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(sample.navigation.inspector)
    }

    func testEscapePopsOneLevelAfterDrillingIntoASubthread() async throws {
        let sample = SampleSession()
        let room = ConversationID.room(SampleSession.releaseTrain)
        sample.seedThreadWithSubThread()
        sample.navigation.open(room)
        sample.navigation.openThread("root", in: room, usesInspector: true)
        let window = host(sample.host(SplitShell()))
        defer { window.close() }
        try await settle()
        let reply = try XCTUnwrap(sample.coordinator.timelines.timeline(for: room).item(withID: "reply-2"))
        let actions = MessageActionModel(conversation: room, composer: ComposerModel(), thread: "root")
        actions.openThread(of: reply, navigation: sample.navigation, placement: ConversationInspectorPlacement())
        try await settle()
        XCTAssertEqual(sample.navigation.inspector, .thread(rootID: "reply-2"))

        pressEscape(in: window)
        try await settle()
        XCTAssertEqual(sample.navigation.inspector, .thread(rootID: "root"))

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(sample.navigation.inspector)
    }

    func testEscapePopsPinnedMessagesToDetailsBeforeClosingTheInspector() async throws {
        try await assertEscapePopsDetailsDestination(.pinnedMessages)
    }

    func testEscapePopsMembersToDetailsBeforeClosingTheInspector() async throws {
        try await assertEscapePopsDetailsDestination(.members)
    }

    func testEscapeClosesPinsAndDetails() async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        let window = host(sample.host(SplitShell()))
        defer { window.close() }

        for route: InspectorRoute in [.pins, .details] {
            sample.navigation.inspector = route
            try await settle()
            pressEscape(in: window)
            try await settle()
            XCTAssertNil(sample.navigation.inspector)
        }
    }

    func testQuickSwitcherTakesEscapeBeforeTheInspector() async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        sample.navigation.inspector = .pins
        let window = host(sample.host(SplitShell()))
        defer { window.close() }
        try await settle()

        sample.navigation.isQuickSwitcherPresented = true
        try await settle()
        let sheet = try XCTUnwrap(window.attachedSheet)
        pressEscape(in: sheet)
        try await settle()
        XCTAssertFalse(sample.navigation.isQuickSwitcherPresented)
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(sample.navigation.inspector)
    }

    func testAPopoverTakesEscapeBeforeTheInspector() async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        sample.navigation.inspector = .pins
        let presentation = PickerPresentation()
        let window = host(sample.host(SplitShell().overlay(alignment: .topLeading) {
            PickerAnchor(presentation: presentation)
        }))
        defer { window.close() }
        try await settle()

        presentation.isOpen = true
        try await settle()
        let popoverWindow = try XCTUnwrap(window.childWindows?.first)
        pressEscape(in: popoverWindow)
        try await settle()
        XCTAssertFalse(presentation.isOpen)
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(sample.navigation.inspector)
    }

    func testComposerCancelsAReplyBeforeClosingTheInspector() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let reply = try XCTUnwrap(sample.coordinator.timelines.timeline(for: conversation).item(withID: "reply-1"))
        sample.navigation.open(conversation)
        sample.navigation.inspector = .pins
        let composer = ComposerModel()
        composer.beginReply(to: reply)
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        let window = host(sample.host(
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
                .environment(actions)
                .modifier(InspectorEscapeShortcut(inspectorIsVisible: true))
        ))
        defer { window.close() }
        try await settle()
        actions.focusComposer()
        try await settle()
        XCTAssertTrue(window.firstResponder is ComposerNSTextView)

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(composer.reply)
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(sample.navigation.inspector)
    }

    private func host(_ root: some View) -> NSWindow {
        let host = NSHostingView(rootView: root)
        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1100, height: 600),
            styleMask: [.titled, .resizable], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        return window
    }

    private func assertEscapePopsDetailsDestination(_ destination: RoomDetailsDestination) async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        sample.navigation.inspector = .details
        let window = host(sample.host(SplitShell()))
        defer { window.close() }
        try await settle()

        sample.navigation.inspectorDetailsPath.append(destination)
        try await settle()
        XCTAssertEqual(sample.navigation.inspectorDetailsPath, [destination])

        pressEscape(in: window)
        try await settle()
        XCTAssertEqual(sample.navigation.inspector, .details)
        XCTAssertTrue(sample.navigation.inspectorDetailsPath.isEmpty)

        pressEscape(in: window)
        try await settle()
        XCTAssertNil(sample.navigation.inspector)
    }

    private func pressEscape(in window: NSWindow) {
        let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber, context: nil, characters: "\u{1b}", charactersIgnoringModifiers: "\u{1b}",
            isARepeat: false, keyCode: 53
        )!
        NSApp.sendEvent(event)
    }

    private func settle() async throws {
        try await Task.sleep(for: .milliseconds(100))
    }
}
@Observable
private final class PickerPresentation {
    var isOpen = false
}

private struct PickerAnchor: View {
    @Bindable var presentation: PickerPresentation

    var body: some View {
        Button("Open picker") { presentation.isOpen = true }
            .popover(isPresented: $presentation.isOpen) {
                MessageEmojiPicker { _ in presentation.isOpen = false }
            }
    }
}
#elseif os(iOS)
import SwiftUI
import UIKit
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class InspectorDetailsNavigationTests: XCTestCase {
    func testRegularWidthIPadPopsMembersAndPinnedMessagesToDetails() async throws {
        try XCTSkipUnless(UIDevice.current.userInterfaceIdiom == .pad)
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let sample = SampleSession()
        let room = ConversationID.room(SampleSession.releaseTrain)
        sample.navigation.open(room)
        sample.navigation.showDetails(of: room, usesInspector: true)
        let host = UIHostingController(rootView: sample.host(SplitShell()))
        let window = UIWindow(windowScene: scene)
        window.rootViewController = host
        window.makeKeyAndVisible()
        defer { window.isHidden = true }
        try await Task.sleep(for: .milliseconds(400))
        try XCTSkipUnless(host.traitCollection.horizontalSizeClass == .regular)
        XCTAssertTrue(showsTitle("Details", in: host))

        for (destination, title): (RoomDetailsDestination, String) in [
            (.members, "Members"), (.pinnedMessages, "Pinned messages"),
        ] {
            sample.navigation.inspectorDetailsPath.append(destination)
            try await Task.sleep(for: .milliseconds(400))
            XCTAssertTrue(showsTitle(title, in: host))

            sample.navigation.dismissInspectorLevel()
            try await Task.sleep(for: .milliseconds(400))
            XCTAssertTrue(showsTitle("Details", in: host))
            XCTAssertFalse(showsTitle(title, in: host))
        }

        sample.navigation.dismissInspectorLevel()
        try await Task.sleep(for: .milliseconds(400))
        XCTAssertNil(sample.navigation.inspector)
    }

    private func showsTitle(_ title: String, in controller: UIViewController) -> Bool {
        if let top = (controller as? UINavigationController)?.topViewController {
            return top.navigationItem.title == title || showsTitle(title, in: top)
        }
        return controller.children.contains { showsTitle(title, in: $0) }
    }
}
#endif
