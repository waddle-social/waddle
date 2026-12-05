import WaddleKit

/// Decides whether the newest window can stay mounted, independent of layout and scrolling.
enum TimelineListMode: Equatable, Sendable {
    case lazy
    case live

    static func eligible(
        enabled: Bool, newestFirst: Bool, range: Range<Int>, indexCount: Int, sizes: TimelineWindow.Sizes
    ) -> Bool {
        canStayLive(enabled: enabled, newestFirst: newestFirst, range: range, indexCount: indexCount)
            && range.count <= sizes.size + sizes.step
    }

    /// The size cap is an entry condition, not a reason to move a reader during arrivals.
    static func canStayLive(enabled: Bool, newestFirst: Bool, range: Range<Int>, indexCount: Int) -> Bool {
        enabled && !newestFirst && range.lowerBound >= 0 && range.upperBound == indexCount
    }

    /// Opening at a requested row uses the lazy list's established landing behavior.
    static func initial(eligible: Bool, targetPosition: Int?) -> Self {
        guard eligible, targetPosition == nil else { return .lazy }
        return .live
    }

    static func canReenter(eligible: Bool, isAtLiveEdge: Bool, isScrollPending: Bool) -> Bool {
        eligible && isAtLiveEdge && !isScrollPending
    }

    static func mustLeave(
        canStayLive: Bool, renderedRange: Range<Int>, targetPosition: Int? = nil, windowGrew: Bool = false,
        olderControlVisible: Bool = false, historyHeaderVisible: Bool = false, historyActionable: Bool = false,
        explicit: Bool = false, isScrollPending: Bool = false
    ) -> Bool {
        if !canStayLive || windowGrew { return true }
        if let targetPosition, !renderedRange.contains(targetPosition) { return true }

        // Ends before their rows are rendered, or laid out during a programmatic scroll,
        // do not describe where the reader stopped.
        guard !renderedRange.isEmpty, explicit || !isScrollPending else { return false }
        if renderedRange.lowerBound > 0 { return olderControlVisible }
        return historyHeaderVisible && historyActionable
    }
}
