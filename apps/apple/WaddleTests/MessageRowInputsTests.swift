import WaddleKit
import XCTest
@testable import Waddle

/// What a message row is drawn from. A row is drawn again only when its
/// inputs differ, so an input that misses something the row shows leaves
/// the row stale, and one that follows something it does not show brings
/// back the redraws of #3084.
@MainActor
final class MessageRowInputsTests: XCTestCase {
    private let sample = SampleSession()
    private lazy var actions = MessageActionModel(
        conversation: .room(SampleSession.general), composer: ComposerModel(), thread: nil
    )

    override func setUp() async throws {
        sample.seedGeneral()
        sample.join(SampleSession.general, as: .member, role: .participant)
    }

    /// The feed's row for one of `seedGeneral`'s messages: m1 and m2 are mika's, m3 is jo's.
    private func entry(_ id: String) throws -> TimelineFeedEntry {
        let timeline = sample.coordinator.timelines.timeline(for: .room(SampleSession.general))
        let feed = TimelineFeed(
            items: timeline.feedItems,
            layout: .init(unreadAnchorID: nil, groupingWindow: Theme.groupingWindow, newestFirst: false, calendar: .current)
        )
        return try XCTUnwrap(feed.entries.first { $0.item.id == id })
    }

    private func inputs(_ id: String, isCompact: Bool = false) throws -> MessageRowInputs {
        let entry = try entry(id)
        return MessageRowInputs.resolve(
            entry, showsThreadChip: true, focus: MessageRowFocus(of: entry, in: actions), session: sample.coordinator,
            actions: actions, isCompact: isCompact
        )
    }

    func testARowShowsWhatItsAuthorIsInTheRoom() throws {
        XCTAssertNil(try inputs("m1").author.badge)

        sample.occupy(SampleSession.general, nick: "mika", jid: SampleSession.mika, affiliation: .owner)

        let row = try inputs("m1")
        XCTAssertEqual(row.author.badge, .owner)
        XCTAssertEqual(row.author.name, "mika")
    }

    func testSomeoneElsesPresenceLeavesARowAsItWas() throws {
        let before = try inputs("m1")

        sample.occupy(SampleSession.general, nick: "jo", jid: SampleSession.jo, affiliation: .admin, show: "away")
        sample.occupy(SampleSession.design, nick: "mika", jid: SampleSession.mika, affiliation: .owner)

        XCTAssertEqual(try inputs("m1"), before)
    }

    func testOnlyTheHighlightedRowChanges() throws {
        let first = try inputs("m1")
        let second = try inputs("m2")
        XCTAssertFalse(first.focus.isHighlighted)

        actions.highlight(first.entry.id)

        XCTAssertTrue(try inputs("m1").focus.isHighlighted)
        XCTAssertEqual(try inputs("m2"), second)
    }

    #if os(macOS)
    func testOnlyTheRowWithKeyboardFocusChanges() throws {
        let first = try inputs("m1")
        let second = try inputs("m2")
        XCTAssertFalse(second.focus.isKeyboardFocused)

        actions.keyboard.update(rows: [first.entry.id, second.entry.id], newestFirst: false)
        actions.keyboard.move(.up)

        XCTAssertTrue(try inputs("m2").focus.isKeyboardFocused, "the newest row takes the focus first")
        XCTAssertEqual(try inputs("m1"), first)
    }
    #endif

    func testAPinChangesItsRowOnly() throws {
        let first = try inputs("m1")
        let second = try inputs("m2")
        XCTAssertFalse(first.actionContext.isPinned)

        let pins = sample.coordinator.pins
        pins.seed(
            [PinEntry(targetStanzaID: "m1", pinner: nil, pinnedAt: nil, preview: PinPreview(author: nil, authorNick: nil, text: "", messageTimestamp: nil))],
            in: SampleSession.general, fetchedAt: pins.versionBeforeFetch(SampleSession.general)
        )

        XCTAssertTrue(try inputs("m1").actionContext.isPinned)
        XCTAssertEqual(try inputs("m2"), second)
    }

    /// Owners may pin; members wait for what the room allows.
    func testOurStandingInTheRoomDecidesWhetherARowCanBePinned() throws {
        XCTAssertEqual(try inputs("m1").actionContext.pinning, .unknown)

        sample.join(SampleSession.general, as: .owner, role: .moderator)

        XCTAssertEqual(try inputs("m1").actionContext.pinning, .allowed)
    }

    func testARowKnowsWhenItMentionsUs() throws {
        XCTAssertFalse(try inputs("m1").mentionsMe)
        XCTAssertFalse(try inputs("m5").mentionsMe, "our own message never does")
    }

    /// A name learned for someone a body mentions is shown in that body.
    func testALearnedNameReachesTheRowsThatMentionThatPerson() throws {
        var message = WireMessage(
            source: .live, type: .groupchat, from: SampleSession.general.with(resource: "jo"),
            to: SampleSession.ana.jid.with(resource: "phone"),
            identity: MessageIdentity(messageID: "m6", originID: "m6", stanzaID: nil, stanzaIDs: []),
            timestamp: date(0), body: "@theo is it tagged?"
        )
        message.references = [Reference(kind: .mention, uri: "xmpp:\(SampleSession.theo)", begin: 0, end: 5)]
        sample.coordinator.timelines.ingest(message)
        let mentioning = try inputs("m6")
        let other = try inputs("m1")

        sample.coordinator.names.record("Theo Varga", for: SampleSession.theo)

        XCTAssertEqual(try inputs("m6").bodyContext.mentionNames, [SampleSession.theo: "Theo Varga"])
        XCTAssertNotEqual(try inputs("m6"), mentioning)
        XCTAssertEqual(try inputs("m1"), other)
    }

    func testTheCompactPreferenceChangesEveryRow() throws {
        XCTAssertNotEqual(try inputs("m1", isCompact: true), try inputs("m1"))
    }
}
