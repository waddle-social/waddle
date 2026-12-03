import Foundation
import Observation
import Testing
@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
@Suite("Timeline batch ingest")
struct TimelineBatchIngestTests {
    private let receivedAt = date(1_000)

    private func store() -> TimelineStore {
        let store = TimelineStore()
        store.account = me
        return store
    }

    /// What a row renders; `presentationID` is a fresh UUID per row, so
    /// two stores never agree on it.
    private struct Rendered: Equatable {
        let id: String
        let body: String
        let timestamp: Date?
        let reactions: [ReactionGroup]
        let tombstone: Tombstone?
        let isEdited: Bool
    }

    private func rendered(_ store: TimelineStore, _ conversation: ConversationID) -> [Rendered] {
        store.timeline(for: conversation).items.map {
            Rendered(id: $0.id, body: $0.body, timestamp: $0.timestamp, reactions: $0.reactions,
                     tombstone: $0.tombstone, isEdited: $0.isEdited)
        }
    }

    /// A newest-first archive page, as paging back delivers it, with a
    /// duplicate, a reaction ahead of its target, an edit, a retraction,
    /// an archived tombstone and a 1:1 row.
    private func mixedPage() -> [WireMessage] {
        var correction = roomMessage("fixed", from: "bob", stanzaID: "s6", at: date(6), source: .archive(mamID: "s6"))
        correction.replacesID = "o2"
        var retraction = roomMessage(nil, from: "carol", stanzaID: "s7", at: date(7), source: .archive(mamID: "s7"))
        retraction.retractsID = "s3"
        var tombstone = roomMessage(nil, from: "dave", stanzaID: "s4", at: date(4), source: .archive(mamID: "s4"))
        tombstone.isRetracted = true
        let bobJID = bob.with(resource: "laptop")!
        let meJID = jid("alice@waddle.test/phone")
        return [
            reaction(["👍"], to: "s1", from: "carol", at: date(8)),
            retraction,
            correction,
            roomMessage("typo", from: "bob", stanzaID: "s2", originID: "o2", at: date(2), source: .archive(mamID: "s2")),
            tombstone,
            roomMessage("gone", from: "carol", stanzaID: "s3", at: date(3), source: .archive(mamID: "s3")),
            roomMessage("first", from: "bob", stanzaID: "s1", at: date(1), source: .archive(mamID: "s1")),
            roomMessage("first", from: "bob", stanzaID: "s1", at: date(1), source: .archive(mamID: "s1")),
            directMessage("hi", from: bobJID, to: meJID, id: "d1", archiveID: "a1", at: date(5), source: .archive(mamID: "a1")),
        ]
    }

    @Test func aPageRendersTheSameAsItsMessagesOneByOne() {
        let page = mixedPage()
        let single = store()
        let singleResults = page.map { single.ingest($0, receivedAt: receivedAt) }
        let batched = store()
        let batchedResults = batched.ingest(contentsOf: page, receivedAt: receivedAt)

        #expect(rendered(batched, roomConversation).map(\.body) == ["first", "fixed", "gone", ""])
        #expect(rendered(batched, roomConversation) == rendered(single, roomConversation))
        #expect(rendered(batched, bobConversation) == rendered(single, bobConversation))
        #expect(batchedResults.map(Outcome.init) == singleResults.map(Outcome.init))
    }

