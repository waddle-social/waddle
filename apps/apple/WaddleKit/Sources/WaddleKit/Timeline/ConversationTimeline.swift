import Foundation
import Observation

/// The observable, ordered rows of one conversation. Written only by
/// `TimelineStore`; views can observe the rows through `revision`.
@MainActor
@Observable
public final class ConversationTimeline {
    public let conversation: ConversationID
    private struct PublishedItems {
        private(set) var items: [TimelineItem]
        private(set) var revision: UInt64
        let feedIndex: TimelineFeedIndex

        init(items: [TimelineItem], revision: UInt64) {
            self.items = items
            self.revision = revision
            feedIndex = TimelineFeedIndex(items: items)
        }

        /// One change, so that whoever follows the rows is told once.
        mutating func replace(at index: Int, with item: TimelineItem) {
            items[index] = item
            revision += 1
        }
    }

    private var published = PublishedItems(items: [], revision: 0)

    public var items: [TimelineItem] { published.items }

    /// Tracks the same publication as `items` without reading the array.
    public var revision: UInt64 { published.revision }

    /// Archive copies can change thread summaries without changing `items`.
    public private(set) var archivedRepliesRevision: UInt64 = 0

    @ObservationIgnored private var indexByAnyID: [String: Int] = [:]
    @ObservationIgnored private var archiveCopies: [Int: TimelineItem] = [:]
    @ObservationIgnored private var repliesByThread: [String: [Int]] = [:]
    /// XEP-0201 sub-threads by the thread their root is a reply in.
    @ObservationIgnored private var childThreads: [String: [String]] = [:]
    /// Some row is a room copy of a thread reply that the thread's archive
    /// may stand in for. Which copy stands in is worked out across rows.
    @ObservationIgnored private var hasSuppressedRows = false

    init(conversation: ConversationID) {
        self.conversation = conversation
    }

    public var feedIndex: TimelineFeedIndex { published.feedIndex }
    public var hasFeedItems: Bool { !feedIndex.isEmpty }

    /// Rows rendered in the main feed (thread replies excluded).
    public var feedItems: [TimelineItem] {
        feedItems(in: 0..<feedIndex.count)
    }

    public func feedItem(at position: Int) -> TimelineItem {
        published.items[feedIndex.itemIndices[position]]
    }

    public func feedItems(in range: Range<Int>) -> [TimelineItem] {
        let rows = published.items
        return feedIndex.itemIndices[range].map { rows[$0] }
    }

    /// Resolves a row by any of its wire ids. Ambiguous aliases (two rows
    /// claiming the same non-primary id) resolve to nothing.
    public func item(withID id: String) -> TimelineItem? {
        indexByAnyID[id].map { items[$0] }
    }

    /// Resolves a thread row using the current archive in place of an
    /// unverified room copy. A suppressed copy cannot supply membership
    /// or content by itself.
    func threadItem(withID id: String) -> TimelineItem? {
        observeArchivedReplies()
        return indexByAnyID[id].flatMap { threadItem(at: $0) }
    }

    /// A thread query's answer can change when only the archive copies do,
    /// which publishes no new rows. Reading the revision here makes every
    /// such query observe that change, whatever else its caller reads.
    private func observeArchivedReplies() {
        _ = archivedRepliesRevision
    }

    private func threadItem(at index: Int) -> TimelineItem? {
        let item = items[index]
        switch item.threadCopySuppression {
        case nil: return item
        case .unverified: return archiveCopies[index]
        case .roomOriginalConfirmed: return archiveCopies[index] ?? item
        }
    }

    /// Resolves a local row key independently of its potentially colliding
    /// sender-chosen wire ids.
    public func item(withPresentationID id: String) -> TimelineItem? {
        items.first { $0.presentationID == id }
    }

    /// Replies inside the thread rooted at `threadID`, oldest first.
    public func threadReplies(threadID: String) -> [TimelineItem] {
        observeArchivedReplies()
        return (repliesByThread[threadID] ?? []).compactMap { threadItem(at: $0) }
    }

