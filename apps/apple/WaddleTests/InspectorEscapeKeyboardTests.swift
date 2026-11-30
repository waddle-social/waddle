import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

#if os(macOS)
import AppKit

@MainActor
final class InspectorEscapeKeyboardTests: XCTestCase {
    func testEscapeClosesADirectlyOpenedNestedThread() async throws {
        let sample = SampleSession()
        let room = ConversationID.room(SampleSession.releaseTrain)
        sample.seedThreadWithSubThread()
        sample.navigation.open(room)
        sample.navigation.openThread("reply-2", in: room, usesInspector: true)
        let (window, inspector) = hostShell(sample)
        defer { window.close() }
        try await inspector.waitFor(.thread(rootID: "reply-2"))

        pressEscape(in: window)
        try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
    }

    func testEscapePopsOneLevelAfterDrillingIntoASubthread() async throws {
        let sample = SampleSession()
        let room = ConversationID.room(SampleSession.releaseTrain)
        sample.seedThreadWithSubThread()
        sample.navigation.open(room)
        sample.navigation.openThread("root", in: room, usesInspector: true)
        let (window, inspector) = hostShell(sample)
        defer { window.close() }
        try await inspector.waitFor(.thread(rootID: "root"))
        let reply = try XCTUnwrap(sample.coordinator.timelines.timeline(for: room).item(withID: "reply-2"))
        let actions = MessageActionModel(conversation: room, composer: ComposerModel(), thread: "root")
        actions.openThread(of: reply, navigation: sample.navigation, placement: ConversationInspectorPlacement())
        try await inspector.waitFor(.thread(rootID: "reply-2"))

        pressEscape(in: window)
        try await inspector.waitFor(.thread(rootID: "root"))

        pressEscape(in: window)
        try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
    }

    func testEscapePopsPinnedMessagesToDetailsBeforeClosingTheInspector() async throws {
        try await assertEscapePopsDetailsDestination(.pinnedMessages)
    }

    func testEscapePopsMembersToDetailsBeforeClosingTheInspector() async throws {
        try await assertEscapePopsDetailsDestination(.members)
    }

    func testEscapeClosesPinsAndDetails() async throws {
        for route: InspectorRoute in [.pins, .details] {
            let sample = SampleSession()
            sample.navigation.open(.room(SampleSession.releaseTrain))
            sample.navigation.inspector = route
            let (window, inspector) = hostShell(sample)
            defer { window.close() }
            try await inspector.waitFor(route)

            pressEscape(in: window)
            try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
        }
    }

    func testQuickSwitcherTakesEscapeBeforeTheInspector() async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        sample.navigation.inspector = .pins
        let (window, inspector) = hostShell(sample)
        defer { window.close() }
        try await inspector.waitFor(.pins)