    /// An older page lands on a timeline that already has newer rows. A
    /// row the page matches must be the one the one-by-one order would
    /// match, even when two loaded rows claim the same id.
    @Test func anOlderPageMergesIntoLoadedRowsAsOneByOne() {
        let bobJID = bob.with(resource: "laptop")!
        let meJID = jid("alice@waddle.test/phone")
        // Loaded, live and timestampless: answers to stanza-id s2 and origin-id o.
        let loaded = directMessage("live", from: bobJID, to: meJID, id: "o", archiveID: "s2")
        // An older archived row that only reuses `@id` o.
        var reused = directMessage("older", from: bobJID, to: meJID, id: "o", at: date(1), source: .archive(mamID: "m1"))
        reused.identity.originID = nil
        // A copy naming origin-id o: one by one, it meets the older row first.
        let copy = directMessage("copy", from: bobJID, to: meJID, id: "o", at: date(3), source: .archive(mamID: "m3"))

        let single = store()
        single.ingest(loaded, receivedAt: receivedAt)
        for message in [reused, copy] { single.ingest(message, receivedAt: receivedAt) }
        let batched = store()
        batched.ingest(loaded, receivedAt: receivedAt)
        batched.ingest(contentsOf: [reused, copy], receivedAt: receivedAt)

        #expect(rendered(single, bobConversation).map(\.timestamp) == [date(1), nil])
        #expect(rendered(batched, bobConversation) == rendered(single, bobConversation))
    }

    /// A live row has the same retention and cursor effects in a batch as on its own.
    @Test(arguments: [true, false])
    func aLiveRowInABatchObeysRetentionAsOnItsOwn(retained: Bool) {
        func trimmingStore() -> (TimelineStore, () -> [String?]) {
            let store = TimelineStore(maxItemsPerConversation: 3)
            store.account = me
            store.isRetained = { $0 == roomConversation && retained }
            var cursors: [String?] = []
            store.onArchiveTrimmed = { _, cursor in cursors.append(cursor) }
            return (store, { cursors })
        }
        let page = [
            roomMessage("live", from: "bob", stanzaID: "s9"),
            roomMessage("a4", from: "bob", stanzaID: "s4", at: date(4), source: .archive(mamID: "s4")),
            roomMessage("a3", from: "bob", stanzaID: "s3", at: date(3), source: .archive(mamID: "s3")),
            roomMessage("a2", from: "bob", stanzaID: "s2", at: date(2), source: .archive(mamID: "s2")),
            roomMessage("a1", from: "bob", stanzaID: "s1", at: date(1), source: .archive(mamID: "s1")),
            roomMessage("live 2", from: "bob", stanzaID: "s10"),
        ]
        let (single, singleCursors) = trimmingStore()
        for message in page { single.ingest(message, receivedAt: receivedAt) }
        let (batched, batchedCursors) = trimmingStore()
        batched.ingest(contentsOf: page, receivedAt: receivedAt)

        let expected = retained ? ["a1", "a2", "a3", "a4", "live", "live 2"] : ["a4", "live", "live 2"]
        #expect(rendered(single, roomConversation).map(\.body) == expected)
        #expect(rendered(batched, roomConversation) == rendered(single, roomConversation))
        #expect(batchedCursors() == singleCursors())
        #expect(singleCursors() == (retained ? [] : ["s4"]))
    }

    @Test func aPageChangesTheRenderedRowsOnce() {
        let page = (1...50).reversed().map { seq in
            roomMessage("m\(seq)", from: "bob", stanzaID: "s\(seq)", at: date(TimeInterval(seq)), source: .archive(mamID: "s\(seq)"))
        }
        let single = store()
        let singleChanges = changes(of: single.timeline(for: roomConversation)) {
            for message in page { single.ingest(message, receivedAt: receivedAt) }
        }
        let batched = store()
        let batchedChanges = changes(of: batched.timeline(for: roomConversation)) {
            batched.ingest(contentsOf: page, receivedAt: receivedAt)
        }
        #expect(singleChanges == 50)
        #expect(batchedChanges == 1)
        #expect(batched.timeline(for: roomConversation).items.count == 50)
    }

