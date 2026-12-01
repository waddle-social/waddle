#if os(macOS)
import AppKit
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class ConversationRoomSwitchTests: XCTestCase {
    func testToolbarKeepsItsItemsAndSearchesTheSelectedRoom() throws {
        let sample = SampleSession()
        let first = ConversationID.room(SampleSession.general)
        let second = ConversationID.room(SampleSession.design)
        sample.join(first.jid, as: .member, role: .participant)
        sample.join(second.jid, as: .member, role: .participant)
        sample.occupy(second.jid, nick: "Mika", jid: SampleSession.mika, affiliation: .member)
        sample.navigation.selection = first

        var renderedSelection: ConversationID?
        let window = hostSplitShell(sample.host(ObservedSplitShell { renderedSelection = $0 }))
        defer { window.close() }
        let content = try XCTUnwrap(window.contentView)
        XCTAssertTrue(settleLayout(of: content, until: {
            renderedSelection == first && window.title == "#general" && window.subtitle == "1 member"
                && sample.coordinator.history.state(of: first).hasLoadedLatest && searchAction(in: window) != nil
        }))
        XCTAssertEqual(window.title, "#general")
        XCTAssertEqual(window.subtitle, "1 member")
        let originalItems = try XCTUnwrap(window.toolbar?.items)
        XCTAssertFalse(originalItems.isEmpty)

        sample.navigation.selection = second
        XCTAssertTrue(settleLayout(of: content, until: {
            renderedSelection == second && window.title == "#design" && window.subtitle == "2 members"
                && sample.coordinator.history.state(of: second).hasLoadedLatest && searchAction(in: window) != nil
        }))
        XCTAssertEqual(window.title, "#design")
        XCTAssertEqual(window.subtitle, "2 members")
        let items = try XCTUnwrap(window.toolbar?.items)
        XCTAssertEqual(items.map(ObjectIdentifier.init), originalItems.map(ObjectIdentifier.init),
                       "AppKit should keep the existing toolbar items when switching rooms")

        let search = try XCTUnwrap(searchAction(in: window), "The toolbar should have a Search button")
        XCTAssertTrue(search())
        XCTAssertTrue(settleLayout(of: content, until: { sample.navigation.sheet == .search(second) }))
        XCTAssertEqual(sample.navigation.sheet, .search(second))
    }

    func testSwitchingRoomsClearsThePendingRevealBanner() throws {
        let sample = SampleSession()
        let first = ConversationID.room(SampleSession.general)
        let second = ConversationID.room(SampleSession.design)
        sample.join(first.jid, as: .member, role: .participant)
        sample.join(second.jid, as: .member, role: .participant)
        sample.port.holdsHistory = true
        defer { sample.port.releaseHistory() }
        sample.navigation.selection = first
        sample.navigation.focusRequest = FocusRequest(conversation: first, messageID: "not-loaded")

        var renderedSelection: ConversationID?
        let window = hostSplitShell(sample.host(ObservedSplitShell { renderedSelection = $0 }))
        defer { window.close() }
        let content = try XCTUnwrap(window.contentView)
        XCTAssertTrue(settleLayout(of: content, until: {
            renderedSelection == first && sample.navigation.focusRequest == nil
                && !sample.port.heldHistory.isEmpty && hasText("Finding message", in: content)
        }), "The first room should be showing a pending reveal")

        // Keep the first request suspended so the banner cannot disappear by finishing the search.
        sample.port.holdsHistory = false
        sample.navigation.selection = second
        XCTAssertTrue(settleLayout(of: content, until: {
            renderedSelection == second && window.title == "#design"
                && sample.coordinator.history.state(of: second).hasLoadedLatest
        }))
        XCTAssertFalse(sample.port.heldHistory.isEmpty)
        XCTAssertFalse(hasText("Finding message", in: content))
        XCTAssertFalse(hasText("Couldn't find that message", in: content))
    }

    private func searchAction(in window: NSWindow) -> (() -> Bool)? {
        let items = window.toolbar?.items ?? []
        let controls = items.flatMap { [$0] + (($0 as? NSToolbarItemGroup)?.subitems ?? []) }
        var roots: [Any] = controls.compactMap(\.view)
        if let toolbar = accessibilityElement(in: window, where: { $0.accessibilityRole() == .toolbar }) {
            roots.append(toolbar)
        }
        for root in roots {
            if let button = accessibilityElement(in: root, where: {
                $0.accessibilityRole() == .button
                    && ($0.accessibilityLabel() == "Search" || $0.accessibilityHelp() == "Search in conversation")
            }) {
                return { button.accessibilityPerformPress() }
            }
        }
        for item in controls {
            if (item.label == "Search" || item.toolTip == "Search in conversation"), let action = item.action,
               item.isEnabled {
                return { NSApp.sendAction(action, to: item.target, from: item) }
            }
        }
        return nil
    }

    private func hasText(_ text: String, in view: NSView) -> Bool {
        accessibilityElement(in: view) {
            [$0.accessibilityLabel(), $0.accessibilityTitle(), $0.accessibilityValue() as? String]
                .compactMap { $0 }
                .contains { $0.contains(text) }
        } != nil
    }

    private func accessibilityElement(
        in root: Any, where matches: (NSAccessibilityProtocol) -> Bool
    ) -> NSAccessibilityProtocol? {
        guard let element = root as? NSAccessibilityProtocol else { return nil }
        if matches(element) { return element }
        for child in element.accessibilityChildren() ?? [] {
            if let match = accessibilityElement(in: child, where: matches) { return match }
        }
        return nil
    }
}
#endif
