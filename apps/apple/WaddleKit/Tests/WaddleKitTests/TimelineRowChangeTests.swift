import Foundation
import Observation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

/// A reaction, an edit or a deletion changes one loaded row. The store may
/// publish that row alone, so what the timeline answers afterwards is held
/// against a store that was given the same messages as one page, which
/// publishes everything (#3084).
@MainActor
@Suite("Timeline row changes")
struct TimelineRowChangeTests {
    private let receivedAt = date(1_000)

    private func store() -> TimelineStore {
        let store = TimelineStore()
        store.account = me
        return store
    }

    /// What a row shows and how it is found; `presentationID` differs between stores.
    private struct Row: Equatable {
        let id: String
        let body: String
        let reactions: [ReactionGroup]
        let tombstone: Tombstone?
        let isEdited: Bool
        let thread: String?
    }

    private func row(_ item: TimelineItem) -> Row {
        Row(id: item.id, body: item.body, reactions: item.reactions, tombstone: item.tombstone,
            isEdited: item.isEdited, thread: item.containingThreadID)
    }

    /// Everything a view asks a timeline, for the ids the messages use.
    private struct Answers: Equatable {
        var rows: [Row]
        var byID: [String: Row?] = [:]
        var replies: [String: [Row]] = [:]
        var replyCounts: [String: Int] = [:]
        var parents: [String: String?] = [:]
        var lastContent: String?
    }

    private func answers(_ store: TimelineStore, _ conversation: ConversationID, ids: [String]) -> Answers {
        let timeline = store.timeline(for: conversation)
        var answers = Answers(rows: timeline.items.map(row))
        for id in ids {
            answers.byID[id] = timeline.item(withID: id).map(row)
            answers.replies[id] = timeline.threadReplies(threadID: id).map(row)
            answers.replyCounts[id] = timeline.item(withID: id).map(timeline.replyCount(for:))
            answers.parents[id] = timeline.parentThread(of: id)
        }
        answers.lastContent = timeline.lastContentItem?.id
        return answers
    }

    /// A room with a thread and a sub-thread under one of its replies.
    private func roomHistory() -> [WireMessage] {
        var reply = roomMessage("in the thread", from: "carol", stanzaID: "s3", originID: "o3", at: date(3))
        reply.thread = "s1"
        var deeper = roomMessage("under the reply", from: "bob", stanzaID: "s4", at: date(4))
        deeper.thread = "s3"
        return [
            roomMessage("root", from: "bob", stanzaID: "s1", originID: "o1", at: date(1)),
            roomMessage("plain", from: "carol", stanzaID: "s2", originID: "o2", at: date(2)),
            reply,
            deeper,
            roomMessage("newest", from: "dave", stanzaID: "s5", at: date(5)),
        ]
    }

    /// One change to one row each: reactions on a feed row and on a thread
    /// reply, a second reaction from the same person, edits of a feed row
    /// and of the thread reply, and deletions of the newest row and of the
    /// thread's root.
    private func roomChanges() -> [WireMessage] {
        var edit = roomMessage("plain, fixed", from: "carol", stanzaID: "c1", at: date(11))
        edit.replacesID = "o2"
        var replyEdit = roomMessage("in the thread, fixed", from: "carol", stanzaID: "c2", at: date(12))
        replyEdit.replacesID = "o3"
        replyEdit.thread = "s1"
        var deletion = roomMessage(nil, from: "dave", stanzaID: "c3", at: date(13))
        deletion.retractsID = "s5"
        var rootDeletion = roomMessage(nil, from: "bob", stanzaID: "c4", at: date(14))
        rootDeletion.retractsID = "s1"
        return [
            reaction(["👍"], to: "s2", from: "bob", at: date(6)),
            reaction(["🎉"], to: "s3", from: "dave", at: date(7)),
            reaction(["👍", "👀"], to: "s2", from: "bob", at: date(8)),
            edit,
            replyEdit,
            deletion,
            rootDeletion,
        ]
    }