    @Test(arguments: [UInt64(7), 29, 101], [roomConversation, bobConversation])
    func generatedPagesMatchSingleIngest(seed: UInt64, conversation: ConversationID) async {
        var random = PageRandom(seed: seed)
        let stream = generatedStream(for: conversation, random: &random)
        let batched = store()
        let single = store()
        var duplicates: [DuplicateKind: Int] = [:]
        var offset = 0
        while offset < stream.count {
            let end = min(offset + 1 + random.next(29), stream.count)
            let page = stream[offset..<end]
            let messages = page.map(\.message)
            let expected = messages.map { single.ingest($0, receivedAt: receivedAt) }
            let actual = batched.ingest(contentsOf: messages, receivedAt: receivedAt)
            #expect(actual.map(normalized) == expected.map(normalized), "Page starting at \(offset)")
            for (sample, result) in zip(page, actual) {
                switch (sample.expected, result) {
                case let (.some(kind), .duplicate):
                    duplicates[kind, default: 0] += 1
                case (.none, .inserted), (.none, .mutation):
                    break
                default:
                    Issue.record("Unexpected outcome for \(sample.message.identity) in page at \(offset)")
                }
            }
            let batchRows = batched.timeline(for: conversation).items.map { $0.presented(as: $0.id) }
            let singleRows = single.timeline(for: conversation).items.map { $0.presented(as: $0.id) }
            #expect(batchRows == singleRows, "Page starting at \(offset)")
            offset = end
            // Tests that wait on real timers share this actor; a long
            // uninterrupted run here makes them miss their deadlines.
            await Task.yield()
        }
        if conversation.isRoom {
            for kind in [DuplicateKind.roomStanza, .roomArchive, .roomAlias] {
                #expect(duplicates[kind, default: 0] > 0, "Missing \(kind) duplicate")
            }
        } else {
            #expect(duplicates[.directWire, default: 0] > 0)
            #expect(duplicates[.directRowID, default: 0] > 0)
        }
        let rows = batched.timeline(for: conversation).items
        #expect(rows.contains { $0.isEdited })
        #expect(rows.contains { $0.tombstone != nil })
        #expect(rows.contains { !$0.reactions.isEmpty })
    }

    @Test func backwardsPagesKeepServerOrderAtEqualTimestamps() {
        let messages = (0..<90).map {
            roomMessage("row \($0)", from: "bob", stanzaID: "s\($0)", at: date(1), source: .archive(mamID: "m\($0)"))
        }
        let batched = store()
        batched.prependArchive(contentsOf: Array(messages[60...]))
        batched.prependArchive(contentsOf: Array(messages[37...60]))
        batched.prependArchive(contentsOf: Array(messages[14...38]))
        batched.prependArchive(contentsOf: Array(messages[0...14]))

        let single = store()
        for message in messages { single.ingest(message, receivedAt: receivedAt) }
        #expect(rendered(batched, roomConversation) == rendered(single, roomConversation))
        #expect(batched.timeline(for: roomConversation).items.map(\.body) == messages.map { $0.body! })
    }

    @Test func anUnorderedTimestampKeepsTheLastMatchingInsertPosition() {
        let timestamps: [TimeInterval] = [2, 3, .nan, 4, 5, 6, 1]
        let messages = timestamps.enumerated().map { offset, timestamp in
            let id = "s\(offset)"
            return roomMessage(id, from: "bob", stanzaID: id, at: date(timestamp), source: .archive(mamID: id))
        }
        let batched = store()
        batched.ingest(contentsOf: messages, receivedAt: receivedAt)
        let single = store()
        for message in messages { single.ingest(message, receivedAt: receivedAt) }
        let expected = ["s0", "s1", "s2", "s6", "s3", "s4", "s5"]
        #expect(single.timeline(for: roomConversation).items.map(\.id) == expected)
        #expect(batched.timeline(for: roomConversation).items.map(\.id) == expected)
    }

    private enum DuplicateKind: Hashable {
        case replay, roomStanza, roomArchive, roomAlias, directRowID, directWire
    }

    private struct Sample {
        let message: WireMessage
        let expected: DuplicateKind?

