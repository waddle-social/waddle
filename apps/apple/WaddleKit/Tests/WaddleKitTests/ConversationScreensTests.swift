import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

/// The Mac split view can hold two screens for one conversation. The
/// conversation is on screen until the last of them closes.
@MainActor
@Suite("Screens showing one conversation")
struct ConversationScreensTests {
    private func online(timelineCapacity: Int = 500) -> SessionCoordinator {
        let coordinator = SessionCoordinator(account: me, port: FakePort(), timelineCapacity: timelineCapacity)
        coordinator.status.connection = .online
        coordinator.isSendReady = true
        coordinator.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: room, name: "general")]))
        return coordinator
    }

    @Test func closingOneOfTwoScreensKeepsTheConversationRead() async {
        let coordinator = online()
        let first = ConversationScreenID(), second = ConversationScreenID()
        await coordinator.open(roomConversation, screen: first)
        await coordinator.open(roomConversation, screen: second)

        coordinator.close(roomConversation, screen: first)
        coordinator.handle(.message(roomMessage("m1", from: "bob", stanzaID: "s1")))

        #expect(coordinator.visibleConversation == roomConversation)
        #expect(coordinator.unread.count(for: roomConversation) == 0)
    }

    @Test func closingTheLastScreenLetsMessagesCountAsUnread() async {
        let coordinator = online()
        let first = ConversationScreenID(), second = ConversationScreenID()
        await coordinator.open(roomConversation, screen: first)
        await coordinator.open(roomConversation, screen: second)

        coordinator.close(roomConversation, screen: first)
        coordinator.close(roomConversation, screen: second)
        coordinator.handle(.message(roomMessage("m1", from: "bob", stanzaID: "s1")))

        #expect(coordinator.visibleConversation == nil)
        #expect(coordinator.unread.count(for: roomConversation) == 1)
    }

    /// A screen closed for a conversation it was replaced in must not
    /// keep the next conversation's screens from closing it.
    @Test func screensOfTheConversationShownBeforeAreForgotten() async {
        let coordinator = online()
        let first = ConversationScreenID(), second = ConversationScreenID()
        await coordinator.open(roomConversation, screen: first)
        await coordinator.open(bobConversation, screen: second)

        coordinator.close(bobConversation, screen: second)

        #expect(coordinator.visibleConversation == nil)
    }

    @Test func aScreenThatOpensTwiceClosesOnce() async {
        let coordinator = online()
        let screen = ConversationScreenID()
        await coordinator.open(roomConversation, screen: screen)
        await coordinator.open(roomConversation, screen: screen)

        coordinator.close(roomConversation, screen: screen)

        #expect(coordinator.visibleConversation == nil)
    }

    @Test func retentionLastsUntilTheLastReaderReleasesAndTheNextLiveInsert() {
        let coordinator = online(timelineCapacity: 2)
        let first = ConversationScreenID(), second = ConversationScreenID()
        coordinator.retainTimeline(of: roomConversation, for: first)
        coordinator.retainTimeline(of: roomConversation, for: first)
        coordinator.retainTimeline(of: roomConversation, for: second)
        coordinator.releaseTimeline(of: roomConversation, for: first)
        let timeline = coordinator.timelines.timeline(for: roomConversation)
        for i in 1...3 {
            coordinator.route(roomMessage("live", from: "bob", stanzaID: "live-\(i)"))
        }
        #expect(timeline.items.map(\.id) == ["live-1", "live-2", "live-3"])

        coordinator.releaseTimeline(of: roomConversation, for: first)
        coordinator.releaseTimeline(of: roomConversation, for: second)
        #expect(timeline.items.map(\.id) == ["live-1", "live-2", "live-3"])
        coordinator.timelines.ingest(contentsOf: [
            roomMessage("archive", from: "bob", stanzaID: "s0", at: date(0), source: .archive(mamID: "s0")),
        ])
        #expect(timeline.items.map(\.id) == ["s0", "live-1", "live-2", "live-3"])

        coordinator.route(roomMessage("live", from: "bob", stanzaID: "live-4"))
        #expect(timeline.items.map(\.id) == ["live-3", "live-4"])
    }

    @Test func openingAnotherConversationLeavesTheFirstTimelineRetained() async {
        let coordinator = online(timelineCapacity: 2)
        let first = ConversationScreenID(), second = ConversationScreenID()
        coordinator.retainTimeline(of: roomConversation, for: first)
        await coordinator.open(roomConversation, screen: first)
        await coordinator.open(bobConversation, screen: second)
        #expect(coordinator.visibleConversation == bobConversation)

        for i in 1...3 {
            coordinator.route(roomMessage("room", from: "bob", stanzaID: "r\(i)"))
            coordinator.route(directMessage(
                "direct", from: jid("bob@waddle.test/laptop"), to: jid("alice@waddle.test/phone"), id: "d\(i)"
            ))
        }
        #expect(coordinator.timelines.timeline(for: roomConversation).items.map(\.id) == ["r1", "r2", "r3"])
        #expect(coordinator.timelines.timeline(for: bobConversation).items.map(\.id) == ["d2", "d3"])
    }
}