        sample.navigation.isQuickSwitcherPresented = true
        let sheet = try await waitFor("Quick Switcher sheet") { window.attachedSheet }
        pressEscape(in: sheet)
        try await waitUntil("Quick Switcher closed") {
            !sample.navigation.isQuickSwitcherPresented && window.attachedSheet == nil
        }
        XCTAssertFalse(sample.navigation.isQuickSwitcherPresented)
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
    }

    func testAPopoverTakesEscapeBeforeTheInspector() async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        sample.navigation.inspector = .pins
        let presentation = PickerPresentation()
        let (window, inspector) = hostShell(sample, SplitShell().overlay(alignment: .topLeading) {
            PickerAnchor(presentation: presentation)
        })
        defer { window.close() }
        try await inspector.waitFor(.pins)

        presentation.isOpen = true
        let popoverWindow: NSWindow = try await waitFor("emoji picker window") {
            guard let pickerWindow = presentation.pickerView?.window,
                  pickerWindow.parent === window, pickerWindow.firstResponder != nil else { return nil }
            return pickerWindow
        }
        pressEscape(in: popoverWindow)
        try await waitUntil("emoji picker closed and detached") {
            !presentation.isOpen && popoverWindow.parent !== window
        }
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
    }

    func testComposerCancelsAReplyBeforeClosingTheInspector() async throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let reply = try XCTUnwrap(sample.coordinator.timelines.timeline(for: conversation).item(withID: "reply-1"))
        sample.navigation.open(conversation)
        sample.navigation.inspector = .pins
        let composer = ComposerModel()
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        let window = host(sample.host(
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
                .environment(actions)
                .modifier(InspectorEscapeShortcut(inspectorIsVisible: true))
        ))
        defer { window.close() }
        _ = try await waitFor("composer text view") { composerEditor(in: window.contentView) }
        actions.reply(to: reply)
        _ = try await waitFor("focused reply composer") { window.firstResponder as? ComposerNSTextView }

        pressEscape(in: window)
        try await waitUntil("the reply canceled") { composer.reply == nil }
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
    }

    func testEscapeClosesFormattingBeforeClosingPins() async throws {
        let sample = SampleSession()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        sample.navigation.open(conversation)
        sample.navigation.inspector = .pins
        let composer = ComposerModel()
        composer.replaceText(ComposerTextReplacement("Words to format"))
        let actions = MessageActionModel(conversation: conversation, composer: composer, thread: nil)
        let window = host(sample.host(
            ConversationComposer(model: composer, conversation: conversation, thread: nil, placeholder: "Message")
                .environment(actions)
                .modifier(InspectorEscapeShortcut(inspectorIsVisible: true))
        ), simulatingFormattingGeometry: true)
        defer { window.close() }

        let editor = try await waitFor("composer text view") {
            composerEditor(in: window.contentView)
        }
        XCTAssertTrue(window.makeFirstResponder(editor))
        editor.setSelectedRange(NSRange(location: 0, length: 5))
        _ = try await waitFor("Formatting toolbar") {
            formattingWindow(in: window)
        }

        pressEscape(in: window)
        try await waitUntil("Formatting toolbar closed") { formattingWindow(in: window) == nil }
        XCTAssertEqual(sample.navigation.inspector, .pins)

        pressEscape(in: window)
        try await waitUntil("Pins closed") { sample.navigation.inspector == nil }
    }

    private func composerEditor(in view: NSView?) -> ComposerNSTextView? {
        if let editor = view as? ComposerNSTextView { return editor }
        return view?.subviews.lazy.compactMap { self.composerEditor(in: $0) }.first
    }

    private func formattingWindow(in window: NSWindow) -> NSWindow? {
        window.childWindows?.first { $0.contentView?.accessibilityLabel() == "Formatting" }
    }

    private func host(_ root: some View, simulatingFormattingGeometry: Bool = false) -> NSWindow {
        let host = NSHostingView(rootView: root)
        let frame = NSRect(x: 0, y: 0, width: 1100, height: 600)
        let window = simulatingFormattingGeometry
            ? FormattingTestWindow(contentRect: frame, styleMask: [.titled, .resizable], backing: .buffered, defer: false)
            : NSWindow(contentRect: frame, styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentView = host
        window.makeKeyAndOrderFront(nil)
        host.layoutSubtreeIfNeeded()
        return window
    }

    private func hostShell(_ sample: SampleSession, _ root: some View = SplitShell()) -> (NSWindow, InspectorPresentation) {
        let presentation = InspectorPresentation()
        return (host(sample.host(root.modifier(InspectorPresentationProbe(presentation: presentation)))), presentation)
    }

    private func assertEscapePopsDetailsDestination(_ destination: RoomDetailsDestination) async throws {
        let sample = SampleSession()
        sample.navigation.open(.room(SampleSession.releaseTrain))
        sample.navigation.inspector = .details
        let (window, inspector) = hostShell(sample)
        defer { window.close() }
        try await inspector.waitFor(.details)

        sample.navigation.inspectorDetailsPath.append(destination)
        try await inspector.waitFor(.details, path: [destination])

        pressEscape(in: window)
        try await inspector.waitFor(.details)

        pressEscape(in: window)
        try await waitUntil("the inspector closed") { sample.navigation.inspector == nil }
    }

    private func pressEscape(in window: NSWindow) {
        let event = NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: [], timestamp: ProcessInfo.processInfo.systemUptime,
            windowNumber: window.windowNumber, context: nil, characters: "\u{1b}", charactersIgnoringModifiers: "\u{1b}",
            isARepeat: false, keyCode: 53
        )!
        window.sendEvent(event)
    }
}