    /// Every message in the thread rooted at `item` and in the sub-threads
    /// under it, each once, oldest first.
    public func threadDescendants(of item: TimelineItem) -> [TimelineItem] {
        observeArchivedReplies()
        guard !repliesByThread.isEmpty, hasThread(for: item) else { return [] }
        var ids = item.targetableIDs
        ids.insert(item.id)
        var pending = Array(ids)
        var seen = Set<String>()
        var indices = Set<Int>()
        while let thread = pending.popLast() {
            guard seen.insert(thread).inserted else { continue }
            indices.formUnion(repliesByThread[thread] ?? [])
            pending.append(contentsOf: childThreads[thread] ?? [])
        }
        return indices.sorted().compactMap { threadItem(at: $0) }
    }

    /// Most rows have no thread. Check their ids before collecting aliases or descendants.
    private func hasThread(for item: TimelineItem) -> Bool {
        func hasThread(_ id: String) -> Bool {
            repliesByThread[id] != nil || childThreads[id] != nil
        }
        if hasThread(item.id) { return true }
        if item.conversation.isRoom {
            return item.roomStanzaID.map(hasThread) == true
        }
        let identity = item.identity
        return identity.messageID.map(hasThread) == true
            || identity.originID.map(hasThread) == true
            || identity.stanzaID.map { hasThread($0.id) } == true
            || identity.stanzaIDs.contains { hasThread($0.id) }
    }

    /// Number of messages under `item`, its sub-threads' included.
    public func replyCount(for item: TimelineItem) -> Int {
        threadDescendants(of: item).count
    }

    /// Reply count, participants and newest reply of the thread rooted at
    /// `item` and its sub-threads. Nil when it has no loaded replies.
    public func threadSummary(for item: TimelineItem) -> ThreadSummary? {
        ThreadSummary.of(replies: threadDescendants(of: item))
    }

    /// The thread a sub-thread hangs off: the thread its root is a reply
    /// in, whether or not the sub-thread has messages yet. Nil for a
    /// top-level thread, a thread whose root is not loaded, and a thread
    /// whose parents loop back to it.
    public func parentThread(of threadID: String) -> String? {
        func link(_ thread: String) -> String? {
            guard let root = threadItem(withID: thread), root.targetableIDs.contains(thread) else { return nil }
            return root.containingThreadID
        }
        guard let parent = link(threadID) else { return nil }
        var seen: Set<String> = [threadID]
        var cursor: String? = parent
        while let ancestor = cursor, seen.insert(ancestor).inserted {
            cursor = link(ancestor)
        }
        return cursor == threadID ? nil : parent
    }

    /// Newest content row, used for previews and recency.
    public var lastContentItem: TimelineItem? {
        items.last(where: { $0.isFeedVisible && $0.tombstone == nil })
    }

    /// Publishes a change to the row at `index` alone, when it can: a
    /// reaction, an edit, a deletion. No other row is compared and no
    /// index is rebuilt. False, with nothing published, when the change
    /// could reach beyond the row and everything has to be published: the
    /// row is not the one at `index`, its IDs, thread or feed visibility
    /// changed, or archive copies are in play.
    func publishAlone(_ item: TimelineItem, at index: Int) -> Bool {
        guard !hasSuppressedRows, item.threadCopySuppression == nil, published.items.indices.contains(index) else {
            return false
        }
        let current = published.items[index]
        guard current.presentationID == item.presentationID, current.id == item.id,
              current.targetableIDs == item.targetableIDs, current.containingThreadID == item.containingThreadID,
              current.isFeedVisible == item.isFeedVisible
        else { return false }
        if current != item {
            published.replace(at: index, with: item)
        }
        return true
    }

