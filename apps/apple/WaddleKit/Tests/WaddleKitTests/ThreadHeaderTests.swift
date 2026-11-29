import Foundation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

private func archived(
    _ body: String,
    from nick: String = "carol",
    id: String,
    at seconds: TimeInterval,
    thread: String? = nil,
    parent: String? = nil
) -> WireMessage {
    var message = roomMessage(body, from: nick, stanzaID: id, at: date(seconds), source: .archive(mamID: id))
    message.thread = thread
    message.parentThread = parent
    return message
}

/// The thread screen's header, as web's thread panel header: the root as
/// its title, "Started by · N replies · active …", faces, and a
/// breadcrumb for a sub-thread.
@MainActor
@Suite("Thread header")
struct ThreadHeaderTests {
    private func session() -> SessionCoordinator {
        let coordinator = SessionCoordinator(account: me, port: FakePort())
        coordinator.ingestArchive(ArchivePage(messages: [
            archived("Shall we  move\nthe release?", from: "priya", id: "root", at: 1),
            archived("Thursday works", from: "jo", id: "r1", at: 2, thread: "root"),
            archived("Android needs a day", from: "mika", id: "r2", at: 3, thread: "root"),
            archived("I can pair", from: "theo", id: "s1", at: 4, thread: "r2", parent: "root"),
            archived("Deeper", from: "erin", id: "t1", at: 5, thread: "s1", parent: "r2"),
        ], first: "root", isComplete: true))
        return coordinator
    }

    @Test func aTopLevelThreadsHeader() throws {
        let coordinator = session()
        let timeline = coordinator.timelines.timeline(for: roomConversation)
        let header = ThreadHeader(
            root: coordinator.threadRoot(of: "root", in: roomConversation),
            replies: timeline.threadReplies(threadID: "root"),
            replyCount: 4,
            breadcrumb: coordinator.threadBreadcrumb(of: "root", in: roomConversation)
        )
        #expect(header.title == .text("Shall we move the release?"))
        #expect(header.startedBy == "priya")
        #expect(header.replyCount == 4)
        #expect(header.lastActivity == date(3))
        // Newest reply first, then the thread's starter.
        #expect(header.faces.map(\.name) == ["mika", "jo", "priya"])
        #expect(header.otherParticipantCount == 0)
        #expect(header.breadcrumb.map(\.threadID) == ["root"])
        #expect(!header.isSubThread)
        #expect(header.parent == nil)
    }

    @Test func aSubThreadsBreadcrumbRunsFromTheTopThread() {
        let coordinator = session()
        let crumbs = coordinator.threadBreadcrumb(of: "s1", in: roomConversation)
        #expect(crumbs.map(\.threadID) == ["root", "r2", "s1"])
        #expect(crumbs.map(\.title) == [.text("Shall we move the release?"), .text("Android needs a day"), .text("I can pair")])
    }

    @Test(arguments: [false, true])
    func aGrandchildKeepsTheArchiveOnlyAncestorTitleUnlessAStreamGapMakesItStale(streamGap: Bool) async {
        let port = FakePort()
        let coordinator = SessionCoordinator(account: me, port: port)
        coordinator.status.connection = .online
        let ancestor = ThreadKey(room: room, threadID: "root")
        let child = ThreadKey(room: room, threadID: "r2")
        let grandchild = ThreadKey(room: room, threadID: "s1")
        let childRoot = archived("Android needs a day", id: "r2", at: 2, thread: "root")
        let grandchildRoot = archived("I can pair", id: "s1", at: 3, thread: "r2", parent: "root")
        port.threadPages[ancestor.threadID] = ArchivePage(
            messages: [archived("Shall we move the release?", id: "root", at: 1), childRoot],
            first: nil, isComplete: true
        )
        port.threadPages[child.threadID] = ArchivePage(
            messages: [childRoot, grandchildRoot], first: nil, isComplete: true
        )
        port.threadPages[grandchild.threadID] = ArchivePage(
            messages: [grandchildRoot], first: nil, isComplete: true
        )

        await coordinator.openThread(ancestor)
        coordinator.closeThread(ancestor)
        await coordinator.openThread(child)
        if streamGap {
            coordinator.handle(.disconnected)
            coordinator.reconnectTask?.cancel()
            coordinator.status.connection = .online
            await coordinator.reloadActiveConversation()
        }
        coordinator.closeThread(child)
        await coordinator.openThread(grandchild)

        #expect(coordinator.threadHistory.history(for: ancestor) == nil)
        let crumbs = coordinator.threadBreadcrumb(of: grandchild.threadID, in: roomConversation)
        #expect(crumbs.map(\.threadID) == ["root", "r2", "s1"])
        let ancestorTitle: ThreadSummary.Snippet? = streamGap ? nil : .text("Shall we move the release?")
        #expect(crumbs.map(\.title) == [ancestorTitle, .text("Android needs a day"), .text("I can pair")])
    }

    @Test func aSubThreadsHeaderIsItsReply() {
        let coordinator = session()
        let timeline = coordinator.timelines.timeline(for: roomConversation)
        let header = ThreadHeader(
            root: coordinator.threadRoot(of: "r2", in: roomConversation),
            replies: timeline.threadReplies(threadID: "r2"),
            replyCount: 2,
            breadcrumb: coordinator.threadBreadcrumb(of: "r2", in: roomConversation)
        )
        #expect(header.title == .text("Android needs a day"))
        #expect(header.startedBy == "mika")
        #expect(header.isSubThread)
        #expect(header.breadcrumb.map(\.threadID) == ["root", "r2"])
        #expect(header.parent?.threadID == "root")
        #expect(header.lastActivity == date(4))
    }

    @Test func aThreadWhoseRootIsNotLoaded() {
        let coordinator = SessionCoordinator(account: me, port: FakePort())
        let header = ThreadHeader(
            root: coordinator.threadRoot(of: "ghost", in: roomConversation),
            replies: [],
            replyCount: 0,
            breadcrumb: coordinator.threadBreadcrumb(of: "ghost", in: roomConversation)
        )
        #expect(header.title == nil)
        #expect(header.startedBy == nil)
        #expect(header.lastActivity == nil)
        #expect(header.faces.isEmpty)
        #expect(header.breadcrumb == [ThreadCrumb(threadID: "ghost", title: nil)])
    }

    @Test func atMostFourFacesWithTheRestCounted() {
        let replies = ["a", "b", "c", "d", "e"].enumerated().map { index, nick in
            TimelineItem(
                id: nick,
                conversation: roomConversation,
                isMine: false,
                message: archived(nick, from: nick, id: nick, at: TimeInterval(index + 2), thread: "root"),
                body: nick
            )
        }
        let header = ThreadHeader(root: nil, replies: replies, replyCount: 5, breadcrumb: [])
        #expect(header.faces.map(\.name) == ["e", "d", "c", "b"])
        #expect(header.otherParticipantCount == 1)
    }
}