        init(_ message: WireMessage, duplicate: DuplicateKind? = nil) {
            self.message = message
            expected = duplicate
        }
    }

    private struct PageRandom {
        var seed: UInt64

        mutating func next(_ upperBound: Int) -> Int {
            seed = seed &* 6_364_136_223_846_793_005 &+ 1
            return Int((seed >> 32) % UInt64(upperBound))
        }
    }

    private func normalized(_ result: TimelineIngestResult) -> TimelineIngestResult {
        if case let .inserted(item) = result { return .inserted(item.presented(as: item.id)) }
        return result
    }

    private func generatedStream(for conversation: ConversationID, random: inout PageRandom) -> [Sample] {
        let isRoom = conversation.isRoom
        let bobPhone = bob.with(resource: "phone")!
        let bobLaptop = bob.with(resource: "laptop")!
        let alice = me.jid.with(resource: "phone")!
        var stream: [Sample] = []
        var replayable: [WireMessage] = []

        for sequence in 0..<120 {
            let id = "row-\(sequence)"
            let timestamp = date(TimeInterval(random.next(32)))
            var original = isRoom
                ? roomMessage(id, from: "bob", stanzaID: "stanza-\(id)", originID: id)
                : directMessage(id, from: bobPhone, to: alice, id: id, archiveID: "stanza-\(id)")
            var archive = original
            archive.source = .archive(mamID: "mam-\(id)")
            archive.timestamp = timestamp
            let scenario = sequence < 9 ? sequence : random.next(9)
            switch scenario {
            case 0:
                stream += [Sample(original), Sample(archive, duplicate: .replay)]
                var uidOnly = archive
                uidOnly.identity = MessageIdentity()
                if isRoom { stream.append(Sample(uidOnly, duplicate: .roomArchive)) }
                replayable.append(original)
            case 1:
                if isRoom {
                    archive.identity.originID = nil
                    archive.identity.messageID = nil
                    var copy = archive
                    copy.source = .archive(mamID: "other-mam-\(id)")
                    copy.from = room.with(resource: "old-nick")
                    original.identity = archive.identity
                    stream += [Sample(archive), Sample(copy, duplicate: .roomStanza), Sample(original, duplicate: .replay)]
                } else {
                    original.from = bobLaptop
                    original.identity.stanzaID = StanzaID(id: "new-stanza-\(id)", by: me.jid)
                    var retainedID = archive
                    retainedID.identity = MessageIdentity(messageID: "stanza-\(id)")
                    // The replacement's new stanza ID can match an origin ID.
                    var intersection = archive
                    intersection.identity = MessageIdentity(
                        originID: "new-stanza-\(id)", stanzaID: StanzaID(id: "other-stanza-\(id)", by: me.jid)
                    )
                    stream += [
                        Sample(archive), Sample(original, duplicate: .directWire),
                        Sample(retainedID, duplicate: .directRowID), Sample(intersection, duplicate: .directWire),
                    ]
                }
            case 2:
                archive.identity = MessageIdentity()
                var copy = archive
                copy.body = "refetch"
                stream += [Sample(archive), Sample(copy, duplicate: isRoom ? .roomArchive : .directRowID)]
                replayable.append(archive)
            case 3, 4:
                archive.identity = scenario == 3 ? MessageIdentity(originID: id) : MessageIdentity(messageID: id)
                archive.authorRealJID = isRoom ? bob : nil
                var sameAuthor = archive
                sameAuthor.source = .live
                sameAuthor.from = isRoom ? room.with(resource: "bob-renamed") : bobLaptop
                var differentAuthor = archive
                differentAuthor.source = .archive(mamID: "different-\(id)")
                differentAuthor.authorRealJID = isRoom ? me.jid : nil
                differentAuthor.from = isRoom ? room.with(resource: "bob") : alice
                if !isRoom { differentAuthor.to = bobPhone }
                let directKind: DuplicateKind = scenario == 3 ? .directWire : .directRowID
                let kind: DuplicateKind = isRoom ? .roomAlias : directKind
                stream += [Sample(archive), Sample(sameAuthor, duplicate: kind), Sample(differentAuthor)]
                if isRoom {
                    var uidOnly = archive
                    uidOnly.identity = MessageIdentity()
                    uidOnly.authorRealJID = nil
                    stream.append(Sample(uidOnly, duplicate: .roomArchive))
                }
            case 5...7:
                var mutation = archive
                mutation.identity = MessageIdentity()
                mutation.source = .archive(mamID: "mutation-\(id)")
                mutation.body = nil
                let target = "stanza-\(id)"
                switch scenario {
                case 5:
                    mutation.body = "edited \(id)"
                    mutation.replacesID = id
                case 6:
                    mutation.retractsID = target
                default:
                    mutation.reaction = WireMessage.Reaction(targetID: target, emojis: ["👍"])
                }
                stream += [Sample(mutation), Sample(archive)]
                mutation.timestamp = timestamp.addingTimeInterval(1)
                stream.append(Sample(mutation))
            default:
                stream += [Sample(archive), Sample(archive, duplicate: .replay)]
                replayable.append(archive)
            }
            if !replayable.isEmpty, sequence % 3 == 0 {
                stream.append(Sample(replayable[random.next(replayable.count)], duplicate: .replay))
            }
        }
        return stream
    }