    func publish(
        _ items: [TimelineItem], retainedReplies: [String: TimelineItem] = [:],
        archivedReplies: (String) -> [TimelineItem] = { _ in [] }
    ) {
        if published.items != items {
            published = PublishedItems(items: items, revision: published.revision + 1)
        }
        var archiveCopies: [Int: TimelineItem] = [:]
        // Read through the index, here and below: taking a row out of the
        // array copies all of it, and there is a row for every message.
        var threads = Set<String>()
        var suppressesARow = false
        for index in items.indices {
            guard let suppression = items[index].threadCopySuppression else { continue }
            suppressesARow = true
            if suppression.prefersArchiveCopy(isEdited: true), let thread = items[index].wireContainingThreadID {
                threads.insert(thread)
            }
        }
        hasSuppressedRows = suppressesARow
        for thread in threads {
            let matches = archiveMatches(for: thread, replies: archivedReplies(thread))
            for index in items.indices where items[index].wireContainingThreadID == thread {
                let roomRow = items[index]
                guard var copy = matches[index] ?? retainedReplies[roomRow.presentationID],
                      roomRow.threadCopySuppression?.prefersArchiveCopy(isEdited: copy.isEdited) == true else { continue }
                if copy.roomStanzaID == nil, let roomID = roomRow.roomStanzaID {
                    copy.message.identity.stanzaIDs.append(StanzaID(id: roomID, by: roomRow.conversation.jid))
                }
                if let tombstone = roomRow.tombstone, copy.tombstone == nil {
                    copy.tombstone = tombstone
                    copy.safetyScores = nil
                }
                archiveCopies[index] = copy.presented(as: roomRow.presentationID)
            }
        }
        let archiveChanged = self.archiveCopies != archiveCopies
        self.archiveCopies = archiveCopies
        // A room's canonical id wins over sender-chosen primary ids. A
        // colliding authored primary is ambiguous and resolves to nothing.
        var byID: [String: Int] = [:]
        var primaryOwners: [String: [Int]] = [:]
        var roomOwners: [String: [Int]] = [:]
        var aliasOwners: [String: [Int]] = [:]
        var replies: [String: [Int]] = [:]
        let isRoom = conversation.isRoom
        for index in items.indices {
            let id = items[index].id
            if isRoom {
                primaryOwners[id, default: []].append(index)
                // In a room the room's id is the one id a row is found by.
                let ownRoomID = items[index].roomStanzaID
                if let ownRoomID, ownRoomID != id {
                    aliasOwners[ownRoomID, default: []].append(index)
                }
                if let roomID = ownRoomID ?? archiveCopies[index]?.roomStanzaID {
                    roomOwners[roomID, default: []].append(index)
                }
            } else {
                byID[id] = index
                for alias in items[index].targetableIDs where alias != id {
                    aliasOwners[alias, default: []].append(index)
                }
            }
            let thread = items[index].threadCopySuppression == nil
                ? items[index].containingThreadID : threadItem(at: index)?.containingThreadID
            if let thread {
                replies[thread, default: []].append(index)
            }
        }
        for (id, owners) in primaryOwners where owners.count == 1 {
            byID[id] = owners[0]
        }
        for (alias, owners) in aliasOwners where byID[alias] == nil && owners.count == 1 {
            byID[alias] = owners[0]
        }
        for (id, owners) in roomOwners {
            byID[id] = owners.count == 1 ? owners[0] : nil
        }
        indexByAnyID = byID
        repliesByThread = replies
        var children: [String: [String]] = [:]
        for thread in replies.keys {
            if let parent = parentThread(of: thread) {
                children[parent, default: []].append(thread)
            }
        }
        childThreads = children
        if archiveChanged { archivedRepliesRevision += 1 }
    }

    /// Only replace rows already in the room window. Match against all
    /// their peers so a reused authored alias cannot select a stale twin.
    func archiveMatches(for thread: String, replies: [TimelineItem]) -> [Int: TimelineItem] {
        guard !replies.isEmpty else { return [:] }
        let indices = items.indices.filter { items[$0].wireContainingThreadID == thread }
        let roomRows = indices.map { items[$0] }
        var copies: [Int: TimelineItem] = [:]
        for (index, reply) in replies.enumerated() {
            guard let match = ThreadHistory.roomMatch(for: reply, at: index, in: roomRows, among: replies),
                  roomRows[match].threadCopySuppression?.prefersArchiveCopy(isEdited: reply.isEdited) == true else { continue }
            copies[indices[match]] = reply
        }
        return copies
    }
}