@MainActor
private final class InspectorPresentation {
    struct Level: Equatable {
        let route: InspectorRoute?
        let path: [RoomDetailsDestination]
    }

    var mountedLevel: Level?

    func waitFor(_ route: InspectorRoute, path: [RoomDetailsDestination] = []) async throws {
        try await waitUntil("shell inspector \(route), path \(path)") {
            mountedLevel == Level(route: route, path: path)
        }
    }
}

/// Observe the mounted shell's navigation transaction before sending another key.
private struct InspectorPresentationProbe: ViewModifier {
    @Environment(NavigationModel.self) private var navigation
    private let presentation: InspectorPresentation

    init(presentation: InspectorPresentation) {
        self.presentation = presentation
    }

    func body(content: Content) -> some View {
        let level = InspectorPresentation.Level(route: navigation.inspector, path: navigation.inspectorDetailsPath)
        content.task(id: level) {
            presentation.mountedLevel = level
        }
    }
}

/// Supply selection-toolbar geometry without depending on display-server focus or placement.
private final class FormattingTestWindow: NSWindow {
    override var isKeyWindow: Bool { true }
    override var screen: NSScreen? { super.screen ?? NSScreen.screens.first }
}
@Observable
private final class PickerPresentation {
    var isOpen = false
    @ObservationIgnored weak var pickerView: NSView?
}

private struct PickerAnchor: View {
    @Bindable var presentation: PickerPresentation

    var body: some View {
        Button("Open picker") { presentation.isOpen = true }
            .popover(isPresented: $presentation.isOpen) {
                MessageEmojiPicker { _ in presentation.isOpen = false }
                    .background(PickerWindowProbe(presentation: presentation))
            }
    }
}

private struct PickerWindowProbe: NSViewRepresentable {
    let presentation: PickerPresentation

    func makeNSView(context: Context) -> NSView {
        let view = NSView()
        presentation.pickerView = view
        return view
    }

    func updateNSView(_: NSView, context: Context) {}
}
#elseif os(iOS)
import UIKit

@MainActor
final class InspectorDetailsNavigationTests: XCTestCase {
    func testRegularWidthIPadShowsRoomDetailsInTheInspector() async throws {
        try XCTSkipUnless(UIDevice.current.userInterfaceIdiom == .pad)
        let scene = try await waitFor("window scene") {
            UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first
        }
        let sample = SampleSession()
        let room = ConversationID.room(SampleSession.releaseTrain)
        sample.navigation.open(room)
        sample.navigation.showDetails(of: room, usesInspector: true)
        let host = UIHostingController(rootView: sample.host(SplitShell()))
        let window = UIWindow(windowScene: scene)
        window.rootViewController = host
        window.makeKeyAndVisible()
        defer { window.isHidden = true }
        try await waitUntil("sized shell window") {
            host.view.window === window && host.traitCollection.horizontalSizeClass != .unspecified
        }
        try XCTSkipUnless(host.traitCollection.horizontalSizeClass == .regular)
        try await waitUntil("Details inspector") { showsTitle("Details", in: host) }
    }

    private func showsTitle(_ title: String, in controller: UIViewController) -> Bool {
        if let top = (controller as? UINavigationController)?.visibleViewController {
            return top.navigationItem.title == title || showsTitle(title, in: top)
        }
        return controller.children.contains { showsTitle(title, in: $0) }
    }
}
#endif

@MainActor
private func waitUntil(_ description: String, _ condition: () -> Bool) async throws {
    _ = try await waitFor(description) { condition() ? true : nil }
}

@MainActor
private func waitFor<Value>(_ description: String, _ value: () -> Value?) async throws -> Value {
    let deadline = ContinuousClock.now + .seconds(10)
    while ContinuousClock.now < deadline {
        if let result = value() { return result }
        try await Task.sleep(for: .milliseconds(20))
    }
    return try XCTUnwrap(value(), "Timed out waiting for \(description)")
}
