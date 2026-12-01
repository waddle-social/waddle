import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

/// Opening a conversation with unread messages puts the "New messages"
/// divider above the first of them. In the split view the conversation
/// screen is built twice, so two screens open it, one after the other.
@MainActor
@Suite("The new messages divider")
struct NewMessagesDividerTests {
    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let coordinator = SessionCoordinator(account: me, port: port)
        coordinator.status.connection = .online
        coordinator.isSendReady = true
        coordinator.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: room, name: "general")]))
        return (coordinator, port)
    }

    private func archived(_ stanzaIDs: [String]) -> ArchivePage {
        ArchivePage(
            messages: stanzaIDs.enumerated().map { index, id in
                roomMessage(id, from: "bob", stanzaID: id, at: date(TimeInterval(index)), source: .archive(mamID: id))
            },
            first: stanzaIDs.first, isComplete: true)
    }

    private func row(_ id: String, in coordinator: SessionCoordinator) -> String? {
        coordinator.timelines.timeline(for: roomConversation).item(withID: id)?.presentationID
    }

    @Test func openingAnUnreadRoomLoadsItsStateInRequestOrder() async throws {
        let (coordinator, port) = online()
        let screen = ConversationScreenID()
        let pin = PinEntry(targetStanzaID: "s1", pinner: nil, pinnedAt: nil,
                           preview: PinPreview(author: nil, authorNick: "bob", text: "s1", messageTimestamp: nil))
        let bot = RoomBot(jid: bare("helper@extensions.waddle.test"), name: "Helper")
        let cursor = DisplayedCursor(conversation: room, stanzaID: "s3", stanzaIDBy: room)
        port.historyPages = [archived(["s1", "s2", "s3"])]
        port.pinsByConversation[room] = [pin]
        port.roomBots[room] = [bot]
        port.conversationRequests = []
        coordinator.handle(.inboxPush(InboxEntry(
            partner: room, kind: .room, lastStanzaID: "s3", lastUpdated: 3, unread: 2, preview: "s3")))

        await coordinator.open(roomConversation, screen: screen)

        #expect(port.conversationRequests == [
            .join(room),
            .history(roomConversation, before: nil, max: SessionCoordinator.historyPageSize),
            .markInboxRead(room, threadID: nil),
            .displayed("s3", roomConversation),
            .supportsDisplayedCursorPublish,
            .publishDisplayedCursor(cursor),
            .pins(room),
            .roomBots(room),
        ])
        #expect(coordinator.visibleConversation == roomConversation)
        #expect(coordinator.unread.activeConversation == roomConversation)
        #expect(coordinator.unread.count(for: roomConversation) == 0)
        #expect(coordinator.inbox.entry(for: room)?.unread == 0)
        #expect(!coordinator.inbox.isUnreadOnServer(room))
        #expect(coordinator.history.state(of: roomConversation).hasLoadedLatest)
        let firstUnread = try #require(row("s2", in: coordinator))
        #expect(coordinator.unreadAnchor(for: roomConversation) == firstUnread)
        #expect(coordinator.pins.pins(in: room) == [pin])
        #expect(coordinator.roomBots.bots(in: room) == [bot])

        coordinator.close(roomConversation, screen: screen)
        port.conversationRequests = []
        await coordinator.open(roomConversation, screen: ConversationScreenID())

        // The fake has not echoed our join, but the loaded archive needs no new read.
        #expect(port.conversationRequests == [.join(room), .pins(room), .roomBots(room)])
        #expect(coordinator.unreadAnchor(for: roomConversation) == firstUnread)
        #expect(coordinator.pins.pins(in: room) == [pin])
        #expect(coordinator.roomBots.bots(in: room) == [bot])
    }

    @Test func aSecondScreenOpeningTheConversationStillShowsTheDivider() async {
        let (coordinator, port) = online()
        port.historyPages = [archived(["s1", "s2", "s3"])]
        coordinator.unread.set(2, for: roomConversation)

        // The first open clears the count the second would have read.
        await coordinator.open(roomConversation)
        await coordinator.open(roomConversation)

        #expect(coordinator.unreadAnchor(for: roomConversation) == row("s2", in: coordinator))
    }

    @Test func theDividerStaysWhenTheFirstScreenGoesWhileItOpens() async {
        let (coordinator, port) = online()
        port.historyPages = [archived(["s1", "s2", "s3"])]
        port.holdsHistory = true
        coordinator.unread.set(2, for: roomConversation)

        let first = Task { await coordinator.open(roomConversation) }
        while port.heldHistory.isEmpty { await Task.yield() }
        let second = Task { await coordinator.open(roomConversation) }
        for _ in 0..<20 { await Task.yield() }
        // The first screen is replaced before its open finished.
        coordinator.close(roomConversation)
        port.holdsHistory = false
        port.releaseHistory()
        await first.value
        await second.value

        #expect(coordinator.unreadAnchor(for: roomConversation) == row("s2", in: coordinator))
    }

    /// The first screen opens, is gone, and the next opens; on a phone a
    /// thread or the details cover the conversation and uncover it.
    @Test func theDividerStaysWhenTheConversationIsOpenedAgain() async {
        let (coordinator, port) = online()
        port.historyPages = [archived(["s1", "s2", "s3"])]
        coordinator.unread.set(2, for: roomConversation)
        await coordinator.open(roomConversation)
        coordinator.close(roomConversation)

        await coordinator.open(roomConversation)

        #expect(coordinator.unreadAnchor(for: roomConversation) == row("s2", in: coordinator))
    }

    @Test func openingAnotherConversationForgetsTheDivider() async {
        let (coordinator, port) = online()
        port.historyPages = [archived(["s1", "s2", "s3"])]
        coordinator.unread.set(2, for: roomConversation)
        await coordinator.open(roomConversation)
        coordinator.close(roomConversation)

        await coordinator.open(bobConversation)
        coordinator.close(bobConversation)
        #expect(coordinator.unreadAnchor(for: roomConversation) == nil)

        // Back again with everything read: no divider.
        await coordinator.open(roomConversation)
        #expect(coordinator.unreadAnchor(for: roomConversation) == nil)
    }
}
