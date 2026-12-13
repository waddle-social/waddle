import Foundation
import Observation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Room thread archive reconciliation")
struct ThreadArchivePagingTests {
    private let thread = ThreadKey(room: room, threadID: "root")

    @Test func overlappingRefreshKeepsTheResidentReplyAndTheOlderPrefix() async {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? self.page((51...100).map(self.reply)) : self.page((1...50).map(self.reply))
        }
        await session.openThread(thread)
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.contains { $0.body == "Reply 75" } == true)
        var roomCopy = reply(75)
        roomCopy.source = .live
        session.route(roomCopy)

        // A missing result can be a dropped stanza, even inside the returned range.
        port.threadHistoryResponse = { requested, _ in
            if requested != self.thread { return self.page([], complete: true) }
            return self.page((50...100).filter { $0 != 75 }.map(self.reply))
        }
        await session.loadThreadHistory(thread)

        let expected = (1...100).filter { $0 != 75 }.map { "Reply \($0)" }
        let history = session.threadHistory.history(for: thread)
        let live = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(history?.replies.map(\.body) == expected)
        #expect(history?.merging(live: live).map(\.body) == (1...100).map { "Reply \($0)" })

        session.closeThread(thread)
        let other = ThreadKey(room: room, threadID: "other")
        await session.openThread(other)
        session.closeThread(other)
        #expect(session.threadHistory.history(for: thread) == nil)

        session.route(roomCopy)
        await session.openThread(thread)
        let reopened = session.threadHistory.history(for: thread)
        let roomReplies = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(reopened?.merging(live: roomReplies).map(\.body) == (50...100).map { "Reply \($0)" })
    }

    @Test func aCompleteThreadPageCanOmitAResidentReplyWithoutRetractingIt() async {
        let (session, port) = online()
        var resident = reply(1)
        resident.source = .live
        session.route(resident)
        port.threadPages[thread.threadID] = page([reply(1), reply(2)], complete: true)
        await session.openThread(thread)
        session.closeThread(thread)

        port.threadPages[thread.threadID] = page([reply(2)], complete: true)
        await session.openThread(thread)

        let timeline = session.timelines.timeline(for: roomConversation)
        #expect(timeline.item(withID: "reply-1")?.tombstone == nil)
        let replies = timeline.threadReplies(threadID: thread.threadID)
        #expect(session.threadHistory.history(for: thread)?.merging(live: replies).map(\.body) == ["Reply 1", "Reply 2"])
    }

    @Test(arguments: [false, true])
    func reconnectReopensPagingForTheUnverifiedOlderPrefix(anotherThreadIsFocused: Bool) async {
        let (session, port) = online()
        let newest = page((51...100).map(reply))
        let older = page((1...50).map(reply), complete: true)
        let empty = page([], complete: true)
        port.threadHistoryResponse = { requested, cursor in
            guard requested == self.thread else { return empty }
            return cursor == nil ? newest : older
        }
        await session.openThread(thread)
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: false))
        #expect(session.threadHistory.history(for: thread)?.replies.contains { $0.body == "Reply 10" } == true)
        var roomCopy = reply(10)
        roomCopy.source = .live
        session.route(roomCopy)
        if anotherThreadIsFocused {
            await session.openThread(ThreadKey(room: room, threadID: "other"))
        }

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        // The retraction stripped reply 10's thread fields while offline.
        let revalidated = page((1...50).filter { $0 != 10 }.map(reply), complete: true)
        port.threadHistoryResponse = { requested, cursor in
            guard requested == self.thread else { return empty }
            return cursor == nil ? newest : revalidated
        }
        session.status.connection = .online
        await session.reloadActiveConversation()

        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == (51...100).map { "Reply \($0)" })
        let beforeOlder = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(session.threadHistory.history(for: thread)?.merging(live: beforeOlder).contains { $0.body == "Reply 10" } == false)
        await session.loadOlderThreadHistory(thread)
        let cursors = port.threadRequests.filter { $0.threadID == thread.threadID }.map(\.cursor)
        #expect(cursors == [nil, "archive-51", nil, "archive-51"])
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: false))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) ==
            (1...100).filter { $0 != 10 }.map { "Reply \($0)" })
        let roomReplies = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(session.threadHistory.history(for: thread)?.merging(live: roomReplies).contains { $0.body == "Reply 10" } == false)
    }

    @Test func leavingAndRejoiningRestartsPagingForArchiveOnlyReplies() async {
        let (session, port) = online()
        let selfPresence = WirePresence(
            from: room.with(resource: me.nick)!, kind: .available,
            occupant: .init(affiliation: nil, role: nil, realJID: me.fullJID, statusCodes: [110])
        )
        session.handle(.presence(selfPresence))
        let newest = page((51...100).map(reply))
        let older = page((1...50).map(reply), complete: true)
        port.threadHistoryResponse = { _, cursor in cursor == nil ? newest : older }
        await session.openThread(thread)
        await session.loadOlderThreadHistory(thread)
        session.closeThread(thread)
        session.handle(.presence(WirePresence(from: selfPresence.from, kind: .unavailable, occupant: selfPresence.occupant)))
        #expect(!session.presence.joinedRooms.contains(room))
        session.handle(.presence(selfPresence))
        let replacement = page((1...50).filter { $0 != 10 }.map(reply), complete: true)
        port.threadHistoryResponse = { _, cursor in cursor == nil ? newest : replacement }

        await session.openThread(thread)
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) == (51...100).map { "Reply \($0)" })
        await session.loadOlderThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.map(\.body) ==
            (1...100).filter { $0 != 10 }.map { "Reply \($0)" })
    }

    @Test func anOldRoomCopyReplayedByVerifiedAliasCannotFillAnArchiveGap() async {
        let (session, port) = online()
        var original = reply(1)
        original.identity = .init(originID: "client-1")
        original.authorRealJID = bare("bob@example.test")
        port.threadPages[thread.threadID] = page([original, reply(2)], complete: true)
        await session.openThread(thread)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        var lateCopy = reply(1)
        lateCopy.source = .live
        lateCopy.authorRealJID = original.authorRealJID
        session.route(lateCopy)
        port.threadPages[thread.threadID] = page([reply(2)], complete: true)
        await session.reloadActiveConversation()

        let roomReplies = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        #expect(session.threadHistory.history(for: thread)?.merging(live: roomReplies).map(\.body) == ["Reply 2"])
    }

    @Test func freshRoomHistoryCanCorroborateACopyQuarantinedByAStreamGap() async {
        let (session, port) = online()
        let original = reply(1)
        var roomCopy = original
        roomCopy.source = .live
        session.route(roomCopy)
        port.threadPages[thread.threadID] = page([original], complete: true)
        await session.openThread(thread)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        let roomTimeline = session.timelines.timeline(for: roomConversation)
        #expect(roomTimeline.threadReplies(threadID: thread.threadID).isEmpty)

        var freshThreadCopy = original
        freshThreadCopy.body = "Fresh thread reply"
        port.threadPages[thread.threadID] = page([freshThreadCopy], complete: true)
        await session.reloadActiveConversation()
        #expect(roomTimeline.threadReplies(threadID: thread.threadID).map(\.body) == ["Fresh thread reply"])

        port.historyPages = [page([original], complete: true)]
        await session.loadLatest(roomConversation)
        #expect(roomTimeline.threadReplies(threadID: thread.threadID).map(\.body) == ["Reply 1"])
    }

    @Test(arguments: [false, true])
    func pagingTheOriginalRoomStanzaKeepsTheCorrectionFoundByTheThread(roomPageFirst: Bool) async {
        let (session, port) = online()
        let original = reply(1)
        var live = original
        live.source = .live
        session.route(live)
        let beforeGap = roomMessage("Before gap", from: "bob", stanzaID: "before-gap", at: date(3), source: .archive(mamID: "archive-3"))
        port.historyPages = [page([beforeGap])]
        await session.loadLatest(roomConversation)
        port.threadPages[thread.threadID] = page([original], complete: true)
        await session.openThread(thread)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        let afterGap = roomMessage("After gap", from: "bob", stanzaID: "after-gap", at: date(4), source: .archive(mamID: "archive-4"))
        port.historyPages = [page([afterGap]), page([original], complete: true)]
        await session.loadLatest(roomConversation)
        #expect(session.history.state(of: roomConversation).olderCursor == "archive-3")
        if roomPageFirst { await session.loadOlder(roomConversation) }
        port.threadPages[thread.threadID] = page([original, correction(2, target: 1, body: "Edited offline")], complete: true)
        await session.reloadActiveConversation()
        let timeline = session.timelines.timeline(for: roomConversation)
        if !roomPageFirst {
            #expect(timeline.threadItem(withID: "reply-1")?.body == "Edited offline")
            await session.loadOlder(roomConversation)
        }

        let history = session.threadHistory.history(for: thread)
        let roomReplies = timeline.threadReplies(threadID: thread.threadID)
        #expect(history?.merging(live: roomReplies).first?.body == "Edited offline")
    }

    @Test func confirmedArchiveReplySuppliesTheSubThreadRootAndOutboundParentAfterReconnect() async {
        let (session, port) = online()
        await reconnectWithReplyOutsideTheRoomPage(session, port)
        session.isSendReady = true
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: room, name: "general")]))

        #expect(session.threadRoot(of: "reply-1", in: roomConversation)?.body == "Fresh archive reply")
        #expect(session.threadBreadcrumb(of: "reply-1", in: roomConversation).map(\.threadID) == ["root", "reply-1"])
        await session.send(Draft(text: "Sub-thread reply", thread: "reply-1"), in: roomConversation)
        #expect(port.sent.last?.options.thread == ThreadTarget(id: "reply-1", parent: "root"))
    }

    @Test func confirmedArchiveReplyKeepsTheRoomFeedsReplyChipAfterReconnect() async throws {
        let (session, port) = online()
        await reconnectWithReplyOutsideTheRoomPage(session, port)

        let timeline = session.timelines.timeline(for: roomConversation)
        let root = try #require(timeline.feedItems.first { $0.id == "root" })
        #expect(timeline.threadSummary(for: root)?.replyCount == 1)
        #expect(timeline.threadDescendants(of: root).map(\.body) == ["Fresh archive reply"])
    }

    @Test func replacingAnArchivedReplyUpdatesTheThreadSummaryAtTheSameItemRevision() async throws {
        let (session, port) = online()
        await reconnectWithReplyOutsideTheRoomPage(session, port)
        let timeline = session.timelines.timeline(for: roomConversation)
        let root = try #require(timeline.item(withID: "root"))
        let published = timeline.items
        let itemRevision = timeline.revision
        let archivedRepliesRevision = timeline.archivedRepliesRevision

        var newer = reply(1)
        newer.body = "New archive reply"
        port.threadPages[thread.threadID] = page([newer], complete: true)
        await session.loadThreadHistory(thread)

        #expect(timeline.items == published)
        #expect(timeline.revision == itemRevision)
        #expect(timeline.archivedRepliesRevision == archivedRepliesRevision + 1)
        #expect(timeline.threadSummary(for: root)?.latestReply?.snippet == .text("New archive reply"))
    }

    /// The call card's message count and the stage's unread badge read the
    /// thread through these queries and nothing else.
    @Test func replacingAnArchivedReplyInvalidatesAThreadQueryThatReadsNothingElse() async throws {
        let (session, port) = online()
        await reconnectWithReplyOutsideTheRoomPage(session, port)
        let timeline = session.timelines.timeline(for: roomConversation)
        let root = try #require(timeline.item(withID: "root"))
        let itemRevision = timeline.revision

        let queries: [(name: String, read: () -> Void)] = [
            ("threadReplies", { _ = timeline.threadReplies(threadID: self.thread.threadID) }),
            ("threadDescendants", { _ = timeline.threadDescendants(of: root) }),
            ("threadSummary", { _ = timeline.threadSummary(for: root) }),
        ]
        let invalidated = Invalidations()
        for query in queries {
            let name = query.name
            withObservationTracking(query.read) { invalidated.record(name) }
        }

        var newer = reply(1)
        newer.body = "New archive reply"
        port.threadPages[thread.threadID] = page([newer], complete: true)
        await session.loadThreadHistory(thread)

        #expect(timeline.revision == itemRevision)
        #expect(invalidated.names == Set(queries.map(\.name)))
    }

    @Test(arguments: [false, true])
    func evictingAClosedThreadKeepsItsConfirmedResidentReplyUntilTheNextGap(roomDeparture: Bool) async throws {
        let (session, port) = online()
        await reconnectWithReplyOutsideTheRoomPage(session, port)
        let timeline = session.timelines.timeline(for: roomConversation)
        let root = try #require(timeline.item(withID: "root"))
        #expect(timeline.replyCount(for: root) == 1)

        session.closeThread(thread)
        let other = ThreadKey(room: room, threadID: "other")
        await session.openThread(other)
        session.closeThread(other)

        #expect(session.threadHistory.history(for: thread) == nil)
        #expect(timeline.threadDescendants(of: root).map(\.body) == ["Fresh archive reply"])
        var edit = correction(3, target: 1, body: "Edited after eviction")
        edit.source = .live
        session.route(edit)
        #expect(timeline.threadDescendants(of: root).map(\.body) == ["Edited after eviction"])

        var tombstone = reply(1)
        tombstone.body = nil
        tombstone.thread = nil
        tombstone.isRetracted = true
        port.historyPages = [page([tombstone], complete: true)]
        await session.loadLatest(roomConversation)
        #expect(timeline.threadItem(withID: "reply-1")?.tombstone == .retracted)

        if roomDeparture {
            session.handle(.presence(WirePresence(
                from: room.with(resource: me.nick)!, kind: .unavailable,
                occupant: .init(affiliation: nil, role: nil, realJID: me.fullJID, statusCodes: [110])
            )))
        } else {
            session.handle(.disconnected)
            session.reconnectTask?.cancel()
        }
        #expect(timeline.replyCount(for: root) == 0)
    }

    private func reconnectWithReplyOutsideTheRoomPage(_ session: SessionCoordinator, _ port: FakePort) async {
        let root = roomMessage("Root", from: "bob", stanzaID: thread.threadID, at: date(0))
        var roomCopy = reply(1)
        roomCopy.source = .live
        session.route(root)
        session.route(roomCopy)
        port.threadPages[thread.threadID] = page([reply(1)], complete: true)
        await session.openThread(thread)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        let newerRoomRow = roomMessage("Recent", from: "bob", stanzaID: "recent", at: date(2), source: .archive(mamID: "recent"))
        port.historyPages = [page([newerRoomRow])]
        await session.loadLatest(roomConversation)

        var confirmed = reply(1)
        confirmed.body = "Fresh archive reply"
        port.threadPages[thread.threadID] = page([confirmed], complete: true)
        await session.reloadActiveConversation()
    }

    @Test func anUnstampedEditDuringTheFirstFetchFollowsTheArchiveSnapshot() async {
        let (session, port) = online()
        let snapshot = page([reply(1), correction(2, target: 1, body: "Archived edit")], complete: true)
        let (gate, release) = AsyncStream<Void>.makeStream()
        port.threadHistoryResponse = { _, _ in
            for await _ in gate {}
            return snapshot
        }
        let loading = Task { await session.loadThreadHistory(thread) }
        await eventually { port.threadRequests.count == 1 }
        var liveEdit = correction(3, target: 1, body: "Live edit")
        liveEdit.source = .live
        liveEdit.timestamp = nil
        session.route(liveEdit)
        release.finish()
        await loading.value

        #expect(session.threadHistory.history(for: thread)?.replies.first?.body == "Live edit")
    }

    @Test func anUnstampedReplyFollowsStampedHistoryDespiteClockSkew() throws {
        let (session, _) = online()
        let stamped = reply(1)
        var live = reply(2)
        live.source = .live
        live.timestamp = nil
        session.timelines.ingest(stamped)
        session.timelines.ingest(live, receivedAt: date(0))
        let archived = ThreadHistory.build(from: page([stamped]), thread: thread, account: me)
        let roomReplies = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)

        #expect(archived.merging(live: roomReplies).map(\.body) == ["Reply 1", "Reply 2"])
    }

    @Test func navigatingBackRestoresTheRetainedRootFromAnEvictedParent() async {
        let (session, port) = online()
        let child = ThreadKey(room: room, threadID: "reply-1")
        let grandchild = ThreadKey(room: room, threadID: "reply-2")
        var childReply = reply(2)
        childReply.thread = child.threadID
        childReply.parentThread = thread.threadID
        port.threadPages[thread.threadID] = page([reply(1)], complete: true)
        port.threadPages[child.threadID] = page([childReply])
        port.threadPages[grandchild.threadID] = page([], complete: true)

        await session.openThread(thread)
        await session.openThread(child)
        session.closeThread(thread)
        #expect(session.threadRoot(of: child.threadID, in: roomConversation)?.id == child.threadID)
        await session.openThread(grandchild)
        session.closeThread(child)
        #expect(session.threadHistory.history(for: thread) == nil)
        await session.openThread(child)
        session.closeThread(grandchild)

        #expect(session.threadRoot(of: child.threadID, in: roomConversation)?.id == child.threadID)
    }

    @Test func anArchivePageOfUnthreadedUpdatesAppliesWhenTheOlderReplyLoads() async throws {
        let (session, port) = online()
        var edit = correction(2, target: 1, body: "Edited offline")
        edit.thread = nil
        var emoji = reaction(["👍"], to: "reply-1", from: "carol", at: date(3))
        emoji.source = .archive(mamID: "archive-3")
        let updates = page([edit, emoji])
        let older = page([reply(1)], complete: true)
        port.threadHistoryResponse = { _, cursor in cursor == nil ? updates : older }

        await session.openThread(thread)
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        await session.loadOlderThreadHistory(thread)

        let replies = try #require(session.threadHistory.history(for: thread)?.replies)
        #expect(replies.map(\.body) == ["Edited offline"])
        #expect(replies.first?.reactions.map(\.emoji) == ["👍"])
    }

    @Test func anUnthreadedLiveReactionReachesTheOlderReplyWhenItLoads() async {
        let (session, port) = online()
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? self.page([self.reply(2)]) : self.page([self.reply(1)], complete: true)
        }
        await session.openThread(thread)
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        session.route(reaction(["👍"], to: "reply-1", from: "carol"))
        #expect(session.timelines.timeline(for: roomConversation).item(withID: "reply-1") == nil)

        await session.loadOlderThreadHistory(thread)

        let target = session.threadHistory.history(for: thread)?.replies.first { $0.id == "reply-1" }
        #expect(target?.reactions.map(\.emoji) == ["👍"])
    }

    @Test func aReactionToAResidentReplySurvivesIdleTimeAndAnIntermediateThreadPage() async {
        let (session, port) = online()
        var resident = reply(1)
        resident.source = .live
        session.route(resident)
        port.threadPages[thread.threadID] = page([reply(1), reply(2), reply(3)], complete: true)
        await session.openThread(thread)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        port.threadHistoryResponse = { _, cursor in
            switch cursor {
            case nil: self.page([self.reply(3)])
            case "archive-3": self.page([self.reply(2)])
            default: self.page([self.reply(1)], complete: true)
            }
        }
        await session.reloadActiveConversation()
        #expect(session.threadHistory.state(for: thread) == .ready(hasOlder: true))
        session.route(reaction(["👍"], to: "reply-1", from: "carol"))
        let timeline = session.timelines.timeline(for: roomConversation)
        #expect(timeline.item(withID: "reply-1")?.reactions.map(\.emoji) == ["👍"])

        await session.loadOlderThreadHistory(thread)
        await session.loadOlderThreadHistory(thread)

        #expect(timeline.threadItem(withID: "reply-1")?.reactions.map(\.emoji) == ["👍"])
    }

    @Test func earlierParkedModerationWinsOverAnInFlightRetraction() async {
        let (session, port) = online()
        port.threadPages[thread.threadID] = page([reply(2)])
        await session.openThread(thread)
        var moderation = WireMessage(
            type: .groupchat, from: JID(bare: room, resource: nil), to: me.fullJID,
            identity: MessageIdentity(stanzaIDs: [StanzaID(id: "moderation", by: room)]), timestamp: date(3)
        )
        moderation.moderation = .init(targetID: "reply-1", moderatedBy: nil, reason: "spam")
        session.route(moderation)

        let (gate, release) = AsyncStream<Void>.makeStream()
        port.threadHistoryResponse = { _, _ in
            for await _ in gate {}
            return self.page([self.reply(1)], complete: true)
        }
        let loading = Task { await session.loadOlderThreadHistory(thread) }
        await eventually { port.threadRequests.count == 2 }
        var retraction = roomMessage(nil, from: "bob", stanzaID: "retraction", at: date(4))
        retraction.retractsID = "reply-1"
        session.route(retraction)
        release.finish()
        await loading.value

        let target = session.threadHistory.history(for: thread)?.replies.first { $0.id == "reply-1" }
        #expect(target?.tombstone == .moderated(by: nil, reason: "spam"))
    }

    @Test func aLateRoomPageCanConfirmAReplyMissingFromTheThreadArchive() async {
        let (session, port) = online()
        let original = page([reply(1), reply(2)], complete: true)
        var resident = reply(1)
        resident.source = .live
        session.route(resident)
        port.threadPages[thread.threadID] = original
        await session.loadThreadHistory(thread)

        session.handle(.disconnected)
        session.reconnectTask?.cancel()
        session.status.connection = .online
        port.historyPages = [original]
        port.holdsHistory = true
        let roomLoad = Task { await session.loadLatest(roomConversation) }
        await eventually { !port.heldHistory.isEmpty }
        port.threadPages[thread.threadID] = page([reply(2)], complete: true)
        await session.loadThreadHistory(thread)
        let timeline = session.timelines.timeline(for: roomConversation)
        #expect(timeline.item(withID: "reply-1")?.tombstone == nil)
        #expect(timeline.threadReplies(threadID: thread.threadID).isEmpty)
        port.releaseHistory()
        await roomLoad.value

        let roomReplies = timeline.threadReplies(threadID: thread.threadID)
        #expect(session.threadHistory.history(for: thread)?.merging(live: roomReplies).map(\.body) == ["Reply 1", "Reply 2"])
    }

    @Test func pagingBackInTheSameOccupancyKeepsTheResidentEditAndReaction() async {
        let (session, port) = online()
        var resident = reply(1)
        resident.source = .live
        session.route(resident)
        var edit = correction(2, target: 1, body: "Edited before opening")
        edit.source = .live
        edit.thread = nil
        session.route(edit)
        session.route(reaction(["👍"], to: "reply-1", from: "carol"))
        port.threadPages[thread.threadID] = page([reply(1)], complete: true)
        await session.openThread(thread)

        let timeline = session.timelines.timeline(for: roomConversation)
        func displayedReply() -> TimelineItem? {
            let replies = timeline.threadReplies(threadID: thread.threadID)
            return session.threadHistory.history(for: thread)?.merging(live: replies).first { $0.id == "reply-1" }
        }
        #expect(displayedReply()?.body == "Edited before opening")
        #expect(displayedReply()?.reactions.map(\.emoji) == ["👍"])
        session.closeThread(thread)
        var latest = reply(3)
        latest.source = .live
        session.route(latest)
        port.threadHistoryResponse = { _, cursor in
            cursor == nil ? self.page([self.reply(3)]) : self.page([self.reply(1)], complete: true)
        }
        await session.openThread(thread)

        #expect(displayedReply()?.body == "Edited before opening")
        await session.loadOlderThreadHistory(thread)
        #expect(displayedReply()?.body == "Edited before opening")
        #expect(displayedReply()?.reactions.map(\.emoji) == ["👍"])
    }

    @Test(arguments: [false, true])
    func liveRetractionReachesAReplyOnAnInFlightPage(older: Bool) async {
        let (session, port) = online()
        if older {
            port.threadPages[thread.threadID] = page([reply(2)])
            await session.loadThreadHistory(thread)
        }
        let (gate, release) = AsyncStream<Void>.makeStream()
        port.threadHistoryResponse = { _, _ in
            for await _ in gate {}
            return self.page([self.reply(1)], complete: true)
        }
        let loading = Task {
            if older { await session.loadOlderThreadHistory(thread) }
            else { await session.loadThreadHistory(thread) }
        }
        await eventually { port.threadRequests.count == (older ? 2 : 1) }
        var retraction = roomMessage(nil, from: "bob", stanzaID: "retraction")
        retraction.retractsID = "reply-1"
        session.route(retraction)
        release.finish()
        await loading.value

        #expect(session.threadHistory.history(for: thread)?.replies.first?.tombstone == .retracted)
    }

    @Test func unstampedCorrectionsStayInArrivalOrderUntilTheyHaveArchiveStamps() async {
        let (session, port) = online()
        var archivedEdit = correction(2, target: 1, body: "Archived edit")
        // Model a device clock behind the server without changing the system clock.
        archivedEdit.timestamp = .distantFuture.addingTimeInterval(-10)
        let original = reply(1)
        port.threadPages[thread.threadID] = page([original, archivedEdit], complete: true)
        await session.loadThreadHistory(thread)

        for number in 3...4 {
            var liveEdit = correction(number, target: 1, body: "Live edit \(number)")
            liveEdit.source = .live
            liveEdit.timestamp = nil
            session.route(liveEdit)
        }
        #expect(session.threadHistory.history(for: thread)?.replies.first?.body == "Live edit 4")

        var newest = reply(6)
        newest.timestamp = .distantFuture
        port.threadPages[thread.threadID] = page([original, archivedEdit, newest], complete: true)
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.first?.body == "Live edit 4")

        var delayedEdit = correction(5, target: 1, body: "Later wire edit")
        delayedEdit.timestamp = .distantFuture.addingTimeInterval(-5)
        var firstEcho = correction(3, target: 1, body: "Live edit 3")
        firstEcho.timestamp = .distantFuture.addingTimeInterval(-9)
        var secondEcho = correction(4, target: 1, body: "Live edit 4")
        secondEcho.timestamp = .distantFuture.addingTimeInterval(-8)
        port.threadPages[thread.threadID] = page(
            [original, archivedEdit, firstEcho, secondEcho, delayedEdit, newest], complete: true
        )
        await session.loadThreadHistory(thread)
        #expect(session.threadHistory.history(for: thread)?.replies.first?.body == "Later wire edit")
    }

    @Test func unstampedCorrectionsStayAheadOfDelayedStampedLiveEdits() async {
        let (session, port) = online()
        session.route(roomMessage("Room message", from: "alice", stanzaID: "room-time", at: date(50)))
        var archivedEdit = correction(2, target: 1, body: "Archived edit")
        archivedEdit.timestamp = date(100)
        let snapshot = page([reply(1), archivedEdit], complete: true)
        let (gate, release) = AsyncStream<Void>.makeStream()
        port.threadHistoryResponse = { _, _ in
            for await _ in gate {}
            return snapshot
        }
        let loading = Task { await session.loadThreadHistory(thread) }
        await eventually { port.threadRequests.count == 1 }

        var liveEdit = correction(3, target: 1, body: "Live edit")
        liveEdit.source = .live
        liveEdit.timestamp = nil
        session.route(liveEdit)
        var delayedEdit = correction(4, target: 1, body: "Older edit delivered later")
        delayedEdit.source = .live
        delayedEdit.timestamp = date(103)
        session.route(delayedEdit)
        release.finish()
        await loading.value

        #expect(session.threadHistory.history(for: thread)?.replies.first?.body == "Live edit")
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

    @Test func anArchivedTombstoneWinsOverItsRoomTwinWithoutChangingItsIdentity() async throws {
        let (session, port) = online()
        var live = reply(1)
        live.source = .live
        session.route(live)

        var tombstone = reply(1)
        tombstone.body = nil
        tombstone.isRetracted = true
        port.threadPages[thread.threadID] = page([tombstone], complete: true)
        await session.loadThreadHistory(thread)

        let roomReplies = session.timelines.timeline(for: roomConversation).threadReplies(threadID: thread.threadID)
        let merged = try #require(session.threadHistory.history(for: thread)?.merging(live: roomReplies).first)
        #expect(merged.tombstone == .retracted)
        #expect(merged.presentationID == roomReplies.first?.presentationID)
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

/// Which tracked reads were invalidated. Written from an observation callback.
private final class Invalidations: @unchecked Sendable {
    private let lock = NSLock()
    private var recorded: Set<String> = []

    var names: Set<String> { lock.withLock { recorded } }

    func record(_ name: String) { lock.withLock { _ = recorded.insert(name) } }
}
