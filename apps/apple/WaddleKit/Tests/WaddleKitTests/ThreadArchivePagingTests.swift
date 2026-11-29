import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Room thread archive reconciliation")
struct ThreadArchivePagingTests {
    private let thread = ThreadKey(room: room, threadID: "root")

    @Test func overlappingRefreshDropsTheRetractedReplyAndKeepsTheOlderPrefix() async {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? self.page((51...100).map(self.reply)) : self.page((1...50).map(self.reply))
        }
        await session.loadThreadHistory(thread)
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.contains { $0.body == "Reply 75" } == true)
        var roomCopy = reply(75)
        roomCopy.source = .live
        session.route(roomCopy)

        // The archive clears the tombstone's thread fields, leaving it out of this query.
        port.threadHistoryResponse = { _, _ in self.page((50...100).filter { $0 != 75 }.map(self.reply)) }
        await session.loadThreadHistory(thread)

        let expected = (1...100).filter { $0 != 75 }.map { "Reply \($0)" }
        let history = session.threadHistory.history(for: thread)
        let live = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(history?.replies.map(\.body) == expected)
        #expect(live.map(\.body) == ["Reply 75"])
        #expect(history?.merging(live: live).map(\.body) == expected)
    }

    @Test func liveRetractionReachesAnOlderReplyAfterItHasRendered() async {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? self.page([self.reply(2)]) : self.page([self.reply(1)], complete: true)
        }
        await session.openThread(thread)
        await session.loadOlderThreadHistory(thread)
        let before = session.threadHistory.history(for: thread)?.replies.first
        #expect(before?.body == "Reply 1")
        #expect(before?.tombstone == nil)
        #expect(session.timelines.timeline(for: roomConversation).item(withID: "reply-1") == nil)

        var retraction = roomMessage(nil, from: "bob", stanzaID: "retraction")
        retraction.retractsID = "reply-1"
        session.route(retraction)

        let after = session.threadHistory.history(for: thread)?.replies.first
        #expect(after?.presentationID == before?.presentationID)
        #expect(after?.tombstone == .retracted)
    }

    @Test func pendingCorrectionsSurvivePagingAndOverlappingRefresh() async {
        let (session, port) = online()
        let targets = (1...201).map(reply)
        let corrections = (1...201).map { number in
            self.correction(number + 201, target: number, body: "Corrected \(number)")
        }
        // Fill the last page so all 201 corrections load before any target.
        let messages = targets + corrections + (403...451).map(reply)
        port.threadHistoryResponse = { _, cursor in
            let end = cursor.flatMap { uid in messages.firstIndex { $0.source == .archive(mamID: uid) } } ?? messages.count
            let start = max(0, end - 50)
            return self.page(Array(messages[start..<end]), complete: start == 0)
        }
        await session.loadThreadHistory(thread)
        for _ in 0..<4 { await session.loadOlderThreadHistory(thread) }
        await session.loadThreadHistory(thread)
        for _ in 0..<5 { await session.loadOlderThreadHistory(thread) }

        #expect(session.threadHistory.history(for: thread)?.replies.prefix(201).map(\.body) ==
            (1...201).map { "Corrected \($0)" })
    }

    @Test func equalStampRepliesAndCorrectionsFollowArchiveOrderAcrossPages() async throws {
        let (session, port) = online()
        let newest = [reply(3), correction(5, target: 1, body: "Newer edit")]
        let older = [reply(1), reply(2), correction(4, target: 1, body: "Older edit")]
        port.threadHistoryResponse = { _, cursor in
            let messages = (cursor == nil ? newest : older).map { original -> WireMessage in
                var message = original
                message.timestamp = date(1)
                return message
            }
            return self.page(messages, complete: cursor != nil)
        }
        await session.loadThreadHistory(thread)
        await session.loadOlderThreadHistory(thread)

        let history = try #require(session.threadHistory.history(for: thread))
        #expect(history.replies.map(\.body) == ["Newer edit", "Reply 2", "Reply 3"])
    }

    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        return (session, port)
    }

    private func reply(_ number: Int) -> WireMessage {
        var message = roomMessage(
            "Reply \(number)", from: "bob", stanzaID: "reply-\(number)", originID: "client-\(number)",
            at: date(TimeInterval(number)), source: .archive(mamID: "archive-\(number)")
        )
        message.thread = thread.threadID
        return message
    }

    private func correction(_ number: Int, target: Int, body: String) -> WireMessage {
        var message = reply(number)
        message.body = body
        message.replacesID = "client-\(target)"
        return message
    }

    private func page(_ messages: [WireMessage], complete: Bool = false) -> ArchivePage {
        let first: String? = switch messages.first?.source {
        case let .archive(mamID): mamID
        default: nil
        }
        return ArchivePage(messages: messages, first: first, isComplete: complete)
    }
}
