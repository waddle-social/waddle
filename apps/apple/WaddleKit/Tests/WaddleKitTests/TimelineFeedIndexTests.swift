import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Timeline feed index")
struct TimelineFeedIndexTests {
    private func makeStore() -> TimelineStore {
        let store = TimelineStore()
        store.account = me
        return store
    }

    private func expectMatchingFeed(_ timeline: ConversationTimeline) {
        let visible = timeline.items.filter(\.isFeedVisible)
        let index = timeline.feedIndex
        #expect(timeline.hasFeedItems == !visible.isEmpty)
        #expect(index.isEmpty == visible.isEmpty)
        #expect(index.count == visible.count)
        #expect(index.ids == visible.map(\.presentationID))
        #expect(timeline.feedItems == visible)
        #expect(timeline.feedItems(in: visible.indices) == visible)
        #expect(timeline.feedItems(in: 0..<0).isEmpty)
        #expect(index.position(of: "missing") == nil)
        for (position, item) in visible.enumerated() {
            #expect(index.position(of: item.presentationID) == position)
            #expect(index.id(at: position) == item.presentationID)
            #expect(timeline.feedItem(at: position) == item)
        }
    }

    @Test func indexesFeedRowsInChronologicalOrderAcrossPublications() throws {
        let store = makeStore()
        let timeline = store.timeline(for: roomConversation)
        expectMatchingFeed(timeline)
        var reply = roomMessage("reply", from: "bob", stanzaID: "s2", at: date(2), source: .archive(mamID: "s2"))
        reply.thread = "s1"
        store.ingest(contentsOf: [
            roomMessage("newest", from: "bob", stanzaID: "s3", at: date(3), source: .archive(mamID: "s3")),
            reply,
            roomMessage("root", from: "bob", stanzaID: "s1", at: date(1), source: .archive(mamID: "s1")),
        ])

        let hidden = try #require(timeline.item(withID: "s2"))
        #expect(timeline.feedIndex.position(of: hidden.presentationID) == nil)
        #expect(timeline.feedItems.map(\.id) == ["s1", "s3"])
        expectMatchingFeed(timeline)

        let revision = timeline.revision
        store.ingest(roomMessage("live", from: "carol", stanzaID: "s4"))
        #expect(timeline.revision == revision + 1)
        #expect(timeline.feedItems(in: 1..<3).map(\.id) == ["s3", "s4"])
        expectMatchingFeed(timeline)
    }

    @Test func aReactionAndAnEditKeepTheIndexAndUpdateTheRows() {
        let store = makeStore()
        store.ingest(roomMessage("typo", from: "bob", stanzaID: "s1", originID: "o1"))
        let timeline = store.timeline(for: roomConversation)
        let index = timeline.feedIndex
        let revision = timeline.revision

        store.ingest(reaction(["👍"], to: "s1", from: "carol"))
        #expect(timeline.revision == revision + 1)
        #expect(timeline.feedIndex == index)
        #expect(timeline.feedItems.first?.reactions.map(\.emoji) == ["👍"])
        expectMatchingFeed(timeline)

        var edit = roomMessage("fixed", from: "bob", stanzaID: "s2")
        edit.replacesID = "o1"
        store.ingest(edit)
        #expect(timeline.revision == revision + 2)
        #expect(timeline.feedIndex == index)
        #expect(timeline.feedItems.first?.body == "fixed")
        expectMatchingFeed(timeline)
    }

    @Test func changingAnExistingRowsVisibilityRequiresAFullPublication() throws {
        let store = makeStore()
        var copy = roomMessage("room copy", from: "bob", stanzaID: "s2", at: date(2), source: .archive(mamID: "s2"))
        store.ingest(copy)
        let timeline = store.timeline(for: roomConversation)
        let row = try #require(timeline.items.first)
        let revision = timeline.revision
        copy.thread = "s1"
        copy.source = .live
        var changed = row
        changed.message = copy

        #expect(!timeline.publishAlone(changed, at: 0))
        #expect(timeline.revision == revision)
        #expect(timeline.feedIndex.ids == [row.presentationID])

        store.ingest(copy)
        #expect(timeline.revision == revision + 1)
        #expect(timeline.items.map(\.presentationID) == [row.presentationID])
        #expect(!timeline.hasFeedItems)
        expectMatchingFeed(timeline)
    }
}
