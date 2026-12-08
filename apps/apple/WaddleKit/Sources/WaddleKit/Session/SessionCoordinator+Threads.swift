import Foundation

/// A room thread with unread replies, and what is in it.
public struct RoomThreadAttention: Identifiable, Hashable, Sendable {
    public let key: ThreadKey
    public let attention: ThreadAttention

    public var id: ThreadKey { key }
}

extension SessionCoordinator {
    /// The unread and mentions of the thread rooted at `root`, from the
    /// server's per-thread count and the replies loaded for the root.
    public func threadAttention(of root: TimelineItem, summary: ThreadSummary?) -> ThreadAttention {
        guard root.conversation.isRoom, let id = root.threadTarget(inside: nil) else { return .none }
        let key = ThreadKey(room: root.conversation.jid, threadID: id)
        return ThreadAttention.of(
            unread: unread.threadCount(for: key), incomingReplies: summary?.incomingReplies ?? [],
            mentionsMe: { self.mentionsMe($0) }
        )
    }

    /// The room's threads with unread replies, those that mention the
    /// account first, then the most recently active.
    public func unreadThreads(in room: BareJID) -> [RoomThreadAttention] {
        let timeline = timelines.timeline(for: .room(room))
        let recency = Dictionary(
            (inbox.roomThreadEntries()[room] ?? []).compactMap { entry in
                entry.threadID.map { ($0, entry.lastUpdated ?? .min) }
            },
            uniquingKeysWith: { first, _ in first }
        )
        let rows = unread.threadCounts.compactMap { key, count -> (RoomThreadAttention, Int64)? in
            guard key.room == room, count > 0 else { return nil }
            let replies = timeline.threadItem(withID: key.threadID)
                .map { timeline.threadDescendants(of: $0).filter { !$0.isMine } } ?? []
            let attention = ThreadAttention.of(unread: count, incomingReplies: replies, mentionsMe: { self.mentionsMe($0) })
            return (RoomThreadAttention(key: key, attention: attention), recency[key.threadID] ?? .min)
        }
        return rows.sorted { lhs, rhs in
            if (lhs.0.attention.mentions > 0) != (rhs.0.attention.mentions > 0) { return lhs.0.attention.mentions > 0 }
            if lhs.1 != rhs.1 { return lhs.1 > rhs.1 }
            return lhs.0.key.threadID < rhs.0.key.threadID
        }.map(\.0)
    }

    /// The thread `threadID` hangs off, as the thread screen shows its way
    /// back and as a send in it names its XEP-0201 `parent`; nil for a
    /// top-level thread.
    ///
    /// Where the sub-thread's root lives decides: the conversation's
    /// timeline (which also links and counts sub-threads by this rule),
    /// else a fetched thread page. Without the root (a sub-thread opened
    /// from the Inbox before its page arrives, or one longer than a page),
    /// it is the `parent` most of the sub-thread's own messages carry,
    /// the oldest one's on a tie.
    public func threadParent(of threadID: String, in conversation: ConversationID) -> String? {
        let timeline = timelines.timeline(for: conversation)
        if let root = timeline.threadItem(withID: threadID), root.targetableIDs.contains(threadID) {
            return timeline.parentThread(of: threadID)
        }
        let key = conversation.isRoom ? ThreadKey(room: conversation.jid, threadID: threadID) : nil
        if let key, let root = threadHistory.fetchedRoot(of: key) {
            return root.containingThreadID
        }
        if let key, let root = threadHistory.breadcrumbRoot(of: key) {
            return root.item.containingThreadID
        }
        let live = timeline.threadReplies(threadID: threadID)
        let messages = key.flatMap { threadHistory.history(for: $0) }?.merging(live: live) ?? live
        return Self.claimedParent(of: threadID, in: messages)
    }

    /// The first message of the thread `threadID`: the row the id names
    /// (a thread started from a message uses its id) in the timeline or in
    /// a fetched thread page, else the first feed row carrying that
    /// XEP-0201 thread.
    public func threadRoot(of threadID: String, in conversation: ConversationID) -> TimelineItem? {
        let timeline = timelines.timeline(for: conversation)
        if let root = timeline.threadItem(withID: threadID) {
            return root
        }
        // A call's announcement heads its thread without sharing its id. The
        // feed's own copy is preferred to a fetched one: it may already
        // hold the room's word that the call ended, outside the thread filter.
        if let anchor = timeline.feedItems.first(where: { $0.callAnchor != nil && $0.message.thread == threadID }) {
            return anchor
        }
        if conversation.isRoom, let root = threadHistory.fetchedRoot(of: ThreadKey(room: conversation.jid, threadID: threadID)) {
            return root
        }
        return timeline.feedItems.first { $0.message.thread == threadID }
    }

    /// The threads `threadID` hangs under, from the top-level one down to
    /// it, each with its first message as a title.
    public func threadBreadcrumb(of threadID: String, in conversation: ConversationID) -> [ThreadCrumb] {
        var chain = [threadID]
        var seen: Set = [threadID]
        var cursor = threadParent(of: threadID, in: conversation)
        while let parent = cursor, seen.insert(parent).inserted {
            chain.insert(parent, at: 0)
            cursor = threadParent(of: parent, in: conversation)
        }
        return chain.map { id in
            let title = threadRoot(of: id, in: conversation).map(ThreadSummary.snippet(of:))
            let retained = conversation.isRoom
                ? threadHistory.breadcrumbRoot(of: ThreadKey(room: conversation.jid, threadID: id))?.title
                : nil
            return ThreadCrumb(threadID: id, title: title ?? retained)
        }
    }

    /// `message` with its sub-thread's parent filled in when it has none
    /// and the parent is known.
    func withThreadParent(_ message: OutboundMessage) -> OutboundMessage {
        guard let thread = message.options.thread, thread.parent == nil,
              let parent = threadParent(of: thread.id, in: message.conversation)
        else { return message }
        var options = message.options
        options.thread?.parent = parent
        return OutboundMessage(clientID: message.clientID, conversation: message.conversation, body: message.body, options: options)
    }

    /// The `parent` most of `messages` (oldest first) carry, the earliest
    /// one on a tie. A message naming the thread itself counts for none.
    static func claimedParent(of threadID: String, in messages: [TimelineItem]) -> String? {
        var counts: [String: Int] = [:]
        var order: [String] = []
        for message in messages {
            guard let parent = message.message.parentThread, parent != threadID else { continue }
            if counts[parent] == nil { order.append(parent) }
            counts[parent, default: 0] += 1
        }
        return order.max { (counts[$0] ?? 0) < (counts[$1] ?? 0) }
    }
}