    private let roomIDs = ["s1", "s2", "s3", "s4", "s5", "o1", "o2", "o3", "c1", "c4", "nowhere"]

    @Test func eachChangeLeavesTheRoomAsAFullLoadHasIt() {
        let live = store()
        live.ingest(contentsOf: roomHistory(), receivedAt: receivedAt)
        var applied = roomHistory()
        for change in roomChanges() {
            live.ingest(change, receivedAt: receivedAt)
            applied.append(change)
            let loaded = store()
            loaded.ingest(contentsOf: applied, receivedAt: receivedAt)
            #expect(answers(live, roomConversation, ids: roomIDs) == answers(loaded, roomConversation, ids: roomIDs))
        }
        let rows = live.timeline(for: roomConversation).items
        #expect(rows.map(\.body) == ["root", "plain, fixed", "in the thread, fixed", "under the reply", "newest"])
        #expect(rows.map { $0.tombstone != nil } == [true, false, false, false, true])
        #expect(rows[1].reactions.map(\.emoji) == ["👍", "👀"])
    }

    /// In a conversation of two a row is found by any of its ids.
    @Test func eachChangeLeavesAConversationOfTwoAsAFullLoadHasIt() {
        let theirs = bob.with(resource: "laptop")!
        let ours = jid("alice@waddle.test/phone")
        let history = [
            directMessage("hi", from: theirs, to: ours, id: "d1", archiveID: "a1", at: date(1)),
            directMessage("hello", from: ours, to: theirs, id: "d2", archiveID: "a2", at: date(2)),
        ]
        var liked = directMessage(nil, from: ours, to: theirs, id: "d3", at: date(3))
        liked.reaction = WireMessage.Reaction(targetID: "a1", emojis: ["👍"])
        var edit = directMessage("hello there", from: ours, to: theirs, id: "d4", at: date(4))
        edit.replacesID = "d2"
        let ids = ["d1", "d2", "a1", "a2", "d3", "d4"]

        let live = store()
        live.ingest(contentsOf: history, receivedAt: receivedAt)
        var applied = history
        for change in [liked, edit] {
            live.ingest(change, receivedAt: receivedAt)
            applied.append(change)
            let loaded = store()
            loaded.ingest(contentsOf: applied, receivedAt: receivedAt)
            #expect(answers(live, bobConversation, ids: ids) == answers(loaded, bobConversation, ids: ids))
        }
        let rows = live.timeline(for: bobConversation).items
        #expect(rows.map(\.body) == ["hi", "hello there"])
        #expect(rows[0].reactions.map(\.emoji) == ["👍"])
    }

    /// Counts what someone reading the rows is told.
    @MainActor
    private final class ChangeCounter {
        private let timeline: ConversationTimeline
        private(set) var count = 0

        init(_ timeline: ConversationTimeline) {
            self.timeline = timeline
            track()
        }

        private func track() {
            withObservationTracking { _ = timeline.items } onChange: { [self] in
                MainActor.assumeIsolated {
                    count += 1
                    track()
                }
            }
        }
    }

    /// A view that follows the rows hears of each change once, and of a
    /// change that changes nothing not at all.
    @Test func eachChangeIsPublishedOnce() {
        let store = store()
        store.ingest(contentsOf: roomHistory(), receivedAt: receivedAt)
        let timeline = store.timeline(for: roomConversation)
        var revision = timeline.revision
        for change in roomChanges() {
            let heard = ChangeCounter(timeline)
            store.ingest(change, receivedAt: receivedAt)
            revision += 1
            #expect(timeline.revision == revision)
            #expect(heard.count == 1)
        }
        let heard = ChangeCounter(timeline)
        store.ingest(reaction(["👍", "👀"], to: "s2", from: "bob", at: date(8)), receivedAt: receivedAt)
        #expect(timeline.revision == revision)
        #expect(heard.count == 0)
    }
}
