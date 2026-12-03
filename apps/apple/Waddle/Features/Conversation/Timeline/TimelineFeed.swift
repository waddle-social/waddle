import Foundation
import WaddleKit

/// A snapshot shared by the rows, keyboard and gallery so SwiftUI can compare its identity.
struct TimelineFeed: Equatable {
    struct Layout: Equatable {
        let unreadAnchorID: String?
        let groupingWindow: TimeInterval
        let newestFirst: Bool
        let calendar: Calendar
    }

    private let token: UUID
    let items: [TimelineItem]
    let entries: [TimelineFeedEntry]
    let galleryItems: [TimelineItem]
    let newestFirst: Bool
    #if os(macOS)
    let keyboardRowIDs: [String]
    #endif

    init(
        items: [TimelineItem], layout: Layout, visibleRange: Range<Int>? = nil,
        thread: (TimelineItem) -> ThreadSummary? = { _ in nil },
        replyParent: (String) -> TimelineItem? = { _ in nil }
    ) {
        token = UUID()
        let visibleRange = visibleRange ?? items.indices
        self.items = visibleRange == items.indices ? items : Array(items[visibleRange])
        newestFirst = layout.newestFirst
        let entries = TimelineFeedLayout.entries(
            for: items, visibleRange: visibleRange, unreadAnchorID: layout.unreadAnchorID,
            groupingWindow: layout.groupingWindow, newestFirst: layout.newestFirst, calendar: layout.calendar,
            thread: thread, replyParent: replyParent
        )
        self.entries = entries
        galleryItems = layout.newestFirst ? self.items.reversed() : self.items
        #if os(macOS)
        keyboardRowIDs = entries.compactMap { entry in
            entry.item.callAnchor == nil || entry.item.tombstone != nil ? entry.id : nil
        }
        #endif
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.token == rhs.token }
}

/// One screen's memoized feed, keyed by timeline identity, revisions, range and layout.
@MainActor
final class TimelineFeedCache {
    private struct Key: Equatable {
        let revision: UInt64
        let archivedRepliesRevision: UInt64
        let range: Range<Int>
        let layout: TimelineFeed.Layout
    }

    private var cached: (timeline: ConversationTimeline, key: Key, feed: TimelineFeed)?

    func feed(for timeline: ConversationTimeline, range: Range<Int>, layout: TimelineFeed.Layout) -> TimelineFeed {
        let key = Key(
            revision: timeline.revision,
            archivedRepliesRevision: timeline.archivedRepliesRevision,
            range: range, layout: layout
        )
        if let cached, cached.timeline === timeline, cached.key == key { return cached.feed }
        // The rows just outside the range can set grouping or place the unread divider.
        let contextRange = range.isEmpty
            ? range
            : max(0, range.lowerBound - 1)..<min(timeline.feedIndex.count, range.upperBound + 1)
        let visibleRange = (range.lowerBound - contextRange.lowerBound)..<(range.upperBound - contextRange.lowerBound)
        let feed = TimelineFeed(
            items: timeline.feedItems(in: contextRange), layout: layout, visibleRange: visibleRange,
            thread: { timeline.threadSummary(for: $0) }, replyParent: { timeline.item(withID: $0) }
        )
        cached = (timeline, key, feed)
        return feed
    }
}
