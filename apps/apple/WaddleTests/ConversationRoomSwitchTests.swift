#if os(macOS)
import AppKit
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class ConversationRoomSwitchTests: XCTestCase {
    func testSwitchingRoomsKeepsToolbarItemsAndUpdatesWindowChrome() throws {
        let sample = SampleSession()
        let first = ConversationID.room(SampleSession.general)
        let second = ConversationID.room(SampleSession.design)
        let direct = ConversationID.direct(SampleSession.theo)
        sample.join(first.jid, as: .member, role: .participant)
        sample.join(second.jid, as: .member, role: .participant)
        sample.occupy(second.jid, nick: "Theo", jid: direct.jid, affiliation: .member)
        sample.navigation.selection = first

        var renderedSelection: ConversationID?
        let window = HostedSplitShell.makeWindow(for: sample) { renderedSelection = $0 }
        defer { HostedSplitShell.close(window) }
        let content = try XCTUnwrap(window.contentView)

        func settle(_ conversation: ConversationID, title: String, subtitle: String? = nil) {
            XCTAssertTrue(HostedSplitShell.settleLayout(of: content) {
                renderedSelection == conversation && window.title == title
                    && (subtitle == nil || window.subtitle == subtitle)
                    && window.toolbar?.items.isEmpty == false
            })
        }

        settle(first, title: "#general", subtitle: "1 member")
        XCTAssertEqual(window.title, "#general")
        XCTAssertEqual(window.subtitle, "1 member")
        let firstItems = try XCTUnwrap(window.toolbar?.items)
        XCTAssertFalse(firstItems.isEmpty)
        assertToolbarActions(firstItems, isRoom: true)

        sample.navigation.selection = second
        settle(second, title: "#design", subtitle: "2 members")
        XCTAssertEqual(window.title, "#design")
        XCTAssertEqual(window.subtitle, "2 members")
        let secondItems = try XCTUnwrap(window.toolbar?.items)
        XCTAssertEqual(secondItems.map(ObjectIdentifier.init), firstItems.map(ObjectIdentifier.init))

        sample.navigation.selection = direct
        settle(direct, title: ConversationHeaderText.make(for: direct, session: sample.coordinator).title)
        assertToolbarActions(try XCTUnwrap(window.toolbar?.items), isRoom: false)

        sample.navigation.selection = first
        settle(first, title: "#general", subtitle: "1 member")
        assertToolbarActions(try XCTUnwrap(window.toolbar?.items), isRoom: true)
    }

    func testActionsTargetTheSelectedRoom() throws {
        let sample = SampleSession()
        let navigation = sample.navigation
        navigation.selection = .room(SampleSession.general)
        let second = ConversationID.room(SampleSession.design)
        navigation.selection = second
        let actions = ConversationToolbarActions(
            session: sample.coordinator, navigation: navigation, conversation: try XCTUnwrap(navigation.selection),
            usesInspector: true, showPinsSheet: { XCTFail("Pins should open in the inspector") }
        )

        actions.search()
        XCTAssertEqual(navigation.sheet, .search(second))

        actions.details()
        XCTAssertEqual(navigation.inspector, .details)

        actions.pins()
        XCTAssertEqual(navigation.inspector, .pins)
        actions.pins()
        XCTAssertNil(navigation.inspector)
    }

    private func assertToolbarActions(
        _ items: [NSToolbarItem], isRoom: Bool, file: StaticString = #filePath, line: UInt = #line
    ) {
        let controls = items.flatMap { item -> [NSToolbarItem] in
            (item as? NSToolbarItemGroup)?.subitems ?? [item]
        }
        let labels = Set(controls.flatMap { item in
            [item.label, item.paletteLabel, item.toolTip, item.view?.toolTip].compactMap { $0 }
        })
        func hasAction(_ names: String...) -> Bool {
            !labels.isDisjoint(with: names)
        }

        XCTAssertTrue(hasAction("Search", "Search in conversation"), "\(labels)", file: file, line: line)
        XCTAssertTrue(hasAction("Pinned messages"), "\(labels)", file: file, line: line)
        XCTAssertTrue(hasAction("Details", "Conversation details"), "\(labels)", file: file, line: line)
        XCTAssertEqual(hasAction("Start call", "Start a call in this room"), isRoom, "\(labels)", file: file, line: line)
        XCTAssertEqual(hasAction("Voice call", "Start a voice call"), !isRoom, "\(labels)", file: file, line: line)
        XCTAssertEqual(hasAction("Video call", "Start a video call"), !isRoom, "\(labels)", file: file, line: line)
    }
}
#endif
