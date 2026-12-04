import Observation
import WaddleKit

/// Resolves the suffix and queues scrolls that need its rows to render first.
@MainActor
@Observable
final class TimelineWindowModel {
    struct Scroll: Equatable, Sendable {
        enum Destination: Equatable, Sendable {
            case latest
            case follow(animated: Bool)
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
    /// What the pill shows. It follows `isAtLiveEdge` once leaving has settled, because the
    /// marker comes and goes within a few layout passes while a list opens.
    @ObservationIgnored private var showsAway = false
    // Exact geometry only permits trimming. It does not drive any view.
    @ObservationIgnored private(set) var isMarkerOnScreen = false
    @ObservationIgnored private(set) var completedScrollGeneration = 0
    @ObservationIgnored private var inFlight: [Scroll] = []
    @ObservationIgnored private var isArrivingAtLatest = false
    @ObservationIgnored private var generation = 0
    @ObservationIgnored private var revision: UInt64?
    @ObservationIgnored private var previousIndex: TimelineFeedIndex?
    @ObservationIgnored private var revealRequest: String?
    @ObservationIgnored private var unreadAnchor: String?
    @ObservationIgnored private var deferredKeyboardTarget: String?
    @ObservationIgnored private var hasRevealed = false
    @ObservationIgnored private var historyLoadWaits = false

    private let newestFirst: Bool
    private var invalidation = 0

    init(sizes: TimelineWindow.Sizes = .standard, newestFirst: Bool = false) {
        window = TimelineWindow(sizes: sizes)
        self.newestFirst = newestFirst
    }

    var isScrollPending: Bool { scroll != nil || !inFlight.isEmpty }
    var showsJump: Bool { !window.isEmpty && showsAway }

    func synchronize(
        with timeline: ConversationTimeline, protecting focus: String? = nil,
        reveal request: String? = nil, unread anchor: String? = nil
    ) {
        _ = invalidation
        let index = timeline.feedIndex
        let reveal = request != revealRequest ? request.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        // A reveal is where the reader asked to be; an anchor that turns up later must not move them.
        let unread = request == nil && !hasRevealed && !newestFirst && anchor != unreadAnchor
            ? anchor.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        revealRequest = request
        unreadAnchor = anchor

        if revision != timeline.revision {
            updatePublication(timeline, protecting: focus, hasIncomingScroll: reveal != nil || unread != nil)
        }
        if let reveal, window.include(reveal, in: index) {
            hasRevealed = true
            deferredKeyboardTarget = nil
            schedule(.reveal(reveal))
        } else if let unread, window.include(unread, in: index) {
            schedule(.unread(unread))
        }
    }

    func setAtLiveEdge(_ atLiveEdge: Bool) {
        if atLiveEdge {
            isArrivingAtLatest = false
        } else {
            isMarkerOnScreen = false
        }
        isAtLiveEdge = atLiveEdge
        guard atLiveEdge else { return }
        unseenCount = 0
        if showsAway {
            showsAway = false
            invalidation += 1
        }
    }

    /// The marker has stayed away long enough to show it.
    func showLeftLiveEdge() {
        guard !isAtLiveEdge, !showsAway else { return }
        showsAway = true
        invalidation += 1
    }

    func setMarkerOnScreen(_ visible: Bool, generation: Int) {
        guard generation == completedScrollGeneration else { return }
        isMarkerOnScreen = visible
        // The lazy stack can report the marker gone while a list opens and not report it back.
        if visible, !isAtLiveEdge { setAtLiveEdge(true) }
    }

    func olderButtonLeftViewport() {
        isArrivingAtLatest = false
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
        guard !index.isEmpty else { return }
        queueJump(in: index)
        invalidation += 1
    }

    func focus(_ id: String, in index: TimelineFeedIndex) {
        guard !isJumping,
              let position = index.position(of: id), window.range.contains(position) else { return }
        if isRevealing {
            deferredKeyboardTarget = id
            return
        }
        let latest = scroll?.destination ?? inFlight.last?.destination
        guard latest != .keyboard(id) else { return }
        schedule(.keyboard(id))
        invalidation += 1
    }

    #if os(macOS)
    func moveFocus(in timeline: ConversationTimeline) -> (id: String, rows: [String])? {
        guard !isJumping, !window.reachesOldest,
              let id = MessageFocus.rowID(beyond: window.range, in: timeline) else { return nil }
        window.include(id, in: timeline.feedIndex)
        focus(id, in: timeline.feedIndex)
        let rows = timeline.feedItems(in: window.range).compactMap { MessageFocus.rowID(for: $0) }
        return (id, newestFirst ? Array(rows.reversed()) : rows)
    }
    #endif

    /// The history header appeared while the list was still being put in place. It loads when
    /// that is over, if it is still laid out then.
    func historyLoadMustWait() -> Bool {
        historyLoadWaits = isScrollPending
        return historyLoadWaits
    }

    func historyHeaderDisappeared() {
        historyLoadWaits = false
    }

    func takeWaitingHistoryLoad() -> Bool {
        guard historyLoadWaits, !isScrollPending else { return false }
        historyLoadWaits = false
        return true
    }

    func beginScrolling(_ rendered: Scroll) -> Bool {
        guard scroll == rendered else { return false }
        scroll = nil
        inFlight.append(rendered)
        return true
    }

    func endScrolling(_ finished: Scroll, focused: String? = nil) {
        guard let position = inFlight.firstIndex(of: finished) else { return }
        inFlight.remove(at: position)
        // Geometry reported during a scroll may describe a stop along the way.
        isMarkerOnScreen = false
        completedScrollGeneration += 1
        if !isRevealing, let target = deferredKeyboardTarget {
            deferredKeyboardTarget = nil
            if target == focused, !isJumping,
               let position = previousIndex?.position(of: target), window.range.contains(position) {
                schedule(.keyboard(target))
            }
        }
        invalidation += 1
    }

    private func hasScroll(where matches: (Scroll.Destination) -> Bool) -> Bool {
        if let scroll, matches(scroll.destination) { return true }
        return inFlight.contains { matches($0.destination) }
    }

    /// Only the newest request decides: a jump that a reveal replaced no longer does.
    private var isJumping: Bool {
        (scroll?.destination ?? inFlight.last?.destination) == .latest
    }

    private var isRevealing: Bool {
        hasScroll { destination in
            if case .reveal = destination { return true }
            return false
        }
    }

    private var canFollow: Bool {
        !hasScroll { destination in
            if case .follow = destination { return false }
            return true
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
        window.resolve(in: index, trimming: hasLiveArrival && isMarkerOnScreen && focus == nil && canScroll)

        if index.isEmpty { unseenCount = 0 }
        let followsOnly = canFollow
        let wasAway = !isAtLiveEdge
        let firstPublication = previous?.isEmpty ?? true
        let hasNewNewest = firstPublication ? !index.isEmpty : !arrivals.isEmpty
        if hasNewNewest, !wasAway, focus == nil, !hasIncomingScroll, followsOnly {
            unseenCount = 0
            // Not left to the scroll view: with the macOS 26 SDK it does not keep its end when
            // rows are added, and a list can open with its newest rows not yet laid out.
            schedule(.follow(animated: false))
            return
        }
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
        deferredKeyboardTarget = nil
        unseenCount = 0
        schedule(.latest)
    }

    private func schedule(_ destination: Scroll.Destination) {
        isMarkerOnScreen = false
        switch destination {
        case .latest, .follow: break
        default: isArrivingAtLatest = false
        }
        generation += 1
        scroll = Scroll(generation: generation, destination: destination)
    }
}
