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

        /// Align the same fraction of the row and viewport to restore its signed top offset.
        public var anchorFraction: CGFloat? {
            if top == 0 { return 0 }
            guard viewportHeight != height else { return nil }
            return top / (viewportHeight - height)
        }
    }

    public struct ReplyBounds: Equatable {
        let first: String?
        let last: String?

        public init(_ replies: [TimelineItem]) {
            first = replies.first?.presentationID
            last = replies.last?.presentationID
        }
    }

    public enum Update: Equatable {
        case none
        case latest(animated: Bool)
        case restore(Row)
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
        from previous: ReplyBounds,
        to replies: [TimelineItem],
        visibleRows: [Row],
        retainedIDs: Set<String>,
        olderControlChanged: Bool = false,
        explicitScroll: Bool = false
    ) -> Update {
        let current = ReplyBounds(replies)
        guard !explicitScroll, current != previous || olderControlChanged else { return .none }
        if current.last != nil, current.last != previous.last {
            if isAtLatest { return .latest(animated: previous.last != nil) }
            unseenCount += newLiveReplies(after: previous.last, in: replies)
        }
        // The uppermost surviving row is the reader's reference point, including when
        // its top is above the viewport. If its offset can't be expressed as an
        // alignment, try the next visible row.
        let rows = visibleRows.filter { retainedIDs.contains($0.id) && $0.visibleFraction > 0 }
        guard let row = rows.filter({ $0.anchorFraction != nil }).min(by: { $0.top < $1.top }) else { return .none }
        return .restore(row)
    }

    private func newLiveReplies(after id: String?, in replies: [TimelineItem]) -> Int {
        let start: Int
        if let id {
            guard let index = replies.lastIndex(where: { $0.presentationID == id }) else { return 0 }
            start = index + 1
        } else {
            start = replies.startIndex
        }
        return replies[start...].count { $0.message.source == .live && $0.countsAsUnread }
    }
}
