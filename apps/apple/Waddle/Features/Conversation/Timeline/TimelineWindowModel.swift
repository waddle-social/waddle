import Observation
import WaddleKit

/// Resolves the suffix and queues scrolls that need its rows to render first.
@MainActor
@Observable
final class TimelineWindowModel {
    struct Scroll: Equatable, Sendable {
        enum Destination: Equatable, Sendable {
            case latest
            case keepPlace(String, atTop: Bool)
            case reveal(String)
            case unread(String)
            case keyboard(String)
        }

        let generation: Int
        let destination: Destination
    }

    // Synchronization runs during body evaluation, which already has the new inputs.
    @ObservationIgnored private(set) var window: TimelineWindow
    @ObservationIgnored private(set) var unseenCount = 0
    @ObservationIgnored private(set) var scroll: Scroll?
    /// A list opens at its newest row; starting away would flash the jump pill on every open.
    @ObservationIgnored private(set) var isAtLiveEdge = true
    @ObservationIgnored private(set) var completedScrollGeneration = 0
    @ObservationIgnored private var inFlight: [Scroll] = []
    @ObservationIgnored private var isArrivingAtLatest = false
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var revision: UInt64?
    @ObservationIgnored private var previousIndex: TimelineFeedIndex?
    @ObservationIgnored private var revealRequest: String?
    @ObservationIgnored private var unreadAnchor: String?

    private let newestFirst: Bool
    private var invalidation = 0

    init(sizes: TimelineWindow.Sizes = .standard, newestFirst: Bool = false) {
        window = TimelineWindow(sizes: sizes)
        self.newestFirst = newestFirst
    }

    var isScrollPending: Bool { scroll != nil || !inFlight.isEmpty }
    var showsJump: Bool { !window.isEmpty && !isAtLiveEdge }

    func synchronize(
        with timeline: ConversationTimeline, protecting focus: String? = nil,
        reveal request: String? = nil, unread anchor: String? = nil
    ) {
        _ = invalidation
        let index = timeline.feedIndex
        let reveal = request != revealRequest ? request.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        let unread = request == nil && !newestFirst && anchor != unreadAnchor
            ? anchor.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        revealRequest = request
        unreadAnchor = anchor

        if revision != timeline.revision {
            updatePublication(timeline, protecting: focus, hasIncomingScroll: reveal != nil || unread != nil)
        }
        if let reveal, window.include(reveal, in: index) {
            schedule(.reveal(reveal))
        } else if let unread, window.include(unread, in: index) {
            schedule(.unread(unread))
        }
    }

    func setLiveEdgeVisible(_ visible: Bool, generation: Int) {
        guard generation == completedScrollGeneration, !isScrollPending,
              isAtLiveEdge != visible || (visible && unseenCount > 0) else { return }
        isAtLiveEdge = visible
        if visible {
            unseenCount = 0
            isArrivingAtLatest = false
        }
        invalidation += 1
    }

    /// `explicit`: the reader activated the button, rather than scrolling it into view.
    func grow(in index: TimelineFeedIndex, explicit: Bool = false) {
        // After a jump the trimmed list can rest at its older end until the scroll arrives.
        guard !isScrollPending, !window.reachesOldest, explicit || !isArrivingAtLatest else { return }
        isArrivingAtLatest = false
        let first = index.id(at: window.range.lowerBound)
        guard window.grow(in: index) else { return }
        if !newestFirst { schedule(.keepPlace(first, atTop: true)) }
        invalidation += 1
    }

    func jumpToLatest(in index: TimelineFeedIndex) {
        guard !index.isEmpty, !isRevealing else { return }
        queueJump(in: index)
        invalidation += 1
    }

    func focus(_ id: String, in index: TimelineFeedIndex) {
        let latest = scroll?.destination ?? inFlight.last?.destination
        guard !isRevealing, latest != .keyboard(id),
              let position = index.position(of: id), window.range.contains(position) else { return }
        schedule(.keyboard(id))
        invalidation += 1
    }

    #if os(macOS)
    func moveFocus(in timeline: ConversationTimeline) -> (id: String, rows: [String])? {
        guard !isRevealing, !window.reachesOldest,
              let id = MessageFocus.rowID(beyond: window.range, in: timeline) else { return nil }
        window.include(id, in: timeline.feedIndex)
        focus(id, in: timeline.feedIndex)
        let rows = timeline.feedItems(in: window.range).compactMap { MessageFocus.rowID(for: $0) }
        return (id, newestFirst ? Array(rows.reversed()) : rows)
    }
    #endif

    func beginScrolling(_ rendered: Scroll) -> Bool {
        guard scroll == rendered else { return false }
        scroll = nil
        inFlight.append(rendered)
        return true
    }

    func endScrolling(_ finished: Scroll) {
        guard let position = inFlight.firstIndex(of: finished) else { return }
        inFlight.remove(at: position)
        completedScrollGeneration += 1
        invalidation += 1
    }

    private var isRevealing: Bool {
        if case .reveal = scroll?.destination { return true }
        return inFlight.contains { scroll in
            if case .reveal = scroll.destination { return true }
            return false
        }
    }

    private func updatePublication(_ timeline: ConversationTimeline, protecting focus: String?, hasIncomingScroll: Bool) {
        let index = timeline.feedIndex
        let previous = previousIndex
        let reachedOldest = window.reachesOldest
        previousIndex = index
        revision = timeline.revision

        let canScroll = !isScrollPending && !hasIncomingScroll
        let previousEnd = previous?.ids.last.flatMap { index.position(of: $0) }
        // A reorder moves existing IDs. Only new IDs beyond the previous newest are arrivals.
        let arrivals = previousEnd.map { end in
            ((end + 1)..<index.count).compactMap { position in
                previous?.position(of: index.id(at: position)) == nil ? timeline.feedItem(at: position) : nil
            }
        } ?? []
        let hasLiveArrival = arrivals.contains { $0.message.isLive && $0.tombstone == nil }
        window.resolve(in: index, trimming: hasLiveArrival && isAtLiveEdge && focus == nil && canScroll)

        if index.isEmpty {
            isAtLiveEdge = false
            unseenCount = 0
        }
        let wasAway = !isAtLiveEdge
        if wasAway || focus != nil {
            if wasAway, focus == nil, !hasIncomingScroll, !isRevealing,
               arrivals.contains(where: { $0.isMine && $0.tombstone == nil && ($0.message.isLive || $0.isLocalEcho) }) {
                queueJump(in: index)
                return
            }
            unseenCount += arrivals.lazy.filter(\.countsAsUnread).count
        }

        guard !newestFirst, reachedOldest, wasAway, canScroll, let previous,
              let first = previous.ids.first, let firstPosition = index.position(of: first),
              (0..<firstPosition).contains(where: {
                  previous.position(of: index.id(at: $0)) == nil && !timeline.feedItem(at: $0).message.isLive
              }) else { return }
        if let focus, let position = index.position(of: focus), window.range.contains(position) {
            schedule(.keepPlace(focus, atTop: false))
        } else if window.range.contains(firstPosition) {
            schedule(.keepPlace(first, atTop: true))
        }
    }

    private func queueJump(in index: TimelineFeedIndex) {
        window.trimToLatest(in: index)
        isArrivingAtLatest = true
        unseenCount = 0
        schedule(.latest)
    }

    private func schedule(_ destination: Scroll.Destination) {
        isAtLiveEdge = false
        generation += 1
        scroll = Scroll(generation: generation, destination: destination)
    }
}
