import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct DiscussionTests {
    private let other = bare("elsewhere@muc.waddle.test")

    private func fixture() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: room, name: "general")]))
        return (session, port)
    }

    private func row(_ id: String, in channel: BareJID = room, unread: Int = 1) -> Discussion {
        Discussion(partner: channel, threadID: id, title: id, author: "Sam", lastActivity: nil,
                   unread: unread, replyCount: 5, call: nil)
    }

    @Test func pagingKeepsFiltersAndKeysThreadsByPartner() async {
        let (session, port) = fixture()
        let list = DiscussionList()
        let query = DiscussionQuery(status: .following, sort: .replies, search: "launch")
        port.discussionPages = [
            .success(DiscussionPage(entries: [row("a")], total: 2, unreadThreads: 0, nextCursor: "opaque")),
            .success(DiscussionPage(entries: [row("a"), row("a", in: other)], total: 2, unreadThreads: 0, nextCursor: nil))
        ]
        await list.load(query, in: session)
        #expect(list.canLoadMore)
        await list.loadMore(in: session)
        #expect(port.discussionRequests.map(\.query) == [query, query])
        #expect(port.discussionRequests.map(\.after) == [nil, "opaque"])
        #expect(list.entries.map(\.partner) == [room, other])
        #expect(!list.canLoadMore)
    }

    @Test func lateSearchCannotReplaceNewResults() async {
        let (session, port) = fixture()
        let list = DiscussionList()
        port.discussionPages = [
            .success(DiscussionPage(entries: [row("old")], total: 1, unreadThreads: 1, nextCursor: nil)),
            .success(DiscussionPage(entries: [row("new")], total: 1, unreadThreads: 1, nextCursor: nil))
        ]
        port.discussionFetches.isHolding = true
        let first = Task { await list.load(DiscussionQuery(search: "old"), in: session) }
        await eventually { port.discussionFetches.count == 1 }
        port.discussionFetches.isHolding = false
        await list.load(DiscussionQuery(search: "new"), in: session)
        port.discussionFetches.release()
        await first.value
        #expect(list.entries.map(\.threadID) == ["new"])
    }

    @Test func aReadIsScopedToTheRequestedDiscussionEvenWithoutACachedInboxRow() async throws {
        let (session, port) = fixture()
        session.handle(.inboxPush(roomRow(unread: 4, last: "latest", updated: 2)))
        try await session.markDiscussionRead(row("focus"))
        #expect(port.inboxReadRequests.map(\.partner) == [room])
        #expect(port.inboxReadRequests.map(\.threadID) == ["focus"])
        #expect(session.unread.count(for: roomConversation) == 4)
    }

    @Test func aNewPushPreventsAStaleDiscussionRead() async {
        let (session, port) = fixture()
        let discussion = Discussion(partner: room, threadID: "focus", title: "Plan", author: nil, lastActivity: date(1),
                                    unread: 1, replyCount: 1, call: nil, lastStanzaID: "old")
        session.handle(.inboxPush(InboxEntry(
            partner: room, kind: .room, lastStanzaID: "new", lastUpdated: Int64(date(2).timeIntervalSince1970), unread: 2,
            preview: "Another reply", thread: .init(id: "focus", title: "Plan", replyCount: 2)
        )))
        await #expect(throws: PortError.rejected) { try await session.markDiscussionRead(discussion) }
        #expect(port.inboxReadRequests.isEmpty)
        #expect(session.unread.threadCount(for: ThreadKey(room: room, threadID: "focus")) == 2)
    }

    @Test func roomReadPagesUnreadDiscussionsAndLeavesOtherRoomsAlone() async throws {
        let (session, port) = fixture()
        session.handle(.inboxPush(roomRow(unread: 4, last: "latest", updated: 2)))
        session.handle(.inboxPush(roomRow(other, unread: 8, last: "other", updated: 5)))
        port.discussionPages = [
            .success(DiscussionPage(entries: [row("a")], total: 2, unreadThreads: 2, nextCursor: "next")),
            .success(DiscussionPage(entries: [row("a"), row("b")], total: 2, unreadThreads: 2, nextCursor: nil))
        ]
        try await session.markRoomAndDiscussionsRead(room)
        #expect(port.discussionRequests.map(\.after) == [nil, "next"])
        #expect(port.discussionRequests.allSatisfy { $0.query == DiscussionQuery(status: .unread, room: room) })
        #expect(port.inboxReadRequests.map(\.partner) == [room, room, room])
        #expect(port.inboxReadRequests.map(\.threadID) == ["a", "b", nil])
        #expect(session.unread.count(for: roomConversation) == 0)
        #expect(session.unread.count(for: .room(other)) == 8)
    }

    @Test func invalidOrFailedPagesDoNotStartAPartialRoomRead() async {
        let (session, port) = fixture()
        for next in [
            Result<DiscussionPage, PortError>.failure(.failed),
            .success(DiscussionPage(entries: [row("b", in: other)], total: 2, unreadThreads: 2, nextCursor: nil)),
            .success(DiscussionPage(entries: [row("c")], total: 2, unreadThreads: 2, nextCursor: "again"))
        ] {
            port.discussionPages = [
                .success(DiscussionPage(entries: [row("a")], total: 2, unreadThreads: 2, nextCursor: "again")),
                next
            ]
            await #expect(throws: PortError.self) { try await session.markRoomAndDiscussionsRead(room) }
        }
        #expect(port.inboxReadRequests.isEmpty)
    }

    @Test func aRoomReadCannotCrossAConnectionChange() async {
        let (session, port) = fixture()
        port.discussionPages = [.success(DiscussionPage(entries: [row("a")], total: 1, unreadThreads: 1, nextCursor: nil))]
        port.discussionFetches.isHolding = true
        let read = Task { try await session.markRoomAndDiscussionsRead(room) }
        await eventually { port.discussionFetches.count == 1 }
        session.handle(.disconnected)
        port.discussionFetches.release()
        await #expect(throws: PortError.self) { try await read.value }
        #expect(port.inboxReadRequests.isEmpty)
    }

    @Test func newRoomActivityWhilePagingIsNotMarkedRead() async {
        let (session, port) = fixture()
        session.handle(.inboxPush(roomRow(unread: 1, last: "original", updated: 1)))
        port.discussionPages = [.success(DiscussionPage(entries: [row("a")], total: 1, unreadThreads: 1, nextCursor: nil))]
        port.discussionFetches.isHolding = true
        let read = Task { try await session.markRoomAndDiscussionsRead(room) }
        await eventually { port.discussionFetches.count == 1 }
        session.handle(.inboxPush(roomRow(unread: 2, last: "new", updated: 2)))
        port.discussionFetches.release()
        await #expect(throws: PortError.self) { try await read.value }
        #expect(port.inboxReadRequests.isEmpty)
        #expect(session.unread.count(for: roomConversation) == 2)
    }

    @Test func anAccountSwitchCannotAppendOrKeepThePreviousAccountsDiscussions() async {
        let (first, firstPort) = fixture()
        let second = SessionCoordinator(account: AccountIdentity(jid: bob, nick: "Bob"), port: FakePort())
        second.status.connection = .online
        let list = DiscussionList()
        firstPort.discussionPages = [
            .success(DiscussionPage(entries: [row("first")], total: 2, unreadThreads: 1, nextCursor: "private"))
        ]
        await list.load(DiscussionQuery(), in: first)
        await list.loadMore(in: second)
        #expect(list.entries.isEmpty)
        #expect(!list.canLoadMore)
        await list.load(DiscussionQuery(), in: second)
        #expect(list.failed)
        #expect(list.entries.isEmpty)
    }

    @Test func aFailedAppendKeepsLoadedRowsAndRetriesTheSameCursor() async {
        let (session, port) = fixture()
        let list = DiscussionList()
        port.discussionPages = [
            .success(DiscussionPage(entries: [row("a")], total: 2, unreadThreads: 1, nextCursor: "next")),
            .failure(.timeout),
            .success(DiscussionPage(entries: [row("b")], total: 2, unreadThreads: 1, nextCursor: nil)),
        ]
        await list.load(DiscussionQuery(), in: session)
        await list.loadMore(in: session)
        #expect(list.failed && list.canLoadMore)
        #expect(list.entries.map(\.threadID) == ["a"])
        await list.loadMore(in: session)
        #expect(!list.failed && !list.canLoadMore)
        #expect(list.entries.map(\.threadID) == ["a", "b"])
        #expect(port.discussionRequests.map(\.after) == [nil, "next", "next"])
    }
}
