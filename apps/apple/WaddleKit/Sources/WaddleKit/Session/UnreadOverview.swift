import Foundation

public enum UnreadOverviewPreview: Sendable {
    case available, unavailable
}

/// A room with unread activity, as the Activity overview shows it: its
/// unread feed messages, then each unread thread with its unread replies.
/// The native counterpart of the web client's unread view.
public struct UnreadOverviewGroup: Identifiable, Equatable, Sendable {
    public let room: BareJID
    public var title: String
    /// Server inbox count for the room row. It also counts thread replies
    /// and reactions, so it can exceed `messages.count`.
    public var unread: Int
    public var mentionsMe: Bool
    /// Waddle `last-updated`, epoch seconds: newest of the room and thread rows.
    public var lastUpdated: Int64?
    public var messages: [TimelineItem]
    public var threads: [UnreadOverviewThread]
    public var preview: UnreadOverviewPreview { messages.isEmpty ? .unavailable : .available }

    public var id: BareJID { room }
    public var conversation: ConversationID { .room(room) }
}

public struct UnreadOverviewThread: Identifiable, Equatable, Sendable {
    public let key: ThreadKey
    public var title: String
    public var unread: Int
    public var lastUpdated: Int64?
    public var messages: [TimelineItem]

    public var preview: UnreadOverviewPreview { messages.isEmpty ? .unavailable : .available }
    public var id: ThreadKey { key }
}

/// What the overview should show before any message is fetched.
struct UnreadOverviewCandidate: Equatable {
    struct Thread: Equatable {
        let key: ThreadKey
        let title: String
        let unread: Int
        let lastUpdated: Int64?
        let lastStanzaID: String?
    }

    let room: BareJID
    let unread: Int
    let lastUpdated: Int64?
    let lastStanzaID: String?
    let threads: [Thread]
}

enum UnreadOverview {
    /// Web parity: fetch the unread count plus some context, capped.
    static func fetchSize(for unread: Int) -> Int {
        min(100, unread + 20)
    }

    /// Rooms with an unread room row or an unread thread, newest first
    /// (ties by room JID); threads newest first. Only rooms the directory
    /// knows: inbox rows outlive a room the account left.
    static func candidates(
        counts: [ConversationID: Int],
        threadCounts: [ThreadKey: Int],
        entry: (BareJID, String?) -> InboxEntry?,
        isRoom: (BareJID) -> Bool,
        threadTitle: (ThreadKey, InboxEntry?) -> String
    ) -> [UnreadOverviewCandidate] {
        var threadsByRoom: [BareJID: [UnreadOverviewCandidate.Thread]] = [:]
        for (key, unread) in threadCounts where unread > 0 && isRoom(key.room) {
            let row = entry(key.room, key.threadID)
            threadsByRoom[key.room, default: []].append(.init(
                key: key,
                title: threadTitle(key, row),
                unread: unread,
                lastUpdated: row?.lastUpdated,
                lastStanzaID: row?.lastStanzaID
            ))
        }
        var rooms = Set(threadsByRoom.keys)
        for (conversation, unread) in counts where conversation.isRoom && unread > 0 && isRoom(conversation.jid) {
            rooms.insert(conversation.jid)
        }
        let candidates = rooms.map { room -> UnreadOverviewCandidate in
            let row = entry(room, nil)
            let threads = (threadsByRoom[room] ?? []).sorted { newer($0.lastUpdated, $0.key.threadID, than: $1.lastUpdated, $1.key.threadID) }
            let newest = ([row?.lastUpdated] + threads.map(\.lastUpdated)).compactMap { $0 }.max()
            return UnreadOverviewCandidate(
                room: room,
                unread: counts[.room(room)] ?? 0,
                lastUpdated: newest,
                lastStanzaID: row?.lastStanzaID,
                threads: threads
            )
        }
        return candidates.sorted { newer($0.lastUpdated, $0.room.description, than: $1.lastUpdated, $1.room.description) }
    }

    private static func newer(_ lhs: Int64?, _ lhsKey: String, than rhs: Int64?, _ rhsKey: String) -> Bool {
        let left = lhs ?? .min
        let right = rhs ?? .min
        return left != right ? left > right : lhsKey < rhsKey
    }

    /// Web `threadDisplayTitle`: the inbox thread title, else the row's
    /// preview, else a generic label.
    static func threadTitle(_ entry: InboxEntry?) -> String {
        for candidate in [entry?.threadTitle, entry?.preview] {
            let text = candidate?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if !text.isEmpty { return text }
        }
        return "Thread"
    }

    /// Project the queried snapshot. A latest-page response may include
    /// newer arrivals, so stop at the snapshot's newest stanza when present.
    @MainActor
    static func messages(from page: ArchivePage, for section: UnreadOverviewSection, account: AccountIdentity) -> [TimelineItem] {
        let timeline = TimelineStore()
        timeline.account = account
        let newest = section.lastStanzaID.flatMap { id in
            page.messages.lastIndex { $0.identity.stanzaID(assignedBy: section.room) == id }
        }
        let changes = timeline.ingest(contentsOf: page.messages)
        let rendered = timeline.timeline(for: .room(section.room)).items
        let snapshot: [TimelineItem]
        if let newest {
            // Keep applying later corrections and retractions to snapshot rows.
            let inserted = Set(changes[...newest].compactMap { change -> String? in
                if case let .inserted(row) = change { return row.presentationID }
                return nil
            })
            snapshot = rendered.filter { inserted.contains($0.presentationID) }
        } else {
            snapshot = rendered
        }
        let rows: [TimelineItem]
        if let threadID = section.threadID {
            // The root and threadless replies returned by the archive aren't
            // part of the unread thread row.
            rows = snapshot.filter { $0.message.thread == threadID && $0.id != threadID && !$0.identity.all.contains(threadID) }
        } else {
            let feed = snapshot.filter(\.isFeedVisible)
            let cursor = section.readCursor.flatMap { id in
                feed.lastIndex { $0.id == id || $0.identity.all.contains(id) }
            }
            rows = Array(feed.dropFirst(cursor.map { $0 + 1 } ?? 0))
        }
        return overviewRows(rows.filter(isUnreadCandidate).suffix(section.unread), in: rendered, threadID: section.threadID)
    }

    /// A scratch timeline makes new local IDs on every fetch. Prefer the
    /// room stanza ID, with a separate key for an unambiguous archive UID.
    private static func overviewRows(
        _ rows: ArraySlice<TimelineItem>, in items: [TimelineItem], threadID: String?
    ) -> [TimelineItem] {
        let fallbackCounts = Dictionary(
            items.compactMap { item in
                item.roomStanzaID == nil ? item.roomArchiveUID.map { ($0, 1) } : nil
            }, uniquingKeysWith: +
        )
        return rows.map { item in
            let room = item.conversation.jid.description
            let scope = "\(room.utf8.count):\(room)"
            if let id = item.roomStanzaID {
                return item.presented(as: "\(scope):stanza:\(id)")
            }
            if let uid = item.roomArchiveUID, fallbackCounts[uid] == 1 {
                let section = threadID.map { "thread:\($0.utf8.count):\($0)" } ?? "feed"
                return item.presented(as: "\(scope):\(section):archive:\(uid)")
            }
            return item
        }
    }

    private static func isUnreadCandidate(_ item: TimelineItem) -> Bool {
        !item.isMine && item.callAnchor == nil && !item.isLocalEcho
    }
}