    @Test func theRevisionObservesPublishedChangesAndStaysStableForEqualRows() {
        let store = store()
        let timeline = store.timeline(for: roomConversation)
        let revision = timeline.revision
        let changes = ChangeCounter(timeline, read: { _ = $0.revision })
        let message = roomMessage("Original", from: "bob", stanzaID: "original", originID: "edit-target", at: date(1))
        store.ingest(message, receivedAt: receivedAt)
        #expect(timeline.revision == revision + 1)
        #expect(changes.count == 1)

        store.ingest(message, receivedAt: receivedAt)
        #expect(timeline.revision == revision + 1)
        #expect(changes.count == 1)

        var edit = roomMessage("Edited", from: "bob", stanzaID: "edit", at: date(2))
        edit.replacesID = "edit-target"
        store.ingest(edit, receivedAt: receivedAt)
        #expect(timeline.items.map(\.body) == ["Edited"])
        #expect(timeline.revision == revision + 2)
        #expect(changes.count == 2)

        store.clear()
        store.clear()
        #expect(timeline.items.isEmpty)
        #expect(timeline.revision == revision + 3)
        #expect(changes.count == 3)
    }

    /// How many times `work` changes the timeline's rows, as a view
    /// observing them sees it: re-tracked after each change.
    private func changes(of timeline: ConversationTimeline, during work: () -> Void) -> Int {
        let counter = ChangeCounter(timeline)
        work()
        return counter.count
    }

    @MainActor
    private final class ChangeCounter {
        private let timeline: ConversationTimeline
        private let read: (ConversationTimeline) -> Void
        private(set) var count = 0

        init(_ timeline: ConversationTimeline, read: @escaping (ConversationTimeline) -> Void = { _ = $0.items }) {
            self.timeline = timeline
            self.read = read
            track()
        }

        private func track() {
            withObservationTracking { read(timeline) } onChange: { [self] in
                MainActor.assumeIsolated {
                    count += 1
                    track()
                }
            }
        }
    }

    /// The result kind, and for an insert the row id; the inserted row
    /// itself carries a fresh `presentationID`.
    private enum Outcome: Equatable {
        case inserted(String), duplicate, mutation, ignored

        init(_ result: TimelineIngestResult) {
            switch result {
            case let .inserted(item): self = .inserted(item.id)
            case .duplicate: self = .duplicate
            case .mutation: self = .mutation
            case .ignored: self = .ignored
            }
        }
    }
}
