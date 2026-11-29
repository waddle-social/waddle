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

        public init(_ replies: [TimelineItem]) {
            self.replies = replies
            ids = replies.map(\.presentationID)
        }

        public static func == (lhs: Self, rhs: Self) -> Bool { lhs.ids == rhs.ids }
    }

    public enum Update: Equatable {
        case none
        case latest(animated: Bool)
        case restore([Row])
    }

    public private(set) var isAtLatest = true
    public private(set) var unseenCount = 0

    public init() {}

    public mutating func setAtLatest(_ atLatest: Bool) {
        isAtLatest = atLatest
        if atLatest { didJump() }
    }

    public func showsJump(hasReplies: Bool) -> Bool {
        hasReplies && !isAtLatest
    }

    public mutating func didJump() {
        unseenCount = 0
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
        guard !explicitScroll, current != previous || olderControlChanged else { return .none }
        if isAtLatest, current.ids.last != nil, current.ids.last != previous.ids.last {
            return .latest(animated: !previous.ids.isEmpty)
        }
        if !isAtLatest, current != previous {
            let knownIDs = Set(previous.ids)
            unseenCount += replies.enumerated().count { index, reply in
                !knownIDs.contains(reply.presentationID) && reply.message.isLive && reply.countsAsUnread
                    && ThreadHistory.roomMatch(for: reply, at: index, in: previous.replies, among: replies) == nil
            }
        }
        // The uppermost surviving row is the reader's reference point, including when
        // its top is above the viewport. Skip rows with no usable alignment.
        let rows = visibleRows.filter {
            retainedIDs.contains($0.id) && $0.visibleFraction > 0 && $0.anchorFraction(in: $0) != nil
        }.sorted { $0.top < $1.top }
        return rows.isEmpty ? .none : .restore(rows)
    }
}
