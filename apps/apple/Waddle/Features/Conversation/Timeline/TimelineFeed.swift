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
        items: [TimelineItem], layout: Layout,
        thread: (TimelineItem) -> ThreadSummary? = { _ in nil },
        replyParent: (String) -> TimelineItem? = { _ in nil }
    ) {
        token = UUID()
        self.items = items
        newestFirst = layout.newestFirst
        let entries = TimelineFeedLayout.entries(
            for: items, unreadAnchorID: layout.unreadAnchorID, groupingWindow: layout.groupingWindow,
            newestFirst: layout.newestFirst, calendar: layout.calendar, thread: thread, replyParent: replyParent
        )
        self.entries = entries
        galleryItems = layout.newestFirst ? items.reversed() : items
        #if os(macOS)
        keyboardRowIDs = entries.compactMap { entry in
            entry.item.callAnchor == nil || entry.item.tombstone != nil ? entry.id : nil
        }
        #endif
    }

    static func == (lhs: Self, rhs: Self) -> Bool { lhs.token == rhs.token }
}

/// One screen's memoized feed. A hit only reads the timeline's revision counters.
@MainActor
final class TimelineFeedCache {
    private struct Key: Equatable {
        let revision: UInt64
        let archivedRepliesRevision: UInt64
        let layout: TimelineFeed.Layout
    }

    private var cached: (timeline: ConversationTimeline, key: Key, feed: TimelineFeed)?

    func feed(for timeline: ConversationTimeline, layout: TimelineFeed.Layout, items: () -> [TimelineItem]) -> TimelineFeed {
        let key = Key(
            revision: timeline.revision,
            archivedRepliesRevision: timeline.archivedRepliesRevision, layout: layout
        )
        if let cached, cached.timeline === timeline, cached.key == key { return cached.feed }
        let feed = TimelineFeed(
            items: items(), layout: layout,
            thread: { timeline.threadSummary(for: $0) }, replyParent: { timeline.item(withID: $0) }
        )
        cached = (timeline, key, feed)
        return feed
    }
}
