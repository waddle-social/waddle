import Foundation
import WaddleKit

/// One feed row with everything the row view needs precomputed, so row
/// bodies never scan the timeline.
struct TimelineFeedEntry: Identifiable, Hashable, Sendable {
    var id: String { item.presentationID }
    let item: TimelineItem
    /// Start of the day when a day separator precedes this row.
    let daySeparator: Date?
    /// The "Unread" divider precedes this row, and which side of it the
    /// unread rows are on.
    let unreadDivider: TimelineUnreadDivider.Edge?
    /// First row of an author run: shows the avatar and name header.
    let startsGroup: Bool
    /// XEP-0201 replies in the thread rooted at this row, its sub-threads'
    /// included: count, faces and the newest loaded reply. Inside a thread
    /// view, a reply's sub-thread. Nil when it has none.
    let thread: ThreadSummary?
    /// The XEP-0461 parent, when it is loaded.
    let replyParent: TimelineItem?

    var replyCount: Int { thread?.replyCount ?? 0 }
}

/// Derives day separators, author grouping and the unread divider from the
/// feed. The conversation caches this layout until a feed input changes.
///
/// `items` are oldest first. With `newestFirst` the entries come out
/// newest first, as the social timeline shows them: each day's separator
/// heads its newest row, an author run's header sits on its newest row,
/// and the unread divider goes under the oldest unread row, since the
/// unread rows are the ones above it.
/// When `visibleRange` is supplied, the other items provide layout context.
enum TimelineFeedLayout {
    static func entries(
        for items: [TimelineItem],
        visibleRange: Range<Int>? = nil,
        unreadAnchorID: String?,
        groupingWindow: TimeInterval,
        newestFirst: Bool = false,
        calendar: Calendar = .current,
        thread: (TimelineItem) -> ThreadSummary? = { _ in nil },
        replyParent: (String) -> TimelineItem? = { _ in nil }
    ) -> [TimelineFeedEntry] {
        let visibleRange = visibleRange ?? items.indices
        let indices = newestFirst ? stride(from: items.count - 1, to: -1, by: -1) : stride(from: 0, to: items.count, by: 1)
        let dividerID = unreadAnchorID.flatMap { anchor in
            newestFirst ? readRow(before: anchor, in: items) : anchor
        }
        let edge: TimelineUnreadDivider.Edge = newestFirst ? .unreadAbove : .unreadBelow
        var entries: [TimelineFeedEntry] = []
        entries.reserveCapacity(visibleRange.count)
        var previous: TimelineItem?
        var day: DateInterval?
        var dayHasTransition = false
        for index in indices {
            let item = items[index]
            let date = item.sentAt
            let sameInterval = day.map { $0.start <= date && date < $0.end } == true
            if !sameInterval {
                day = calendar.dateInterval(of: .day, for: date).flatMap {
                    $0.start <= date && date < $0.end ? $0 : nil
                }
                // A clock change across midnight can make the same local day discontinuous.
                dayHasTransition = day.map { day in
                    calendar.timeZone.nextDaylightSavingTimeTransition(after: day.start).map { $0 < day.end } ?? false
                } ?? false
            }
            let separator: Date?
            if sameInterval && !dayHasTransition {
                separator = nil
            } else if let previous, calendar.isDate(previous.sentAt, inSameDayAs: date) {
                separator = nil
            } else {
                separator = calendar.startOfDay(for: date)
            }
            let unread = item.presentationID == dividerID
            let starts = separator != nil || unread
                || !continuesGroup(item, after: previous, window: groupingWindow)
            previous = item
            guard visibleRange.contains(index) else { continue }
            entries.append(TimelineFeedEntry(
                item: item,
                daySeparator: separator,
                unreadDivider: unread ? edge : nil,
                startsGroup: starts,
                thread: thread(item),
                replyParent: item.message.reply.flatMap { replyParent($0.id) }
            ))
        }
        return entries
    }

    /// The unread divider goes on the newest read row in the social order.
    private static func readRow(before id: String, in items: [TimelineItem]) -> String? {
        guard let index = items.lastIndex(where: { $0.presentationID == id }), index > 0 else { return nil }
        return items[index - 1].presentationID
    }

    /// Same author, close in time, and neither row is a tombstone.
    static func continuesGroup(_ item: TimelineItem, after previous: TimelineItem?, window: TimeInterval) -> Bool {
        guard let previous, !item.authorKey.isEmpty else { return false }
        guard previous.authorKey == item.authorKey else { return false }
        guard (previous.tombstone == nil) == (item.tombstone == nil) else { return false }
        return abs(item.sentAt.timeIntervalSince(previous.sentAt)) <= window
    }
}
