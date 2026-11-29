import Foundation

/// How a thread reader's position and unseen replies respond to incoming rows.
public struct ThreadViewport {
    public struct Row: Equatable, Sendable {
        public let id: String
        public let top: CGFloat
        public let height: CGFloat
        public let viewportHeight: CGFloat

        public init(id: String, top: CGFloat, height: CGFloat, viewportHeight: CGFloat) {
            self.id = id
            self.top = top
            self.height = height
            self.viewportHeight = viewportHeight
        }

        /// Intersect the row with the viewport. A zero-sized layout has no visible rows.
        public var visibleFraction: CGFloat {
            guard height > 0, viewportHeight > 0 else { return 0 }
            return max(0, min(top + height, viewportHeight) - max(top, 0)) / height
        }

        /// Align the destination row to this row's signed top offset.
        public func anchorFraction(in destination: Row) -> CGFloat? {
            if top == 0 { return 0 }
            let difference = destination.viewportHeight - destination.height
            guard difference != 0 else { return nil }
            return top / difference
        }
    }

    public struct ReplyIDs: Equatable {
        fileprivate let replies: [TimelineItem]
        fileprivate let ids: [String]
        fileprivate let countableIDs: Set<String>

        public init(_ replies: [TimelineItem]) {
            self.replies = replies
            ids = replies.map(\.presentationID)
            countableIDs = Set(replies.lazy.filter(\.countsAsUnread).map(\.presentationID))
        }

        public static func == (lhs: Self, rhs: Self) -> Bool {
            lhs.ids == rhs.ids && lhs.countableIDs == rhs.countableIDs
        }
    }

    public enum Update: Equatable {
        case none
        case latest(animated: Bool)
        case restore([Row])
    }

    public private(set) var isAtLatest = true
    private var unseenReplyIDs: Set<String> = []
    private var seenPresentations: Set<String> = []
    private var seenRoomStanzas: [BareJID: Set<String>] = [:]
    public var unseenCount: Int { unseenReplyIDs.count }

    public init() {}

    public mutating func setAtLatest(_ atLatest: Bool) {
        isAtLatest = atLatest
        if atLatest { didJump() }
    }

    public func showsJump(hasReplies: Bool) -> Bool {
        hasReplies && !isAtLatest
    }

    public mutating func didJump() {
        unseenReplyIDs.removeAll()
    }

    public mutating func update(
        from previous: ReplyIDs,
        to replies: [TimelineItem],
        visibleRows: [Row],
        retainedIDs: Set<String>,
        olderControlChanged: Bool = false,
        explicitScroll: Bool = false
    ) -> Update {
        let current = ReplyIDs(replies)
        let rowsChanged = current.ids != previous.ids
        remember(previous.replies)
        if !isAtLatest, current != previous {
            updateUnseen(from: previous, to: current, countArrivals: !explicitScroll)
        }
        remember(replies)
        guard !explicitScroll, rowsChanged || olderControlChanged else { return .none }
        if isAtLatest {
            guard !current.ids.isEmpty else { return .none }
            return .latest(animated: !previous.ids.isEmpty && current.ids.last != previous.ids.last)
        }
        // The uppermost surviving row is the reader's reference point, including when
        // its top is above the viewport. Skip rows with no usable alignment.
        let rows = visibleRows.filter {
            retainedIDs.contains($0.id) && $0.visibleFraction > 0 && $0.anchorFraction(in: $0) != nil
        }.sorted { $0.top < $1.top }
        return rows.isEmpty ? .none : .restore(rows)
    }

    private mutating func updateUnseen(from previous: ReplyIDs, to current: ReplyIDs, countArrivals: Bool) {
        let missingUnseen = unseenReplyIDs.subtracting(current.ids)
        unseenReplyIDs.formIntersection(current.countableIDs)
        let knownIDs = Set(previous.ids)
        for (index, reply) in current.replies.enumerated() {
            let id = reply.presentationID
            guard !knownIDs.contains(id), current.countableIDs.contains(id) else { continue }
            let isLiveArrival = countArrivals && reply.message.isLive
            guard isLiveArrival || !missingUnseen.isEmpty else { continue }
            // A room row and its archived copy can have different presentation IDs.
            let previousIndex = ThreadHistory.roomMatch(for: reply, at: index, in: previous.replies, among: current.replies)
            let seenStanza = reply.roomStanzaID.map { seenRoomStanzas[reply.conversation.jid]?.contains($0) == true } ?? false
            let isNew = isLiveArrival && !seenPresentations.contains(id) && !seenStanza
            if previousIndex.map({ missingUnseen.contains(previous.ids[$0]) }) ?? isNew {
                unseenReplyIDs.insert(id)
            }
        }
    }

    private mutating func remember(_ replies: [TimelineItem]) {
        for reply in replies {
            seenPresentations.insert(reply.presentationID)
            if let id = reply.roomStanzaID { seenRoomStanzas[reply.conversation.jid, default: []].insert(id) }
        }
    }
}
