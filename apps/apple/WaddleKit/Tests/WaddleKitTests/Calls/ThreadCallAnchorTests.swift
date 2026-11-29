import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct ThreadCallAnchorTests {
    @Test func aFetchedAnchorCanBeLiveButNoOlderKnownAnchorCanJoin() async throws {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port, handlesCalls: true)
        session.status.connection = .online
        _ = session.presence.apply(WirePresence(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: me.fullJID, statusCodes: [110])
        ))
        session.calls.groupPresence.apply(WirePresence(
            from: room.with(resource: "Bob")!, kind: .available,
            groupCall: .init(isPreparing: false, media: .init(audio: true, video: true))
        ))

        let first = ThreadKey(room: room, threadID: "first-call")
        let second = ThreadKey(room: room, threadID: "second-call")
        port.threadPages[first.threadID] = archive(first, at: 1)
        port.threadPages[second.threadID] = archive(second, at: 2)
        await session.loadThreadHistory(first)

        let root = try #require(session.threadRoot(of: first.threadID, in: roomConversation))
        #expect(session.callAnchorCard(for: root)?.action == .join)

        await session.loadThreadHistory(second)
        #expect(session.callAnchorCard(for: root)?.title == "Call ended")
        #expect(session.callAnchorCard(for: root)?.action == nil)
    }

    private func archive(_ thread: ThreadKey, at seconds: TimeInterval) -> ArchivePage {
        let id = "anchor-\(thread.threadID)"
        var message = WireMessage(
            source: .archive(mamID: id),
            type: .groupchat,
            from: jid(room.description),
            to: me.jid.with(resource: "phone"),
            identity: MessageIdentity(messageID: id, stanzaIDs: [StanzaID(id: id, by: room)]),
            timestamp: date(seconds),
            body: "Bob started a call",
            thread: thread.threadID
        )
        message.callThread = CallThreadAnchor(kind: .room, hasVideo: true, started: date(seconds))
        return ArchivePage(messages: [message], first: id, isComplete: true)
    }
}
