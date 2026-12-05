import Foundation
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
    // Exact geometry permits trimming and staged fill, not near-edge following.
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
    @ObservationIgnored private var deferredHistoryLoadInProgress = false

    @ObservationIgnored private(set) var mode = TimelineListMode.lazy
    @ObservationIgnored private var projection = TimelineLiveProjection()
    @ObservationIgnored private var enabled = false
    @ObservationIgnored private var hasOpened = false
    @ObservationIgnored private var firstPaintCount = 25
    @ObservationIgnored private var resolving = false
    @ObservationIgnored private var awaitsLazyMarker = false
    @ObservationIgnored private var liveMarkerGeneration: Int?
    /// Set on entering live mode until the list has come to rest at the live edge. A plain
    /// stack is first laid out from its top, where the older end would look "reached".
    @ObservationIgnored private var landingAttempts: Int?
    /// After the switch to the lazy list, scrolls and scroll requests wait until that stack
    /// exists and has been laid out: a scroll issued in the update that creates it goes nowhere.
    @ObservationIgnored private(set) var awaitsLazyStack = false
    @ObservationIgnored private var hasDeferredTarget = false
    private static let maxLandingAttempts = 5
    // Effects and end markers observe this, not the feed's invalidation.
    private(set) var scrollUpdate = 0
    private let sizes: TimelineWindow.Sizes
    private let newestFirst: Bool
    private var invalidation = 0

    init(sizes: TimelineWindow.Sizes = .standard, newestFirst: Bool = false) {
        window = TimelineWindow(sizes: sizes)
        self.sizes = sizes
        self.newestFirst = newestFirst
    }

    var renderedRange: Range<Int> { mode == .live ? projection.range : window.range }
    var chunks: [TimelineChunks.Chunk] { projection.partition.chunks }
    var canFillLive: Bool {
        mode == .live && isMarkerOnScreen && !isScrollPending && liveMarkerGeneration == completedScrollGeneration
            && projection.range.lowerBound > window.range.lowerBound
    }
    /// Before a new geometry sample, the last near-edge report still describes the landing.
    var fillHoldsEdge: Bool {
        isMarkerOnScreen || (isAtLiveEdge && liveMarkerGeneration != completedScrollGeneration)
    }
    /// Read by views that must be re-evaluated with the list, whatever SwiftUI makes of their inputs.
    var listUpdate: Int { invalidation }
    var isScrollPending: Bool { scroll != nil || !inFlight.isEmpty }
    var showsJump: Bool { !window.isEmpty && showsAway }

    func synchronize(
        with timeline: ConversationTimeline, protecting focus: String? = nil,
        reveal request: String? = nil, unread anchor: String? = nil, keepsNewestRowsLive: Bool = false
    ) {
        _ = invalidation
        resolving = true
        defer { resolving = false }
        enabled = keepsNewestRowsLive
        let index = timeline.feedIndex
        let reveal = request != revealRequest ? request.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        // A reveal is where the reader asked to be; an anchor that turns up later must not move them.
        let unread = request == nil && !hasRevealed && !newestFirst && anchor != unreadAnchor
            ? anchor.flatMap { index.position(of: $0) == nil ? nil : $0 } : nil
        let seenReveal = revealRequest
        let seenAnchor = unreadAnchor
        revealRequest = request
        unreadAnchor = anchor

        let published = revision != timeline.revision
        let oldWindowCount = window.range.count
        let oldWindowFirst = published && mode == .live && !window.isEmpty
            ? previousIndex?.id(at: window.range.lowerBound) : nil
        let oldestRendered = projection.partition.chunks.first?.rowIDs.first
        if published {
            updatePublication(timeline, protecting: focus, hasIncomingScroll: reveal != nil || unread != nil)
        }
        let target = (reveal ?? unread).flatMap { index.position(of: $0) }
        if !hasOpened {
            hasOpened = !index.isEmpty
            mode = TimelineListMode.initial(eligible: eligible, targetPosition: target)
            if mode == .live {
                projection.reset(in: window.range, index: index, count: firstPaintCount)
                landingAttempts = 0
            } else {
                landingAttempts = nil
                if eligible, target != nil {
                    awaitsLazyMarker = true
                    isAtLiveEdge = false
                }
            }
        } else if mode == .live {
            if published { projection.resolve(in: window.range, index: index, firstPaintCount: firstPaintCount) }
            // Arrivals extend the newest end. Growing the older end is a lazy-list operation.
            let grewOlder = window.range.count > oldWindowCount
                && oldWindowFirst.flatMap { index.position(of: $0) }.map { $0 > window.range.lowerBound } == true
            if TimelineListMode.mustLeave(
                canStayLive: canStayLive, renderedRange: projection.range, targetPosition: target, windowGrew: grewOlder
            ) {
                leaveLive(
                    keeping: target == nil && scroll == nil ? oldestRendered : nil,
                    preservingFollow: target == nil && scroll != nil
                )
            }
        }
        hasDeferredTarget = awaitsLazyStack && (reveal != nil || unread != nil)
        if hasDeferredTarget {
            // Handle the request once the lazy stack is there, exactly as that list always has:
            // widen its window, then scroll.
            revealRequest = seenReveal
            unreadAnchor = seenAnchor
        } else if let reveal, includeTarget(reveal, in: index) {
            hasRevealed = true
            deferredKeyboardTarget = nil
            schedule(.reveal(reveal))
        } else if let unread, includeTarget(unread, in: index) {
            schedule(.unread(unread))
        }
        if published { reenterIfPossible() }
    }

    private func includeTarget(_ id: String, in index: TimelineFeedIndex) -> Bool {
        if mode == .live, let position = index.position(of: id), projection.range.contains(position) {
            return true
        }
        return window.include(id, in: index)
    }

    private var eligible: Bool {
        TimelineListMode.eligible(
            enabled: enabled, newestFirst: newestFirst, range: window.range,
            indexCount: previousIndex?.count ?? 0, sizes: sizes
        )
    }

    private var canStayLive: Bool {
        TimelineListMode.canStayLive(
            enabled: enabled, newestFirst: newestFirst, range: window.range, indexCount: previousIndex?.count ?? 0
        )
    }

    private func reenterIfPossible() {
        guard mode == .lazy, !awaitsLazyStack, !hasDeferredTarget, !historyLoadWaits,
              !deferredHistoryLoadInProgress, let index = previousIndex, !index.isEmpty,
              TimelineListMode.canReenter(eligible: eligible, isAtLiveEdge: isAtLiveEdge,
                                         isScrollPending: isScrollPending) else { return }
        mode = .live
        landingAttempts = 0
        awaitsLazyMarker = false
        liveMarkerGeneration = nil
        projection.reset(in: window.range, index: index, count: firstPaintCount)
        schedule(.follow(animated: false))
        if !resolving { invalidation += 1 }
    }

    private func leaveLive(keeping id: String?, preservingFollow: Bool = false) {
        guard mode == .live else { return }
        mode = .lazy
        landingAttempts = nil
        awaitsLazyStack = true
        awaitsLazyMarker = true
        // A stale edge report from the live stack must not undo the handoff.
        let destination = scroll?.destination ?? inFlight.last?.destination
        if preservingFollow {
            switch destination {
            case .latest, .follow: break
            default: isAtLiveEdge = false
            }
        } else {
            isAtLiveEdge = false
        }
        isMarkerOnScreen = false
        if let id, let position = previousIndex?.position(of: id), window.range.contains(position) {
            schedule(.keepPlace(id, atTop: true))
        }
        if !resolving { invalidation += 1 }
    }

    func reachedLiveOlderEnd(
        range: Range<Int>, revision: UInt64, generation: Int,
        controlVisible: Bool, historyActionable: Bool, explicit: Bool
    ) {
        guard mode == .live, landingAttempts == nil || explicit, !range.isEmpty, range == renderedRange,
              revision == self.revision,
              generation == completedScrollGeneration,
              // Both ends can fit before the first paint has filled the viewport.
              explicit || !controlVisible || !fillHoldsEdge || range == window.range,
              TimelineListMode.mustLeave(
                canStayLive: canStayLive, renderedRange: range, olderControlVisible: controlVisible,
                historyHeaderVisible: !controlVisible, historyActionable: historyActionable,
                explicit: explicit, isScrollPending: isScrollPending
              ) else { return }
        // If both ends fit, the lazy header must still get its deferred load
        // before the marker can bring the list back into live mode.
        if !controlVisible, historyActionable { historyLoadWaits = true }
        leaveLive(keeping: projection.partition.chunks.first?.rowIDs.first)
    }

    func liveMarker(onScreen: Bool, near: Bool, generation: Int) {
        guard mode == .live, generation == completedScrollGeneration, !isScrollPending else { return }
        if let attempts = landingAttempts {
            if near {
                landingAttempts = nil
            } else if attempts < Self.maxLandingAttempts {
                // The scroll issued with the first render ran before the stack had a layout.
                landingAttempts = attempts + 1
                schedule(.follow(animated: false))
                scrollUpdate += 1
                return
            } else {
                landingAttempts = nil
            }
        }
        let fresh = liveMarkerGeneration != generation
        liveMarkerGeneration = generation
        let markerChanged = isMarkerOnScreen != onScreen
        setAtLiveEdge(near)
        isMarkerOnScreen = onScreen
        // A fill may resume only after geometry has described the completed scroll.
        // Moving within the near-edge band can also pause or resume it.
        if fresh || markerChanged { scrollUpdate += 1 }
    }

    func estimateFirstPaint(viewport: Double, height: Double, count: Int) {
        guard viewport > 0, height > 0, count > 0 else { return }
        let estimate = (1.5 * viewport * Double(count) / height).rounded(.up)
        guard estimate.isFinite, estimate > 0 else { return }
        firstPaintCount = Int(min(Double(sizes.size), estimate))
    }

    /// Called on a later main-queue turn, only for the projection the view laid out.
    func advanceLiveFill(range: Range<Int>, revision: UInt64) {
        guard canFillLive, !resolving,
              range == projection.range, revision == self.revision, let index = previousIndex else { return }
        projection.fill(in: window.range, index: index)
        schedule(.follow(animated: false))
        invalidation += 1
    }

    func setAtLiveEdge(_ atLiveEdge: Bool) {
        if atLiveEdge {
            isArrivingAtLatest = false
        } else {
            isMarkerOnScreen = false
        }
        let changed = isAtLiveEdge != atLiveEdge
        isAtLiveEdge = atLiveEdge
        if changed, enabled, !newestFirst { scrollUpdate += 1 }
        if changed { reenterIfPossible() }
        guard atLiveEdge else { return }
        unseenCount = 0
        if showsAway {
            showsAway = false
            if mode == .live { scrollUpdate += 1 } else { invalidation += 1 }
        }
    }

    /// The marker has stayed away long enough to show it.
    func showLeftLiveEdge() {
        guard !isAtLiveEdge, !showsAway else { return }
        showsAway = true
        if mode == .live { scrollUpdate += 1 } else { invalidation += 1 }
    }

    func lazyStackAppeared() {
        guard awaitsLazyStack else { return }
        // One more turn: the stack has appeared, its rows have not been laid out yet.
        DispatchQueue.main.async { [weak self] in
            guard let self, self.awaitsLazyStack else { return }
            self.awaitsLazyStack = false
            // A marker that arrived during the wait may now qualify, but not
            // while the next synchronization still owes a reveal/unread scroll.
            self.reenterIfPossible()
            if self.mode == .lazy { self.invalidation += 1 }
        }
    }

    /// A newly built lazy marker can appear before the keep-place or reveal lands.
    func lazyMarkerAppeared() {
        guard mode == .lazy, !awaitsLazyMarker else { return }
        setAtLiveEdge(true)
    }

    func setMarkerOnScreen(_ visible: Bool, generation: Int) {
        guard generation == completedScrollGeneration, !hasDeferredTarget else { return }
        if awaitsLazyMarker, mode == .lazy {
            guard visible else { return }
            if isScrollPending {
                // Only a scroll to the newest end can establish the edge before settling.
                let destination = scroll?.destination ?? inFlight.last?.destination
                switch destination {
                case .latest, .follow: break
                default: return
                }
            }
            awaitsLazyMarker = false
        }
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
        guard mode == .lazy, !isScrollPending, !window.reachesOldest, explicit || !isArrivingAtLatest else { return }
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
        if mode == .live, TimelineListMode.mustLeave(canStayLive: canStayLive, renderedRange: projection.range, targetPosition: position) {
            leaveLive(keeping: nil)
        }
        schedule(.keyboard(id))
        invalidation += 1
    }

    #if os(macOS)
    func moveFocus(in timeline: ConversationTimeline) -> (id: String, rows: [String])? {
        guard !isJumping, renderedRange.lowerBound > 0,
              let id = MessageFocus.rowID(beyond: renderedRange, in: timeline) else { return nil }
        if mode == .live { leaveLive(keeping: nil) }
        window.include(id, in: timeline.feedIndex)
        focus(id, in: timeline.feedIndex)
        let rows = timeline.feedItems(in: window.range).compactMap { MessageFocus.rowID(for: $0) }
        return (id, newestFirst ? Array(rows.reversed()) : rows)
    }
    #endif

    /// The history header appeared while the list was still being put in place. It loads when
    /// that is over, if it is still laid out then.
    func historyLoadMustWait() -> Bool {
        if historyLoadWaits, !isScrollPending { deferredHistoryLoadInProgress = true }
        historyLoadWaits = isScrollPending
        return historyLoadWaits
    }

    func historyHeaderDisappeared() {
        guard historyLoadWaits else { return }
        historyLoadWaits = false
        reenterIfPossible()
    }

    func takeWaitingHistoryLoad() -> Bool {
        guard historyLoadWaits, !isScrollPending else { return false }
        historyLoadWaits = false
        // Do not replace the header between releasing its wait and starting the load.
        deferredHistoryLoadInProgress = true
        return true
    }

    func historyLoadFinished(_ state: HistoryState) {
        guard deferredHistoryLoadInProgress else { return }
        deferredHistoryLoadInProgress = false
        historyStateChanged(state)
    }

    func historyStateChanged(_ state: HistoryState) {
        // Do not bounce back into a visible retry header and start the failed load again.
        guard !state.isLoading, !state.failed else { return }
        reenterIfPossible()
    }

    func beginScrolling(_ rendered: Scroll, focused: String? = nil) -> Bool {
        guard scroll == rendered else { return false }
        scroll = nil
        inFlight.append(rendered)
        switch rendered.destination {
        case .latest, .follow: break
        case .keepPlace(let id, _), .reveal(let id), .unread(let id), .keyboard(let id):
            // A publication during the deferred handoff may have removed the destination.
            guard let position = previousIndex?.position(of: id), renderedRange.contains(position) else {
                endScrolling(rendered, focused: focused)
                return false
            }
        }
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
                if mode == .live, TimelineListMode.mustLeave(
                    canStayLive: canStayLive, renderedRange: projection.range, targetPosition: position
                ) {
                    leaveLive(keeping: nil)
                }
                schedule(.keyboard(target))
            }
        }
        reenterIfPossible()
        if mode == .live { scrollUpdate += 1 } else { invalidation += 1 }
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
        if enabled, !newestFirst, mode == .lazy, !firstPublication, !wasAway, focus == nil,
           !hasIncomingScroll, !isRevealing,
           arrivals.contains(where: { $0.isMine && $0.tombstone == nil && ($0.message.isLive || $0.isLocalEcho) }) {
            window.trimToLatest(in: index)
            isArrivingAtLatest = true
            unseenCount = 0
            schedule(.follow(animated: false))
            return
        }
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
        if mode == .live { projection.resolve(in: window.range, index: index, firstPaintCount: firstPaintCount) }
        isArrivingAtLatest = true
        deferredKeyboardTarget = nil
        unseenCount = 0
        schedule(.latest)
    }

    private func schedule(_ destination: Scroll.Destination) {
        isMarkerOnScreen = false
        switch destination {
        case .latest, .follow: break
        default:
            isArrivingAtLatest = false
            landingAttempts = nil
        }
        generation += 1
        scroll = Scroll(generation: generation, destination: destination)
    }
}
